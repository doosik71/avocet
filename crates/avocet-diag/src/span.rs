use serde::{Deserialize, Serialize};

use crate::ai_json::{DiagnosticSpan, SpanRole, TextEdit};

/// Half-open byte range `[start, end)` within a source file.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn point(offset: usize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    pub const fn merge(self, other: Self) -> Self {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// 1-based line and column (Unicode scalar value column) position.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

/// In-memory source file with fast byte-offset to `(line, col)` mapping.
#[derive(Clone, Debug)]
pub struct SourceFile {
    name: String,
    content: String,
    line_starts: Vec<usize>,
}

impl SourceFile {
    pub fn new(name: impl Into<String>, content: impl Into<String>) -> Self {
        let content = content.into();
        let mut line_starts = vec![0];
        for (idx, byte) in content.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            name: name.into(),
            content,
            line_starts,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    fn clamp_to_char_boundary(&self, offset: usize) -> usize {
        let mut idx = offset.min(self.content.len());
        while idx > 0 && !self.content.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }

    /// Converts a byte offset to 1-based `(line, col)`. Never panics.
    pub fn line_col(&self, byte_offset: usize) -> LineCol {
        let offset = self.clamp_to_char_boundary(byte_offset);
        let line_idx = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let col_chars = self.content[line_start..offset].chars().count();
        LineCol {
            line: line_idx + 1,
            col: col_chars + 1,
        }
    }

    /// Returns the source line text for a 1-based line number (without trailing newline).
    pub fn line_text(&self, line_1based: usize) -> &str {
        if line_1based == 0 || line_1based > self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[line_1based - 1];
        let end = if line_1based < self.line_starts.len() {
            self.line_starts[line_1based]
        } else {
            self.content.len()
        };
        self.content[start..end].trim_end_matches(['\r', '\n'])
    }

    /// Safely slices source text for a `ByteSpan`.
    pub fn slice(&self, span: ByteSpan) -> &str {
        let start = self.clamp_to_char_boundary(span.start);
        let end = self.clamp_to_char_boundary(span.end).max(start);
        &self.content[start..end]
    }

    /// Converts a `ByteSpan` into an AI-JSON `DiagnosticSpan`.
    pub fn diagnostic_span(
        &self,
        span: ByteSpan,
        role: SpanRole,
        label: Option<String>,
        include_snippet: bool,
    ) -> DiagnosticSpan {
        let start = self.line_col(span.start);
        let end = self.line_col(span.end);
        let col_end = if end.line == start.line {
            end.col.max(start.col)
        } else {
            let line_len = self.line_text(start.line).chars().count() + 1;
            line_len.max(start.col)
        };
        let snippet = if include_snippet {
            Some(self.line_text(start.line).trim().to_string())
        } else {
            None
        };
        DiagnosticSpan {
            role,
            file: self.name.clone(),
            line: start.line,
            col_start: start.col,
            col_end,
            snippet,
            label,
        }
    }

    /// Converts a `ByteSpan` and replacement string into an AI-JSON `TextEdit`.
    pub fn text_edit(&self, span: ByteSpan, replacement: impl Into<String>) -> TextEdit {
        let start = self.line_col(span.start);
        let end = self.line_col(span.end);
        TextEdit {
            file: self.name.clone(),
            line_start: start.line,
            col_start: start.col,
            line_end: end.line,
            col_end: end.col,
            replacement: replacement.into(),
        }
    }
}
