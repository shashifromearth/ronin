//! Atlassian Document Format (Jira Cloud's rich text) to Markdown.
//!
//! The output feeds prompts, memory and acceptance-criteria extraction, so it aims to be faithful
//! text rather than pixel-perfect Markdown. Unknown nodes keep their text. Nesting deeper than
//! 48 levels is cut off, so a hostile document cannot exhaust the stack.

use chrono::DateTime;
use serde_json::Value;

const MAX_DEPTH: usize = 48;

pub fn to_markdown(doc: &Value) -> String {
    blocks(children(doc), 0).join("\n\n").trim().to_string()
}

/// A field that may be ADF (Cloud), a string (Data Center, or a plain text field) or neither.
pub fn field_text(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.trim().to_string(),
        Value::Object(_) if value.get("type").is_some() => to_markdown(value),
        // Select-list custom fields.
        Value::Object(o) => o
            .get("value")
            .or_else(|| o.get("name"))
            .and_then(Value::as_str)?
            .trim()
            .to_string(),
        Value::Array(items) => items.iter().filter_map(field_text).collect::<Vec<_>>().join("\n"),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

fn children(node: &Value) -> &[Value] {
    node.get("content").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn kind(node: &Value) -> &str {
    node.get("type").and_then(Value::as_str).unwrap_or("")
}

fn attr<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    node.get("attrs")?.get(name)
}

fn attr_str<'a>(node: &'a Value, name: &str) -> Option<&'a str> {
    attr(node, name)?.as_str()
}

fn blocks(nodes: &[Value], depth: usize) -> Vec<String> {
    nodes
        .iter()
        .filter_map(|n| block(n, depth))
        .filter(|b| !b.trim().is_empty())
        .collect()
}

fn block(node: &Value, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let d = depth + 1;
    let out = match kind(node) {
        "paragraph" => inline(children(node), d),
        "heading" => {
            let level = attr(node, "level").and_then(Value::as_u64).unwrap_or(2).clamp(1, 6) as usize;
            format!("{} {}", "#".repeat(level), inline(children(node), d))
        }
        "bulletList" => list(children(node), d, |_| "- ".to_string()),
        "orderedList" => {
            let start = attr(node, "order").and_then(Value::as_u64).unwrap_or(1);
            list(children(node), d, |i| format!("{}. ", start + i as u64))
        }
        "taskList" | "decisionList" => task_list(node, d),
        "codeBlock" => {
            let language = attr_str(node, "language").unwrap_or("");
            format!("```{language}\n{}\n```", plain(children(node)))
        }
        "blockquote" => quote(&blocks(children(node), d).join("\n\n")),
        "rule" => "---".to_string(),
        "table" => table(node, d),
        "mediaSingle" | "mediaGroup" | "media" | "mediaInline" => "[attachment]".to_string(),
        "blockCard" | "embedCard" => attr_str(node, "url").unwrap_or_default().to_string(),
        "expand" | "nestedExpand" => {
            let body = blocks(children(node), d).join("\n\n");
            match attr_str(node, "title").filter(|t| !t.is_empty()) {
                Some(title) => format!("**{title}**\n\n{body}"),
                None => body,
            }
        }
        "panel" => {
            let body = blocks(children(node), d).join("\n\n");
            match attr_str(node, "panelType") {
                Some(t @ ("warning" | "error" | "note")) => quote(&format!("**{}:** {body}", capitalise(t))),
                _ => body,
            }
        }
        // Block containers and anything unknown: keep their content.
        _ if node.get("content").is_some() => {
            let nested = children(node);
            if nested.iter().all(|n| is_inline(kind(n))) {
                inline(nested, d)
            } else {
                blocks(nested, d).join("\n\n")
            }
        }
        _ => inline(std::slice::from_ref(node), d),
    };
    Some(out)
}

fn is_inline(kind: &str) -> bool {
    matches!(
        kind,
        "text" | "hardBreak" | "mention" | "emoji" | "inlineCard" | "date" | "status" | "placeholder"
    )
}

fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn quote(text: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                ">".to_string()
            } else {
                format!("> {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each item's blocks, the first after the marker and the rest indented under it.
fn list(items: &[Value], depth: usize, marker: impl Fn(usize) -> String) -> String {
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let body = blocks(children(item), depth + 1).join("\n");
            hang(&marker(i), &body)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn hang(marker: &str, body: &str) -> String {
    let indent = " ".repeat(marker.chars().count());
    let mut lines = body.lines();
    let mut out = format!("{marker}{}", lines.next().unwrap_or(""));
    for line in lines {
        out.push('\n');
        if !line.is_empty() {
            out.push_str(&indent);
            out.push_str(line);
        }
    }
    out
}

/// Task and decision items hold inline content directly; nested lists hang under the item.
fn task_list(node: &Value, depth: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    for item in children(node) {
        match kind(item) {
            "taskList" | "decisionList" => out.push(hang("  ", &task_list(item, depth + 1))),
            "taskItem" => {
                let done = attr_str(item, "state") == Some("DONE");
                out.push(format!(
                    "- [{}] {}",
                    if done { "x" } else { " " },
                    inline(children(item), depth + 1)
                ));
            }
            _ => out.push(format!("- {}", inline(children(item), depth + 1))),
        }
    }
    out.join("\n")
}

fn table(node: &Value, depth: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    for (r, row) in children(node).iter().enumerate() {
        let cells: Vec<String> = children(row)
            .iter()
            .map(|cell| {
                blocks(children(cell), depth + 1)
                    .join(" ")
                    .replace('\n', " ")
                    .replace('|', "\\|")
            })
            .collect();
        out.push(format!("| {} |", cells.join(" | ")));
        let header = children(row).iter().all(|c| kind(c) == "tableHeader");
        if r == 0 && header {
            out.push(format!("|{}|", vec![" --- "; cells.len()].join("|")));
        }
    }
    out.join("\n")
}

/// Text only, no marks: for code blocks.
fn plain(nodes: &[Value]) -> String {
    nodes
        .iter()
        .map(|n| {
            if kind(n) == "hardBreak" {
                "\n"
            } else {
                n.get("text").and_then(Value::as_str).unwrap_or("")
            }
        })
        .collect()
}

fn inline(nodes: &[Value], depth: usize) -> String {
    if depth > MAX_DEPTH {
        return String::new();
    }
    let mut out = String::new();
    for node in nodes {
        match kind(node) {
            "text" => out.push_str(&marked(node)),
            "hardBreak" => out.push('\n'),
            "mention" => {
                let name = attr_str(node, "text").unwrap_or("someone");
                if !name.starts_with('@') {
                    out.push('@');
                }
                out.push_str(name);
            }
            "emoji" => out.push_str(
                attr_str(node, "text")
                    .or_else(|| attr_str(node, "shortName"))
                    .unwrap_or(""),
            ),
            "inlineCard" => out.push_str(attr_str(node, "url").unwrap_or("")),
            "date" => {
                let date = attr_str(node, "timestamp")
                    .and_then(|t| t.parse::<i64>().ok())
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|d| d.format("%Y-%m-%d").to_string());
                out.push_str(&date.unwrap_or_default());
            }
            "status" => out.push_str(&format!("[{}]", attr_str(node, "text").unwrap_or(""))),
            "placeholder" => {}
            _ => out.push_str(&block(node, depth + 1).unwrap_or_default()),
        }
    }
    out
}

fn marked(node: &Value) -> String {
    let mut text = node.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    if text.is_empty() {
        return text;
    }
    let marks = node
        .get("marks")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let has = |name: &str| marks.iter().any(|m| kind(m) == name);
    if has("code") {
        text = format!("`{text}`");
    } else {
        if has("strong") {
            text = format!("**{text}**");
        }
        if has("em") {
            text = format!("*{text}*");
        }
        if has("strike") {
            text = format!("~~{text}~~");
        }
    }
    if let Some(href) = marks
        .iter()
        .find(|m| kind(m) == "link")
        .and_then(|m| attr_str(m, "href"))
    {
        text = format!("[{text}]({href})");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(t: &str) -> Value {
        json!({ "type": "text", "text": t })
    }

    fn para(content: Vec<Value>) -> Value {
        json!({ "type": "paragraph", "content": content })
    }

    fn item(content: Vec<Value>) -> Value {
        json!({ "type": "listItem", "content": content })
    }

    #[test]
    fn renders_common_blocks() {
        let doc = json!({ "type": "doc", "version": 1, "content": [
            { "type": "heading", "attrs": { "level": 2 }, "content": [text("Context")] },
            para(vec![
                text("Login is "),
                json!({ "type": "text", "text": "brute-forceable", "marks": [{ "type": "strong" }] }),
                text(", see "),
                json!({ "type": "text", "text": "RFC", "marks": [{ "type": "link", "attrs": { "href": "https://example.com/rfc" } }] }),
                text(" and "),
                json!({ "type": "text", "text": "AuthService", "marks": [{ "type": "code" }] }),
                json!({ "type": "hardBreak" }),
                json!({ "type": "mention", "attrs": { "id": "abc", "text": "@Alice" } }),
                text(" owns it."),
            ]),
            { "type": "codeBlock", "attrs": { "language": "rust" }, "content": [text("fn main() {}")] },
            { "type": "rule" },
        ]});
        assert_eq!(
            to_markdown(&doc),
            "## Context\n\nLogin is **brute-forceable**, see [RFC](https://example.com/rfc) and `AuthService`\n@Alice owns it.\n\n```rust\nfn main() {}\n```\n\n---"
        );
    }

    #[test]
    fn renders_nested_and_task_lists() {
        let doc = json!({ "type": "doc", "content": [
            { "type": "orderedList", "attrs": { "order": 3 }, "content": [
                item(vec![para(vec![text("first")]), json!({ "type": "bulletList", "content": [item(vec![para(vec![text("nested")])])] })]),
                item(vec![para(vec![text("second")])]),
            ]},
            { "type": "taskList", "attrs": { "localId": "x" }, "content": [
                { "type": "taskItem", "attrs": { "state": "DONE" }, "content": [text("shipped")] },
                { "type": "taskItem", "attrs": { "state": "TODO" }, "content": [text("pending")] },
            ]},
        ]});
        assert_eq!(
            to_markdown(&doc),
            "3. first\n   - nested\n4. second\n\n- [x] shipped\n- [ ] pending"
        );
    }

    #[test]
    fn renders_tables_and_panels() {
        let cell = |k: &str, t: &str| json!({ "type": k, "content": [para(vec![text(t)])] });
        let doc = json!({ "type": "doc", "content": [
            { "type": "table", "content": [
                { "type": "tableRow", "content": [cell("tableHeader", "Case"), cell("tableHeader", "Result")] },
                { "type": "tableRow", "content": [cell("tableCell", "5 bad logins"), cell("tableCell", "429 | locked")] },
            ]},
            { "type": "panel", "attrs": { "panelType": "warning" }, "content": [para(vec![text("Touches auth.")])] },
        ]});
        assert_eq!(
            to_markdown(&doc),
            "| Case | Result |\n| --- | --- |\n| 5 bad logins | 429 \\| locked |\n\n> **Warning:** Touches auth."
        );
    }

    #[test]
    fn unknown_nodes_keep_text_and_depth_is_bounded() {
        let doc = json!({ "type": "doc", "content": [{ "type": "futureThing", "content": [text("still here")] }] });
        assert_eq!(to_markdown(&doc), "still here");

        let mut deep = para(vec![text("bottom")]);
        // serde_json refuses input nested deeper than 128, so 200 is past anything Jira can send.
        for _ in 0..200 {
            deep = json!({ "type": "blockquote", "content": [deep] });
        }
        let _ = to_markdown(&json!({ "type": "doc", "content": [deep] }));
    }

    #[test]
    fn field_text_accepts_every_shape() {
        assert_eq!(field_text(&json!("  plain  ")).as_deref(), Some("plain"));
        assert_eq!(
            field_text(&json!({ "value": "github:acme/api" })).as_deref(),
            Some("github:acme/api")
        );
        assert_eq!(field_text(&json!(["a", { "value": "b" }])).as_deref(), Some("a\nb"));
        assert_eq!(
            field_text(&json!({ "type": "doc", "content": [para(vec![text("x")])] })).as_deref(),
            Some("x")
        );
        assert_eq!(field_text(&Value::Null), None);
        assert_eq!(field_text(&json!("")), None);
    }
}
