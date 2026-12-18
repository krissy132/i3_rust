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
    let mut line = Vec::new();
    let mut found_newline = false;

    loop {
        let (consumed, newline) = {
            // Retry interrupted reads, matching `BufRead::read_line`. Most
            // importantly, inspect at most one byte beyond the limit instead
            // of allocating until a peer chooses to send a newline or EOF.
            let available = match reader.fill_buf() {
                Ok(available) => available,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if available.is_empty() {
                break;
            }
            let remaining = MAX_LINE_BYTES + 1 - line.len();
            let inspected = &available[..available.len().min(remaining)];
            let newline = inspected.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(inspected.len(), |index| index + 1);
            line.extend_from_slice(&inspected[..consumed]);
            (consumed, newline.is_some())
        };
        reader.consume(consumed);
        found_newline = newline;
        if line.len() > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPC line exceeds {MAX_LINE_BYTES} bytes"),
            ));
        }
        if found_newline {
            break;
        }
    }

    if line.is_empty() {
        return Ok(None);
    }
    if found_newline {
        line.pop();
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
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
    fn read_rejects_an_unterminated_stream_without_waiting_for_eof() {
        struct Endless;
        impl std::io::Read for Endless {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                buffer.fill(b'x');
                Ok(buffer.len())
            }
        }
        impl std::io::BufRead for Endless {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Ok(&[b'x'; 64])
            }
            fn consume(&mut self, _amount: usize) {}
        }

        let err = read_line(&mut Endless).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_accepts_the_exact_limit() {
        let mut without_newline = Cursor::new(vec![b'x'; 1024 * 1024]);
        assert_eq!(
            read_line(&mut without_newline).unwrap().unwrap().len(),
            1024 * 1024
        );

        let mut with_newline = Cursor::new([vec![b'x'; 1024 * 1024 - 1], vec![b'\n']].concat());
        assert_eq!(
            read_line(&mut with_newline).unwrap().unwrap().len(),
            1024 * 1024 - 1
        );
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
