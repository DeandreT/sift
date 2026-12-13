//! Bounded JSON Lines framing. Decoding a complete record belongs to the
//! typed CLI protocol; this layer never interprets or echoes an input record.

use std::io::{BufRead, ErrorKind};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FrameError {
    Io(ErrorKind),
    TooLong,
    Incomplete,
}

/// Reads one LF-terminated record. The byte limit excludes LF; a preceding
/// CR counts toward the limit and can be handled as JSON whitespace.
/// An incomplete or oversized record is terminal for the stdio session.
pub(super) fn read_record(
    reader: &mut impl BufRead,
    limit: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut record = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(FrameError::Io(error.kind())),
        };
        if available.is_empty() {
            return if record.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Incomplete)
            };
        }
        let remaining = limit - record.len();
        let inspected = remaining.saturating_add(1).min(available.len());
        let newline = available[..inspected]
            .iter()
            .position(|&byte| byte == b'\n');
        let size = newline.unwrap_or(available.len());
        if size > remaining {
            return Err(FrameError::TooLong);
        }
        record.extend_from_slice(&available[..size]);
        reader.consume(size + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(record));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor};

    use super::*;

    #[test]
    fn records_can_span_reads_without_consuming_the_next_request() {
        let input = "é\r\n{}\n\n";
        let mut reader = BufReader::with_capacity(1, Cursor::new(input));
        assert_eq!(
            read_record(&mut reader, 3),
            Ok(Some("é\r".as_bytes().to_vec()))
        );
        assert_eq!(read_record(&mut reader, 3), Ok(Some(b"{}".to_vec())));
        assert_eq!(read_record(&mut reader, 3), Ok(Some(Vec::new())));
        assert_eq!(read_record(&mut reader, 3), Ok(None));
    }

    #[test]
    fn an_unterminated_request_is_not_dispatched_at_eof() {
        let mut reader = Cursor::new(b"{}\n{}");
        assert_eq!(read_record(&mut reader, 2), Ok(Some(b"{}".to_vec())));
        assert_eq!(read_record(&mut reader, 2), Err(FrameError::Incomplete));
    }

    #[test]
    fn oversized_input_fails_at_the_bound_without_echoing_it() {
        let mut reader = BufReader::with_capacity(1, Cursor::new(b"secret\n{}\n"));
        let error = read_record(&mut reader, 3).unwrap_err();
        assert_eq!(error, FrameError::TooLong);
        assert_eq!(format!("{error:?}"), "TooLong");
        assert_eq!(reader.get_ref().position(), 4);
        assert_eq!(reader.buffer(), b"r");
    }
}
