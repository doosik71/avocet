//! In-memory deterministic patch application and unified diff generation.

use std::fmt::Write;

use avocet_diag::TextEdit;

/// Applies a set of 1-based `(line, col)` `TextEdit`s to `content` in memory without touching disk.
pub fn apply_text_edits(content: &str, edits: &[TextEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("patch contains no machine-applicable edits".to_string());
    }

    let line_starts = compute_line_starts(content);
    let mut byte_edits: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());

    for edit in edits {
        let start =
            line_col_to_byte_offset(content, &line_starts, edit.line_start, edit.col_start)?;
        let end = line_col_to_byte_offset(content, &line_starts, edit.line_end, edit.col_end)?;
        if start > end {
            return Err(format!(
                "invalid edit range: start ({}:{}) > end ({}:{})",
                edit.line_start, edit.col_start, edit.line_end, edit.col_end
            ));
        }
        byte_edits.push((start, end, edit.replacement.as_str()));
    }

    // Sort descending by start offset so earlier offsets stay valid when mutating the buffer.
    byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    // Reject overlapping edits
    for pair in byte_edits.windows(2) {
        let (later_start, _, _) = pair[0];
        let (_, earlier_end, _) = pair[1];
        if earlier_end > later_start {
            return Err("overlapping text edits in patch".to_string());
        }
    }

    let mut updated = content.to_string();
    for (start, end, replacement) in byte_edits {
        updated.replace_range(start..end, replacement);
    }

    Ok(updated)
}

/// Generates a concise unified-style diff between `before` and `after`.
pub fn format_diff(file: &str, before: &str, after: &str) -> String {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let mut out = String::new();
    let _ = writeln!(out, "--- a/{file}");
    let _ = writeln!(out, "+++ b/{file}");

    let max_len = old_lines.len().max(new_lines.len());
    for i in 0..max_len {
        let old = old_lines.get(i).copied();
        let new = new_lines.get(i).copied();
        if old == new {
            continue;
        }
        let line_no = i + 1;
        let _ = writeln!(out, "@@ line {line_no} @@");
        if let Some(o) = old {
            let _ = writeln!(out, "-{o}");
        }
        if let Some(n) = new {
            let _ = writeln!(out, "+{n}");
        }
    }
    out
}

fn compute_line_starts(content: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, b) in content.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_col_to_byte_offset(
    content: &str,
    line_starts: &[usize],
    line_1based: usize,
    col_1based: usize,
) -> Result<usize, String> {
    if line_1based == 0 || line_1based > line_starts.len() {
        return Err(format!("line {line_1based} is out of bounds"));
    }
    let line_start = line_starts[line_1based - 1];
    let line_end = if line_1based < line_starts.len() {
        line_starts[line_1based]
    } else {
        content.len()
    };
    let line_slice = &content[line_start..line_end];

    let target_chars = col_1based.saturating_sub(1);
    let mut byte_in_line = 0usize;
    for (count, (idx, _)) in line_slice.char_indices().enumerate() {
        if count == target_chars {
            return Ok(line_start + idx);
        }
        byte_in_line = idx;
    }

    // Clamp cleanly to end of line (before `\r\n` or `\n` if col points past last char)
    let trimmed_len = line_slice.trim_end_matches(['\r', '\n']).len();
    if target_chars >= line_slice[..trimmed_len].chars().count() {
        Ok(line_start + trimmed_len)
    } else {
        Ok(line_start + byte_in_line)
    }
}
