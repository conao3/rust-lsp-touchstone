//! The base protocol framing: a header part of `Name: value\r\n` fields ended by `\r\n`,
//! followed by a body of exactly `Content-Length` bytes.

use std::io::{self, BufRead, Read};

use serde::Serialize;

use crate::codes;
use crate::finding::{Finding, Severity};

pub(crate) const INVALID_UTF8: &str = codes::FRAMING_CONTENT_NOT_UTF8;

const DEFAULT_MIME: &str = "application/vscode-jsonrpc";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Frame {
    pub offset: u64,
    pub content_length: usize,
    #[serde(skip)]
    pub body: Vec<u8>,
    pub findings: Vec<Finding>,
}

#[derive(Debug)]
pub enum FramingError {
    Io(io::Error),
    Fatal(Finding),
}

impl From<io::Error> for FramingError {
    fn from(err: io::Error) -> Self {
        FramingError::Io(err)
    }
}

/// How much one frame may take. Past a limit the stream cannot be read further.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most bytes of one header line, with its terminator.
    pub header_line_bytes: usize,
    /// The most fields of one header part.
    pub header_lines: usize,
    /// The largest `Content-Length`.
    pub content_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            header_line_bytes: 16 * 1024,
            header_lines: 64,
            content_bytes: 256 * 1024 * 1024,
        }
    }
}

pub struct FrameReader<R> {
    inner: R,
    offset: u64,
    limits: Limits,
    /// The findings of a frame that then failed.
    unreported: Vec<Finding>,
}

