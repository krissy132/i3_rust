//! Line-based framing for the IPC protocol.
//!
//! Every message is exactly one `\n`-terminated JSON object. This module is
//! platform-independent (it only works on `BufRead`/`Write`), so the framing
//! logic is fully unit-testable on any platform; the actual Unix socket lives
//! in [`crate::socket`].

use std::io::{self, BufRead, Write};

/// Read one line from the stream.
///
/// Returns `Ok(Some(line))` without the trailing newline, `Ok(None)` at EOF,
/// or an I/O error. Lines longer than 1 MiB are rejected to avoid unbounded
/// memory use from a hostile peer.
pub fn read_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    const MAX_LINE_BYTES: usize = 1024 * 1024;
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes > MAX_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("IPC line exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    if bytes == 0 {
        // EOF with no data at all.
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
    }
    Ok(Some(line))
}

/// Write one line (with trailing newline) to the stream.
pub fn write_line(writer: &mut impl Write, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_strips_newline() {
        let mut reader = Cursor::new(b"hello\nworld\n");
        assert_eq!(read_line(&mut reader).unwrap().unwrap(), "hello");
        assert_eq!(read_line(&mut reader).unwrap().unwrap(), "world");
    }

    #[test]
    fn read_eof_returns_none() {
        let mut reader = Cursor::new(b"");
        assert!(read_line(&mut reader).unwrap().is_none());
    }

    #[test]
    fn read_partial_line_without_newline_still_returns() {
        // A peer that closes without a trailing newline: we still get the data.
        let mut reader = Cursor::new(b"partial");
        assert_eq!(read_line(&mut reader).unwrap().unwrap(), "partial");
    }

    #[test]
    fn read_rejects_oversized_lines() {
        let big = "x".repeat(1024 * 1024 + 10);
        let mut reader = Cursor::new(big.into_bytes());
        let err = read_line(&mut reader).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn write_appends_newline() {
        let mut buf = Vec::new();
        write_line(&mut buf, "payload").unwrap();
        assert_eq!(buf, b"payload\n");
    }

    #[test]
    fn roundtrip_many_lines() {
        let mut buf = Vec::new();
        for i in 0..100 {
            write_line(&mut buf, &format!("line-{i}")).unwrap();
        }
        let mut reader = Cursor::new(buf);
        for i in 0..100 {
            assert_eq!(
                read_line(&mut reader).unwrap().unwrap(),
                format!("line-{i}")
            );
        }
        assert!(read_line(&mut reader).unwrap().is_none());
    }
}
