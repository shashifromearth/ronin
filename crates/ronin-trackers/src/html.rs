//! HTML (Azure DevOps rich-text fields) to plain text with light Markdown.
//!
//! Like [`crate::adf`], the output feeds prompts and acceptance-criteria extraction: headings
//! become `##` lines and list items `- ` / `1. ` lines so `extract_acceptance_criteria` finds them.
//! Not a full HTML parser: unknown tags are dropped and their text kept, `script`/`style` bodies
//! are skipped, and malformed markup degrades to text instead of failing.

/// Tags whose start and end break a line.
const BLOCK: &[&str] = &[
    "div",
    "section",
    "article",
    "header",
    "footer",
    "table",
    "tr",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "blockquote",
    "pre",
    "hr",
    "figure",
];

enum List {
    Bullet,
    Ordered(u64),
}

struct Tag<'a> {
    name: String,
    closing: bool,
    attrs: &'a str,
}

/// Splits `<a href="x">` (without the angle brackets) into name, closing flag and attributes.
fn tag(inner: &str) -> Tag<'_> {
    let inner = inner.trim();
    let (closing, inner) = match inner.strip_prefix('/') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, inner),
    };
    let end = inner
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(inner.len());
    Tag {
        name: inner[..end].to_ascii_lowercase(),
        closing,
        attrs: &inner[end..],
    }
}

/// The value of `name="…"` (or single-quoted, or bare) in a tag's attribute text.
fn attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(name) {
        let at = from + found;
        from = at + name.len();
        let boundary = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let rest = attrs[from..].trim_start();
        if !boundary || !rest.starts_with('=') {
            continue;
        }
        let rest = rest[1..].trim_start();
        let value = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
            _ => rest.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or(""),
        };
        return Some(decode_entities(value));
    }
    None
}

/// Decodes the named entities rich-text editors emit plus numeric ones. Unknown entities stay.
pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest[1..]
            .find(';')
            .filter(|end| *end <= 10)
            .and_then(|end| entity(&rest[1..=end]).map(|c| (c, end + 2)));
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "bull" => '•',
        "middot" => '·',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        _ => return None,
    })
}

struct Writer {
    out: String,
    lists: Vec<List>,
    /// Open `<a>` tags: their href and where their text starts in `out`.
    links: Vec<(Option<String>, usize)>,
    pre: usize,
    skip: Option<String>,
    cells: usize,
}

impl Writer {
    /// True right after a list marker: a `<p>` or `<div>` inside `<li>` must not split the item.
    fn at_marker(&self) -> bool {
        let line = self.out.rsplit('\n').next().unwrap_or("").trim();
        match line.strip_suffix('.') {
            Some(digits) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
            None => line == "-",
        }
    }

    fn newline(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') && !self.at_marker() {
            self.out.push('\n');
        }
    }

    fn blank_line(&mut self) {
        self.newline();
        if !self.out.is_empty() && !self.out.ends_with("\n\n") && !self.at_marker() {
            self.out.push('\n');
        }
    }

    fn text(&mut self, raw: &str) {
        let text = decode_entities(raw);
        if self.pre > 0 {
            self.out.push_str(&text);
            return;
        }
        let leading = text.starts_with(char::is_whitespace);
        for (i, word) in text.split_whitespace().enumerate() {
            if i > 0 || leading {
                self.space();
            }
            self.out.push_str(word);
        }
        if text.ends_with(char::is_whitespace) {
            self.space();
        }
    }

    /// One space between words, never at the start of a line.
    fn space(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with([' ', '\n']) {
            self.out.push(' ');
        }
    }

    fn open(&mut self, tag: &Tag<'_>) {
        match tag.name.as_str() {
            "br" => self.out.push('\n'),
            "li" => {
                self.newline();
                let depth = self.lists.len().saturating_sub(1);
                let marker = match self.lists.last_mut() {
                    Some(List::Ordered(n)) => {
                        *n += 1;
                        format!("{n}. ")
                    }
                    _ => "- ".to_string(),
                };
                self.out.push_str(&"  ".repeat(depth));
                self.out.push_str(&marker);
            }
            "ul" => {
                self.newline();
                self.lists.push(List::Bullet);
            }
            "ol" => {
                self.newline();
                let start = attr(tag.attrs, "start")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(1);
                self.lists.push(List::Ordered(start.saturating_sub(1)));
            }
            h if is_heading(h) => {
                self.blank_line();
                let level = usize::from(h.as_bytes()[1] - b'0');
                self.out.push_str(&"#".repeat(level));
                self.out.push(' ');
            }
            "pre" => {
                self.newline();
                self.pre += 1;
            }
            "tr" => {
                self.newline();
                self.cells = 0;
            }
            "td" | "th" => {
                if self.cells > 0 {
                    self.out.push_str(" | ");
                }
                self.cells += 1;
            }
            "hr" => {
                self.newline();
                self.out.push_str("---\n");
            }
            "p" => self.blank_line(),
            "img" => self.out.push_str("[image]"),
            "a" => self.links.push((attr(tag.attrs, "href"), self.out.len())),
            "script" | "style" | "head" | "title" => self.skip = Some(tag.name.clone()),
            b if BLOCK.contains(&b) => self.newline(),
            _ => {}
        }
    }

    fn close(&mut self, tag: &Tag<'_>) {
        match tag.name.as_str() {
            "ul" | "ol" => {
                self.lists.pop();
                self.newline();
            }
            h if is_heading(h) => self.newline(),
            "pre" => {
                self.pre = self.pre.saturating_sub(1);
                self.newline();
            }
            "a" => {
                if let Some((Some(href), start)) = self.links.pop() {
                    let text = self.out.get(start..).unwrap_or("").trim();
                    let useful = !href.is_empty() && !href.starts_with('#') && !href.starts_with("javascript:");
                    if useful && text != href {
                        self.out.push_str(&format!(" ({href})"));
                    }
                }
            }
            "p" => self.blank_line(),
            b if BLOCK.contains(&b) || b == "li" => self.newline(),
            _ => {}
        }
    }
}

