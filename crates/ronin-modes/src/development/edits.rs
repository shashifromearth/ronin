//! The model's edits and how they apply.
//!
//! An edit is either an exact search/replace on a file the model was shown (the smallest
//! possible diff) or a whole new file. Applying is idempotent, so a resumed run that replays the
//! same model reply over an already edited file is a no-op rather than an error.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub path: String,
    /// Exact text to replace; it must occur exactly once. Empty: `replace` is the whole file.
    #[serde(default)]
    pub find: String,
    #[serde(default)]
    pub replace: String,
}

impl Edit {
    pub fn is_whole_file(&self) -> bool {
        self.find.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Changed(String),
    /// The file already holds the result (a replayed edit).
    AlreadyApplied,
}

/// The new content of `edit.path`, given its current content (`None`: the file does not exist).
/// `Err` is feedback for the model.
pub fn apply(current: Option<&str>, edit: &Edit) -> Result<Applied, String> {
    if edit.is_whole_file() {
        return Ok(match current {
            Some(c) if c == edit.replace => Applied::AlreadyApplied,
            _ => Applied::Changed(edit.replace.clone()),
        });
    }
    let Some(current) = current else {
        return Err(format!(
            "`{}` does not exist; create it with an empty `find` and the full content",
            edit.path
        ));
    };
    // Files with Windows line endings: match the model's `\n` text against `\r\n`.
    let (find, replace) = if current.contains("\r\n") && !edit.find.contains("\r\n") {
        (edit.find.replace('\n', "\r\n"), edit.replace.replace('\n', "\r\n"))
    } else {
        (edit.find.clone(), edit.replace.clone())
    };
    match current.matches(&find).count() {
        1 => Ok(Applied::Changed(current.replacen(&find, &replace, 1))),
        0 if !replace.trim().is_empty() && current.contains(&replace) => Ok(Applied::AlreadyApplied),
        0 => Err(format!(
            "the `find` text for `{}` is not in the file; copy it exactly, including whitespace, from the current \
             content shown",
            edit.path
        )),
        n => Err(format!(
            "the `find` text for `{}` occurs {n} times; include enough surrounding lines to make it unique",
            edit.path
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(find: &str, replace: &str) -> Edit {
        Edit {
            path: "src/lib.rs".into(),
            find: find.into(),
            replace: replace.into(),
        }
    }

    #[test]
    fn replaces_exactly_once() {
        let file = "fn a() {}\nfn b() {}\n";
        assert_eq!(
            apply(Some(file), &edit("fn b() {}", "fn b() { 1 }")),
            Ok(Applied::Changed("fn a() {}\nfn b() { 1 }\n".into()))
        );
        assert!(
            apply(Some(file), &edit("fn c()", "x"))
                .unwrap_err()
                .contains("not in the file")
        );
        assert!(
            apply(Some("x\nx\n"), &edit("x", "y"))
                .unwrap_err()
                .contains("occurs 2 times")
        );
    }

    #[test]
    fn replays_are_no_ops() {
        let edited = "fn a() {}\nfn b() { 1 }\n";
        assert_eq!(
            apply(Some(edited), &edit("fn b() {}", "fn b() { 1 }")),
            Ok(Applied::AlreadyApplied)
        );
        let whole = Edit {
            path: "src/new.rs".into(),
            find: String::new(),
            replace: "pub fn x() {}\n".into(),
        };
        assert_eq!(apply(Some("pub fn x() {}\n"), &whole), Ok(Applied::AlreadyApplied));
        assert_eq!(apply(None, &whole), Ok(Applied::Changed("pub fn x() {}\n".into())));
    }

    #[test]
    fn handles_crlf_files_and_missing_files() {
        let file = "fn a() {}\r\nfn b() {}\r\n";
        assert_eq!(
            apply(Some(file), &edit("fn a() {}\nfn b() {}", "fn a() {}\nfn c() {}")),
            Ok(Applied::Changed("fn a() {}\r\nfn c() {}\r\n".into()))
        );
        assert!(apply(None, &edit("x", "y")).unwrap_err().contains("does not exist"));
    }
}