impl<R: BufRead> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self::with_limits(inner, Limits::default())
    }

    pub fn with_limits(inner: R, limits: Limits) -> Self {
        FrameReader {
            inner,
            offset: 0,
            limits,
            unreported: Vec::new(),
        }
    }

    /// Reads the next frame. After a [`FramingError::Fatal`], [`FrameReader::take_findings`] has
    /// what was found in the same frame before.
    pub fn read_frame(&mut self) -> Result<Option<Frame>, FramingError> {
        let mut findings = Vec::new();
        let result = self.read_frame_into(&mut findings);
        if let Err(FramingError::Fatal(fatal)) = &result {
            // Conflicting lengths are one mistake, found twice on the same line.
            findings.retain(|f| (f.code, f.offset) != (fatal.code, fatal.offset));
        }
        self.unreported = findings;
        result
    }

    /// Takes the findings of the frame the last [`FrameReader::read_frame`] failed on, without
    /// the fatal one, in the order they were found.
    pub fn take_findings(&mut self) -> Vec<Finding> {
        std::mem::take(&mut self.unreported)
    }

    fn read_frame_into(
        &mut self,
        findings: &mut Vec<Finding>,
    ) -> Result<Option<Frame>, FramingError> {
        let start = self.offset;
        let mut content_length: Option<usize> = None;
        let mut content_type_seen = false;
        let mut lines = 0usize;

        loop {
            let line_offset = self.offset;
            let mut line = Vec::new();
            let n = (&mut self.inner)
                .take(self.limits.header_line_bytes as u64 + 1)
                .read_until(b'\n', &mut line)?;
            self.offset += n as u64;
            if n == 0 {
                if lines == 0 {
                    return Ok(None);
                }
                return Err(FramingError::Fatal(Finding::new(
                    Severity::Error,
                    codes::FRAMING_UNEXPECTED_EOF_IN_HEADER,
                    "the stream ended inside a header part",
                    line_offset,
                )));
            }
            if n > self.limits.header_line_bytes {
                return Err(FramingError::Fatal(Finding::new(
                    Severity::Error,
                    codes::FRAMING_HEADER_LINE_TOO_LONG,
                    format!(
                        "a header line is longer than {} bytes",
                        self.limits.header_line_bytes
                    ),
                    line_offset,
                )));
            }
            lines += 1;

            if line.last() != Some(&b'\n') {
                return Err(FramingError::Fatal(Finding::new(
                    Severity::Error,
                    codes::FRAMING_UNEXPECTED_EOF_IN_HEADER,
                    "the stream ended inside a header field",
                    line_offset,
                )));
            }
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            } else {
                findings.push(Finding::new(
                    Severity::Error,
                    codes::FRAMING_HEADER_LINE_TERMINATOR,
                    "a header line must end with \\r\\n, not a bare \\n",
                    line_offset,
                ));
            }

            if line.is_empty() {
                break;
            }
            if lines > self.limits.header_lines {
                return Err(FramingError::Fatal(Finding::new(
                    Severity::Error,
                    codes::FRAMING_TOO_MANY_HEADER_LINES,
                    format!(
                        "the header part has more than {} fields",
                        self.limits.header_lines
                    ),
                    line_offset,
                )));
            }

            if !line.is_ascii() {
                findings.push(Finding::new(
                    Severity::Error,
                    codes::FRAMING_HEADER_NOT_ASCII,
                    "the header part must be ASCII",
                    line_offset,
                ));
            }
            let text = String::from_utf8_lossy(&line);
            let Some((name, value)) = text.split_once(": ") else {
                findings.push(Finding::new(
                    Severity::Error,
                    codes::FRAMING_HEADER_FIELD_SEPARATOR,
                    format!("the header field {text:?} must separate name and value with ': '"),
                    line_offset,
                ));
                continue;
            };

            if name.eq_ignore_ascii_case("Content-Length") {
                if content_length.is_some() {
                    findings.push(Finding::new(
                        Severity::Error,
                        codes::FRAMING_DUPLICATE_CONTENT_LENGTH,
                        "the header part has more than one Content-Length field",
                        line_offset,
                    ));
                }
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    findings.push(Finding::new(
                        Severity::Error,
                        codes::FRAMING_CONTENT_LENGTH_NOT_A_NUMBER,
                        format!("Content-Length {value:?} is not a decimal number"),
                        line_offset,
                    ));
                }
                // Leniently trim and parse (e.g. "+5", " 5", "5 ") so we can keep reading
                // subsequent frames after recording `framing/content-length-not-a-number`.
                match value.trim().parse::<usize>() {
                    Ok(length) if content_length.is_none_or(|first| first == length) => {
                        content_length = Some(length);
                    }
                    Ok(_) => {
                        return Err(FramingError::Fatal(Finding::new(
                            Severity::Error,
                            codes::FRAMING_DUPLICATE_CONTENT_LENGTH,
                            "conflicting Content-Length fields make the end of the frame ambiguous",
                            line_offset,
                        )));
                    }
                    Err(_) => {
                        return Err(FramingError::Fatal(Finding::new(
                            Severity::Error,
                            codes::FRAMING_CONTENT_LENGTH_UNREADABLE,
                            format!("Content-Length {value:?} cannot be read as a length"),
                            line_offset,
                        )));
                    }
                }
            } else if name.eq_ignore_ascii_case("Content-Type") {
                if content_type_seen {
                    findings.push(Finding::new(
                        Severity::Error,
                        codes::FRAMING_DUPLICATE_CONTENT_TYPE,
                        "the header part has more than one Content-Type field",
                        line_offset,
                    ));
                }
                content_type_seen = true;
                check_content_type(value, line_offset, findings);
            } else {
                findings.push(Finding::new(
                    Severity::Warning,
                    codes::FRAMING_UNKNOWN_HEADER_FIELD,
                    format!("the specification defines no header field named {name:?}"),
                    line_offset,
                ));
            }
        }

        let Some(content_length) = content_length else {
            return Err(FramingError::Fatal(Finding::new(
                Severity::Error,
                codes::FRAMING_MISSING_CONTENT_LENGTH,
                "the header part has no Content-Length field",
                start,
            )));
        };

        let body_offset = self.offset;
        let mut body = Vec::new();
        let limit = self.limits.content_bytes;
        let received = if content_length <= limit {
            (&mut self.inner)
                .take(content_length as u64)
                .read_to_end(&mut body)?
        } else {
            // The content is not kept, but a stream that ends before the limit is a truncated one.
            let received = io::copy(
                &mut (&mut self.inner).take(limit as u64 + 1),
                &mut io::sink(),
            )?;
            if received > limit as u64 {
                return Err(FramingError::Fatal(Finding::new(
                    Severity::Error,
                    codes::FRAMING_CONTENT_TOO_LARGE,
                    format!("Content-Length {content_length} is over the limit of {limit} bytes"),
                    body_offset,
                )));
            }
            received as usize
        };
        if received < content_length {
            return Err(FramingError::Fatal(Finding::new(
                Severity::Error,
                codes::FRAMING_UNEXPECTED_EOF_IN_BODY,
                format!("the stream ended before {content_length} bytes of content"),
                body_offset,
            )));
        }
        self.offset += content_length as u64;

        match std::str::from_utf8(&body) {
            Err(_) => findings.push(Finding::new(
                Severity::Error,
                INVALID_UTF8,
                "the content is not valid UTF-8",
                body_offset,
            )),
            Ok(text) => {
                if let Err(err) = serde_json::from_str::<serde_json::Value>(text) {
                    findings.push(Finding::new(
                        Severity::Error,
                        codes::FRAMING_CONTENT_NOT_JSON,
                        format!(
                            "the content is not one JSON value of exactly Content-Length bytes: {err}"
                        ),
                        body_offset,
                    ));
                }
            }
        }

        Ok(Some(Frame {
            offset: start,
            content_length,
            body,
            findings: std::mem::take(findings),
        }))
    }
}