fn is_heading(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 2 && b[0] == b'h' && (b'1'..=b'6').contains(&b[1])
}

/// Renders an HTML fragment as text: tags stripped, entities decoded, whitespace collapsed,
/// paragraphs and line breaks kept, list items and headings in Markdown form.
pub fn to_text(html: &str) -> String {
    let mut w = Writer {
        out: String::with_capacity(html.len()),
        lists: Vec::new(),
        links: Vec::new(),
        pre: 0,
        skip: None,
        cells: 0,
    };
    let mut rest = html;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            if w.skip.is_none() {
                w.text(rest);
            }
            break;
        };
        if w.skip.is_none() {
            w.text(&rest[..lt]);
        }
        rest = &rest[lt..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        // A `<` that does not start a tag ("a < b") is text.
        let starts_tag = rest[1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!');
        let Some(gt) = tag_end(rest).filter(|_| starts_tag) else {
            if w.skip.is_none() {
                w.text("<");
            }
            rest = &rest[1..];
            continue;
        };
        let t = tag(&rest[1..gt]);
        rest = &rest[gt + 1..];
        if let Some(skipping) = &w.skip {
            if t.closing && &t.name == skipping {
                w.skip = None;
            }
            continue;
        }
        if t.name.starts_with('!') {
            continue;
        }
        if t.closing {
            w.close(&t);
        } else {
            w.open(&t);
        }
    }
    tidy(&w.out)
}

/// The index of the `>` closing the tag at the start of `s`, skipping quoted attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

/// Trims trailing space and keeps at most one blank line between blocks. Leading space is only
/// ever list indentation or `<pre>` content, so it stays.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = false;
    for line in text.lines().map(str::trim_end) {
        if line.is_empty() {
            blank = true;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank { "\n\n" } else { "\n" });
        }
        blank = false;
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_and_keeps_structure() {
        let html = "<div>Login can be <b>brute-forced</b>.</div><div><br></div>\
                    <h2>Acceptance Criteria</h2><ul><li>Returns 429&nbsp;after 5 tries</li>\
                    <li>Logs the <i>client</i> IP</li></ul><p>See <a href=\"https://wiki/x\">the design</a>.</p>";
        assert_eq!(
            to_text(html),
            "Login can be brute-forced.\n\n## Acceptance Criteria\n- Returns 429 after 5 tries\n- Logs the client IP\n\nSee the design (https://wiki/x)."
        );
    }

    #[test]
    fn ordered_and_nested_lists() {
        let html = "<ol start=\"3\"><li>first<ul><li>nested</li></ul></li><li>second</li></ol>";
        assert_eq!(to_text(html), "3. first\n  - nested\n4. second");
        assert_eq!(
            to_text("<ul><li><div>one</div></li><li><p>two</p></li></ul>"),
            "- one\n- two"
        );
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode_entities("a &amp; b &lt;c&gt; &quot;d&quot; &#39;e&#39; &#x2713; &unknown; & f"),
            "a & b <c> \"d\" 'e' \u{2713} &unknown; & f"
        );
        assert_eq!(to_text("x &lt;b&gt; y"), "x <b> y");
    }

    #[test]
    fn line_breaks_whitespace_and_junk() {
        assert_eq!(to_text("one<br/>two<br>three"), "one\ntwo\nthree");
        assert_eq!(to_text("  lots   of\n\n  space  "), "lots of space");
        assert_eq!(
            to_text("<style>p{color:red}</style><script>alert(1)</script>kept<!-- gone -->"),
            "kept"
        );
        assert_eq!(to_text("a < b and c > d"), "a < b and c > d");
        assert_eq!(to_text("<div title=\"x > y\">quoted</div>"), "quoted");
        assert_eq!(to_text("<pre>  keep\n    this</pre>"), "  keep\n    this");
        assert_eq!(to_text("<b>a</b> <i>b</i>"), "a b");
        assert_eq!(to_text("<p>one</p><p>two</p>"), "one\n\ntwo");
        assert_eq!(to_text("unclosed <b"), "unclosed <b");
        assert_eq!(to_text(""), "");
    }

    #[test]
    fn tables_become_rows() {
        let html = "<table><tr><th>Case</th><th>Result</th></tr><tr><td>5 bad logins</td><td>429</td></tr></table>";
        assert_eq!(to_text(html), "Case | Result\n5 bad logins | 429");
    }

    #[test]
    fn bold_heading_divs_feed_acceptance_criteria() {
        let html =
            "<div>Context.</div><div><b>Acceptance Criteria:</b></div><div><ul><li>one</li><li>two</li></ul></div>";
        let text = to_text(html);
        assert_eq!(
            ronin_core::task::extract_acceptance_criteria(&text),
            vec!["one", "two"],
            "{text}"
        );
    }
}
