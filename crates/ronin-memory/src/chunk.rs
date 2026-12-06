//! Splits long texts (source files, PR diffs, transcripts) into overlapping line-aligned chunks so
//! each embedding covers one idea and recall can point at a line range.

use ronin_core::ids::MemoryId;
use ronin_core::memory::MemoryRecord;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChunkConfig {
    pub max_chars: usize,
    /// Lines repeated at the start of the next chunk, so a function cut in two is findable from
    /// either side.
    pub overlap_lines: usize,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            max_chars: 1_600,
            overlap_lines: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub text: String,
    /// 1-based, inclusive.
    pub start_line: usize,
    pub end_line: usize,
}

pub fn chunk_text(text: &str, config: &ChunkConfig) -> Vec<Chunk> {
    let max = config.max_chars.max(1);
    // Hard-wrap single lines that are longer than a chunk (minified code, base64), keeping their
    // original line number.
    let mut lines: Vec<(usize, String)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() <= max {
            lines.push((n + 1, line.to_string()));
        } else {
            lines.extend(chars.chunks(max).map(|c| (n + 1, c.iter().collect())));
        }
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let mut end = start;
        let mut size = 0;
        while end < lines.len() {
            let add = lines[end].1.chars().count() + usize::from(end > start);
            if end > start && size + add > max {
                break;
            }
            size += add;
            end += 1;
        }
        let body: Vec<&str> = lines[start..end].iter().map(|(_, l)| l.as_str()).collect();
        chunks.push(Chunk {
            text: body.join("\n"),
            start_line: lines[start].0,
            end_line: lines[end - 1].0,
        });
        if end >= lines.len() {
            break;
        }
        // Always make progress, even when the overlap would cover the whole chunk.
        start = end.saturating_sub(config.overlap_lines).max(start + 1);
    }
    chunks
}

/// Returns the record unchanged when it fits; otherwise one record per chunk, each with a fresh
/// id, the `chunk` tag, and `source` suffixed with its line range (`src/lib.rs#L40-L92`).
pub fn chunk_record(record: &MemoryRecord, config: &ChunkConfig) -> Vec<MemoryRecord> {
    if record.text.chars().count() <= config.max_chars {
        return vec![record.clone()];
    }
    chunk_text(&record.text, config)
        .into_iter()
        .map(|chunk| {
            let mut part = record.clone();
            part.id = MemoryId::new();
            part.text = chunk.text;
            part.embedding = None;
            let range = format!("#L{}-L{}", chunk.start_line, chunk.end_line);
            part.metadata.source = Some(format!("{}{range}", record.metadata.source.as_deref().unwrap_or("")));
            if !part.metadata.tags.iter().any(|t| t == "chunk") {
                part.metadata.tags.push("chunk".into());
            }
            part
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::memory::MemoryKind;

    #[test]
    fn short_text_is_one_chunk() {
        let chunks = chunk_text("a\nb", &ChunkConfig::default());
        assert_eq!(
            chunks,
            vec![Chunk {
                text: "a\nb".into(),
                start_line: 1,
                end_line: 2
            }]
        );
    }

    #[test]
    fn chunks_respect_size_and_overlap() {
        let text: String = (1..=100).map(|n| format!("line {n:03}\n")).collect();
        let cfg = ChunkConfig {
            max_chars: 100,
            overlap_lines: 2,
        };
        let chunks = chunk_text(&text, &cfg);
        assert!(chunks.len() > 5);
        for c in &chunks {
            assert!(c.text.chars().count() <= 100, "{}", c.text.len());
        }
        for pair in chunks.windows(2) {
            assert_eq!(pair[1].start_line, pair[0].end_line - 1, "two lines of overlap");
        }
        assert_eq!(chunks.last().unwrap().end_line, 100);
    }

    #[test]
    fn long_lines_are_wrapped_and_progress_is_guaranteed() {
        let text = "x".repeat(250);
        let chunks = chunk_text(
            &text,
            &ChunkConfig {
                max_chars: 100,
                overlap_lines: 5,
            },
        );
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.start_line == 1));
    }

    #[test]
    fn records_get_line_ranges() {
        let mut r = MemoryRecord::new(
            MemoryKind::Code,
            (1..=60).map(|n| format!("fn f{n}() {{}}\n")).collect::<String>(),
        );
        r.metadata.source = Some("src/lib.rs".into());
        let parts = chunk_record(
            &r,
            &ChunkConfig {
                max_chars: 200,
                overlap_lines: 1,
            },
        );
        assert!(parts.len() > 1);
        assert!(
            parts[0]
                .metadata
                .source
                .as_deref()
                .unwrap()
                .starts_with("src/lib.rs#L1-L")
        );
        assert!(
            parts
                .iter()
                .all(|p| p.metadata.tags.contains(&"chunk".to_string()) && p.id != r.id)
        );
    }
}