fn check_content_type(value: &str, offset: u64, findings: &mut Vec<Finding>) {
    let mut parts = value.split(';').map(str::trim);
    let mime = parts.next().unwrap_or_default();
    if !mime.eq_ignore_ascii_case(DEFAULT_MIME) {
        findings.push(Finding::new(
            Severity::Warning,
            codes::FRAMING_CONTENT_TYPE_MIME,
            format!("Content-Type {mime:?} is not {DEFAULT_MIME:?}"),
            offset,
        ));
    }
    for param in parts {
        let Some((key, charset)) = param.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("charset") {
            continue;
        }
        let charset = charset.trim().trim_matches('"');
        if charset.eq_ignore_ascii_case("utf-8") {
            continue;
        }
        if charset.eq_ignore_ascii_case("utf8") {
            findings.push(Finding::new(
                Severity::Warning,
                codes::FRAMING_CHARSET_UTF8_ALIAS,
                "charset \"utf8\" is accepted for backwards compatibility; the specification uses \"utf-8\"",
                offset,
            ));
        } else {
            findings.push(Finding::new(
                Severity::Error,
                codes::FRAMING_CHARSET_UNSUPPORTED,
                format!("charset {charset:?} is not supported; only \"utf-8\" is"),
                offset,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(input: &[u8]) -> (Vec<Frame>, Option<FramingError>) {
        let mut reader = FrameReader::new(input);
        let mut frames = Vec::new();
        loop {
            match reader.read_frame() {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => return (frames, None),
                Err(err) => return (frames, Some(err)),
            }
        }
    }

    fn codes(frame: &Frame) -> Vec<&'static str> {
        frame.findings.iter().map(|f| f.code).collect()
    }

    fn fatal_code(err: Option<FramingError>) -> &'static str {
        match err {
            Some(FramingError::Fatal(finding)) => finding.code,
            other => panic!("expected a fatal finding, got {other:?}"),
        }
    }

    #[test]
    fn reads_consecutive_frames_without_findings() {
        let input = b"Content-Length: 2\r\n\r\n{}Content-Length: 2\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n[]";
        let (frames, err) = read_all(input);
        assert!(err.is_none());
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].offset, 0);
        assert_eq!(frames[1].offset, 23);
        assert_eq!(frames[1].body, b"[]");
        assert!(frames.iter().all(|f| f.findings.is_empty()));
    }

    #[test]
    fn content_length_counts_utf8_bytes_not_characters() {
        let body = "{\"a\":\"日本語😀\"}";
        let ok = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let (frames, err) = read_all(ok.as_bytes());
        assert!(err.is_none());
        assert!(frames[0].findings.is_empty());

        let chars = format!("Content-Length: {}\r\n\r\n{body}", body.chars().count());
        let (frames, _) = read_all(chars.as_bytes());
        assert_eq!(codes(&frames[0]), vec!["framing/content-not-json"]);
    }

    #[test]
    fn bare_newline_is_an_error_but_still_read() {
        let (frames, err) = read_all(b"Content-Length: 2\n\n{}");
        assert!(err.is_none());
        assert_eq!(
            codes(&frames[0]),
            vec![
                "framing/header-line-terminator",
                "framing/header-line-terminator"
            ]
        );
    }

    #[test]
    fn missing_content_length_is_fatal() {
        let (_, err) = read_all(b"Content-Type: application/vscode-jsonrpc\r\n\r\n{}");
        assert_eq!(fatal_code(err), "framing/missing-content-length");
    }

    #[test]
    fn a_fatal_finding_keeps_the_earlier_ones_of_its_frame() {
        let earlier = |input: &[u8]| {
            let mut reader = FrameReader::new(input);
            while let Ok(Some(_)) = reader.read_frame() {}
            let findings = reader.take_findings();
            assert!(reader.take_findings().is_empty());
            findings.iter().map(|f| f.code).collect::<Vec<_>>()
        };
        assert_eq!(
            earlier(b"Content-Length:5\r\n\r\n"),
            ["framing/header-field-separator"]
        );
        assert_eq!(
            earlier(b"X-Foo: 1\r\nContent-Length: 5x\r\n\r\n"),
            [
                "framing/unknown-header-field",
                "framing/content-length-not-a-number"
            ]
        );
        // The findings of a frame that was read belong to that frame only.
        assert!(earlier(b"X-Foo: 1\r\nContent-Length: 2\r\n\r\n{}").is_empty());
        // Two lengths that conflict are reported once, by the fatal finding.
        assert!(earlier(b"Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}").is_empty());
    }

    #[test]
    fn truncated_body_is_fatal() {
        let (_, err) = read_all(b"Content-Length: 10\r\n\r\n{}");
        assert_eq!(fatal_code(err), "framing/unexpected-eof-in-body");
    }

    #[test]
    fn eof_inside_header_is_fatal() {
        let (_, err) = read_all(b"Content-Length: 2\r\n");
        assert_eq!(fatal_code(err), "framing/unexpected-eof-in-header");
    }

    #[test]
    fn content_type_findings() {
        let (frames, _) = read_all(
            b"Content-Length: 2\r\nContent-Type: application/vscode-jsonrpc; charset=utf8\r\n\r\n{}",
        );
        assert_eq!(codes(&frames[0]), vec!["framing/charset-utf8-alias"]);

        let (frames, _) = read_all(
            b"Content-Length: 2\r\nContent-Type: application/json; charset=latin1\r\n\r\n{}",
        );
        assert_eq!(
            codes(&frames[0]),
            vec!["framing/content-type-mime", "framing/charset-unsupported"]
        );
    }

    #[test]
    fn header_field_findings() {
        let (frames, _) = read_all(
            b"Content-Length:2\r\nContent-Length: 2\r\nContent-Length: 2\r\nX-Foo: 1\r\n\r\n{}",
        );
        assert_eq!(
            codes(&frames[0]),
            vec![
                "framing/header-field-separator",
                "framing/duplicate-content-length",
                "framing/unknown-header-field"
            ]
        );
    }

    #[test]
    fn conflicting_content_lengths_stop_at_the_second_header() {
        let (frames, err) = read_all(b"Content-Length: 2\r\ncontent-length: 3\r\n\r\n{}");
        assert!(frames.is_empty());
        let Some(FramingError::Fatal(finding)) = err else {
            panic!("expected a fatal framing finding");
        };
        assert_eq!(finding.code, "framing/duplicate-content-length");
        assert_eq!(finding.offset, 19);
    }

    #[test]
    fn fragmented_reads_keep_byte_offsets_and_recover_after_bad_content() {
        let input = b"Content-Length: 3\r\n\r\n\"\xff\"Content-Length: 2\r\n\r\n{}";
        let mut reader = FrameReader::new(io::BufReader::with_capacity(1, &input[..]));
        let malformed = reader.read_frame().unwrap().unwrap();
        assert_eq!(malformed.body, b"\"\xff\"");
        assert_eq!(codes(&malformed), vec![INVALID_UTF8]);
        assert_eq!(malformed.findings[0].offset, 21);
        let next = reader.read_frame().unwrap().unwrap();
        assert_eq!(next.offset, 24);
        assert_eq!(next.body, b"{}");
        assert!(next.findings.is_empty());
        assert!(reader.read_frame().unwrap().is_none());
    }

    #[test]
    fn malformed_json_uses_its_body_offset_without_losing_the_next_frame() {
        let (frames, err) = read_all(
            b"Content-Length: 2\r\n\r\n{}Content-Length: 1\r\n\r\n{Content-Length: 2\r\n\r\n[]",
        );
        assert!(err.is_none());
        assert_eq!(frames.len(), 3);
        assert_eq!(codes(&frames[1]), vec!["framing/content-not-json"]);
        assert_eq!(frames[1].findings[0].offset, 44);
        assert!(frames[2].findings.is_empty());
    }

    #[test]
    fn content_length_with_sign_is_an_error() {
        let (frames, _) = read_all(b"Content-Length: +2\r\n\r\n{}");
        assert_eq!(
            codes(&frames[0]),
            vec!["framing/content-length-not-a-number"]
        );
    }

    #[test]
    fn huge_content_length_is_a_finding_not_a_crash() {
        let (_, err) = read_all(b"Content-Length: 18446744073709551615\r\n\r\n{}");
        assert_eq!(fatal_code(err), "framing/unexpected-eof-in-body");
    }

    #[test]
    fn lenient_content_length_variants_report_error_and_keep_reading() {
        for input in [
            b"Content-Length:  2\r\n\r\n{}Content-Length: 2\r\n\r\n[]".as_slice(),
            b"Content-Length: 2 \r\n\r\n{}Content-Length: 2\r\n\r\n[]".as_slice(),
            b"Content-Length: +2\r\n\r\n{}Content-Length: 2\r\n\r\n[]".as_slice(),
        ] {
            let (frames, err) = read_all(input);
            assert!(err.is_none());
            assert_eq!(frames.len(), 2);
            assert_eq!(
                codes(&frames[0]),
                vec!["framing/content-length-not-a-number"]
            );
            assert!(frames[1].findings.is_empty());
        }
    }

    #[test]
    fn frames_over_a_limit_are_fatal() {
        let limits = Limits {
            header_line_bytes: 24,
            header_lines: 2,
            content_bytes: 4,
        };
        let code = |input: &str| {
            let mut reader = FrameReader::with_limits(input.as_bytes(), limits);
            loop {
                match reader.read_frame() {
                    Ok(Some(_)) => {}
                    Ok(None) => return None,
                    Err(err) => return Some(fatal_code(Some(err))),
                }
            }
        };
        assert_eq!(code("Content-Length: 4\r\n\r\n1234"), None);
        assert_eq!(code("Content-Length: 000004\r\n\r\n1234"), None);
        assert_eq!(
            code("Content-Length: 0000004\r\n\r\n1234"),
            Some("framing/header-line-too-long")
        );
        assert_eq!(code("X-A: 1\r\nContent-Length: 4\r\n\r\n1234"), None);
        assert_eq!(
            code("X-A: 1\r\nX-B: 1\r\nContent-Length: 4\r\n\r\n1234"),
            Some("framing/too-many-header-lines")
        );
        assert_eq!(
            code("Content-Length: 5\r\n\r\n12345"),
            Some("framing/content-too-large")
        );
        assert_eq!(
            code("Content-Length: 5\r\n\r\n1234"),
            Some("framing/unexpected-eof-in-body")
        );
        assert_eq!(
            code(&"x".repeat(1000)),
            Some("framing/header-line-too-long")
        );
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }

        fn range(&mut self, max: usize) -> usize {
            (self.next() as usize) % max
        }
    }

    #[test]
    fn write_frame_roundtrips_with_deterministic_fuzz() {
        let mut rng = Lcg(0x1234_5678_9abc_def0);
        for _ in 0..50 {
            let count = 1 + rng.range(6);
            let mut stream = Vec::new();
            let mut expected = Vec::new();
            for i in 0..count {
                let n = rng.range(1000);
                let body = format!(r#"{{"jsonrpc":"2.0","id":{i},"params":{{"n":{n}}}}}"#);
                crate::session::write_frame(&mut stream, body.as_bytes()).unwrap();
                expected.push(body.into_bytes());
            }
            let (frames, err) = read_all(&stream);
            assert!(err.is_none());
            assert_eq!(frames.len(), expected.len());
            let mut prev_offset = None;
            for (frame, body) in frames.iter().zip(&expected) {
                assert!(frame.findings.is_empty());
                assert_eq!(&frame.body, body);
                if let Some(prev) = prev_offset {
                    assert!(frame.offset > prev);
                }
                prev_offset = Some(frame.offset);
            }
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic_and_offsets_are_monotonic() {
        let mut rng = Lcg(0xfedc_ba98_7654_3210);
        let alphabet: &[&[u8]] = &[
            b"Content-Length: ",
            b"Content-Type: application/vscode-jsonrpc; charset=utf-8",
            b"\r\n",
            b"\n",
            b":",
            b"{}",
            b"[]",
            b"0",
            b"2",
            b"+2",
            b" ",
            b"\xff",
        ];
        for _ in 0..200 {
            let mut buf = Vec::new();
            let chunks = rng.range(24);
            for _ in 0..chunks {
                buf.extend_from_slice(alphabet[rng.range(alphabet.len())]);
            }
            let (frames, _) = read_all(&buf);
            let mut prev_offset = None;
            for frame in &frames {
                if let Some(prev) = prev_offset {
                    assert!(frame.offset >= prev);
                }
                prev_offset = Some(frame.offset);
            }
        }
    }
}
