use std::io::{self, BufRead};

/// Reads one UTF-8 line without its LF or CRLF terminator, shared with the WASI runtime.
pub(crate) fn read_line(mut input: impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}
