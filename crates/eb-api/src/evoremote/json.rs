//! Strict pre-scan for Controller JSON documents.
//!
//! `serde_json` stays the parser of record. This pass runs first and refuses
//! documents whose *structure* is ambiguous or out of bounds, so typed decoding
//! never has to guess:
//!
//! - invalid UTF-8;
//! - containers nested deeper than [`MAX_DEPTH`] (the scanner is iterative, so
//!   a hostile document cannot overflow the stack — it is simply refused);
//! - duplicate object keys (`serde_json` keeps the last one, other consumers
//!   keep the first; a document that disagrees with itself is rejected rather
//!   than resolved either way);
//! - trailing data after the top-level value.
//!
//! It is deliberately lenient about token-level grammar (`-}`, `1.5.5`, `tru`
//! …): those are syntax errors `serde_json` reports itself, and duplicating
//! that grammar here would only create two places to disagree. Input is
//! already bounded by the transport's response ceiling, so the scan is linear
//! in a size the caller chose.

use std::borrow::Cow;
use std::collections::HashSet;

/// Containers may nest this deep. The Controller's documents are four levels
/// at most (root → group → entry → field).
pub(crate) const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsonScanError {
    InvalidUtf8,
    DepthExceeded,
    DuplicateKey(String),
    Malformed {
        at: usize,
        reason: &'static str,
    },
}

impl std::fmt::Display for JsonScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUtf8 => f.write_str("response is not UTF-8"),
            Self::DepthExceeded => write!(f, "response nests deeper than {MAX_DEPTH} levels"),
            Self::DuplicateKey(key) => {
                // At most 64 characters of sender-supplied text reach the
                // message; the ellipsis says when there was more.
                let shown = truncate(key);
                if shown.len() == key.len() {
                    write!(f, "response repeats the object key {shown:?}")
                } else {
                    write!(f, "response repeats the object key {shown:?}…")
                }
            }
            Self::Malformed { at, reason } => {
                write!(f, "response is malformed at byte {at}: {reason}")
            }
        }
    }
}

fn truncate(value: &str) -> &str {
    match value.char_indices().nth(64) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

/// Reject `bytes` unless they are exactly one well-structured JSON value.
pub(crate) fn pre_scan(bytes: &[u8]) -> Result<(), JsonScanError> {
    let text = std::str::from_utf8(bytes).map_err(|_| JsonScanError::InvalidUtf8)?;
    let mut scanner = Scanner {
        text: text.as_bytes(),
        pos: 0,
    };
    scanner.run()
}

enum Frame<'a> {
    Object(HashSet<Cow<'a, str>>),
    Array,
}

struct Scanner<'a> {
    text: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn malformed(&self, reason: &'static str) -> JsonScanError {
        JsonScanError::Malformed {
            at: self.pos,
            reason,
        }
    }

    fn run(&mut self) -> Result<(), JsonScanError> {
        let mut stack: Vec<Frame<'a>> = Vec::new();
        // Every iteration of the outer loop starts at the first byte of a
        // value; every iteration of the inner loop closes one container or
        // steps to the next member of the innermost open one.
        'values: loop {
            self.skip_ws();
            match self.peek() {
                Some(b'{') => {
                    self.pos += 1;
                    if stack.len() >= MAX_DEPTH {
                        return Err(JsonScanError::DepthExceeded);
                    }
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                    } else {
                        let mut keys = HashSet::new();
                        self.object_key(&mut keys)?;
                        stack.push(Frame::Object(keys));
                        continue 'values;
                    }
                }
                Some(b'[') => {
                    self.pos += 1;
                    if stack.len() >= MAX_DEPTH {
                        return Err(JsonScanError::DepthExceeded);
                    }
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                    } else {
                        stack.push(Frame::Array);
                        continue 'values;
                    }
                }
                Some(b'"') => {
                    self.scan_string()?;
                }
                Some(b't') => self.scan_literal(b"true")?,
                Some(b'f') => self.scan_literal(b"false")?,
                Some(b'n') => self.scan_literal(b"null")?,
                Some(b'-') | Some(b'0'..=b'9') => self.scan_number()?,
                _ => return Err(self.malformed("expected a JSON value")),
            }
            loop {
                self.skip_ws();
                match stack.last_mut() {
                    None => {
                        if self.pos != self.text.len() {
                            return Err(self.malformed("trailing data after the JSON value"));
                        }
                        return Ok(());
                    }
                    Some(Frame::Object(keys)) => match self.peek() {
                        Some(b',') => {
                            self.pos += 1;
                            self.object_key(keys)?;
                            break;
                        }
                        Some(b'}') => {
                            self.pos += 1;
                            stack.pop();
                        }
                        _ => return Err(self.malformed("expected ',' or '}' in an object")),
                    },
                    Some(Frame::Array) => match self.peek() {
                        Some(b',') => {
                            self.pos += 1;
                            break;
                        }
                        Some(b']') => {
                            self.pos += 1;
                            stack.pop();
                        }
                        _ => return Err(self.malformed("expected ',' or ']' in an array")),
                    },
                }
            }
        }
    }

    /// A key is read as a string, checked against the object's earlier keys
    /// and followed by its colon. The caller is left at the member's value.
    fn object_key(&mut self, keys: &mut HashSet<Cow<'a, str>>) -> Result<(), JsonScanError> {
        self.skip_ws();
        if self.peek() != Some(b'"') {
            return Err(self.malformed("expected an object key"));
        }
        let key = self.scan_string()?;
        if keys.contains(key.as_ref()) {
            return Err(JsonScanError::DuplicateKey(key.into_owned()));
        }
        keys.insert(key);
        self.skip_ws();
        if self.peek() != Some(b':') {
            return Err(self.malformed("expected ':' after an object key"));
        }
        self.pos += 1;
        Ok(())
    }

    fn scan_literal(&mut self, literal: &[u8]) -> Result<(), JsonScanError> {
        if self.text[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.malformed("malformed literal"))
        }
    }

    fn scan_number(&mut self) -> Result<(), JsonScanError> {
        while matches!(
            self.peek(),
            Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        ) {
            self.pos += 1;
        }
        Ok(())
    }

    /// Consumes a string (the opening quote is under the cursor) and returns
    /// its decoded content. Only strings with an escape are allocated.
    fn scan_string(&mut self) -> Result<Cow<'a, str>, JsonScanError> {
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.pos += 1;
        let start = self.pos;
        let mut escaped = false;
        loop {
            match self.peek() {
                None => return Err(self.malformed("unterminated string")),
                Some(b'"') => break,
                Some(b'\\') => {
                    escaped = true;
                    self.scan_escape()?;
                }
                Some(byte) if byte < 0x20 => {
                    return Err(self.malformed("control character in a string"))
                }
                Some(_) => self.pos += 1,
            }
        }
        let raw = &self.text[start..self.pos];
        self.pos += 1;
        if escaped {
            decode_escaped(raw).map(Cow::Owned)
        } else {
            // The quotes are ASCII, so the slice starts and ends on a
            // character boundary of a document already validated as UTF-8.
            std::str::from_utf8(raw)
                .map(Cow::Borrowed)
                .map_err(|_| JsonScanError::InvalidUtf8)
        }
    }

    /// The cursor is on a backslash; leaves it just past the escape.
    fn scan_escape(&mut self) -> Result<(), JsonScanError> {
        self.pos += 1;
        match self.peek() {
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'u') => {
                self.pos += 1;
                for _ in 0..4 {
                    match self.peek() {
                        Some(byte) if byte.is_ascii_hexdigit() => self.pos += 1,
                        _ => return Err(self.malformed("malformed \\u escape")),
                    }
                }
                Ok(())
            }
            _ => Err(self.malformed("malformed escape")),
        }
    }
}

fn hex4(raw: &[u8], at: usize) -> Result<u32, JsonScanError> {
    let malformed = || JsonScanError::Malformed {
        at,
        reason: "malformed \\u escape",
    };
    let digits = raw.get(at..at + 4).ok_or_else(malformed)?;
    let text = std::str::from_utf8(digits).map_err(|_| malformed())?;
    u32::from_str_radix(text, 16).map_err(|_| malformed())
}

/// Decodes a string body that contains at least one escape. Surrogate pairs
/// are combined; a lone surrogate is refused rather than guessed at.
fn decode_escaped(raw: &[u8]) -> Result<String, JsonScanError> {
    let malformed = |at: usize| JsonScanError::Malformed {
        at,
        reason: "malformed string",
    };
    let mut out = String::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        let byte = raw[index];
        if byte != b'\\' {
            // The document is valid UTF-8 and no escape sequence can split a
            // multi-byte character, so this slice is always one character.
            let width = utf8_width(byte);
            let end = index + width;
            let piece = std::str::from_utf8(raw.get(index..end).ok_or_else(|| malformed(index))?)
                .map_err(|_| malformed(index))?;
            out.push_str(piece);
            index = end;
            continue;
        }
        index += 1;
        match raw.get(index) {
            Some(b'"') => out.push('"'),
            Some(b'\\') => out.push('\\'),
            Some(b'/') => out.push('/'),
            Some(b'b') => out.push('\u{8}'),
            Some(b'f') => out.push('\u{c}'),
            Some(b'n') => out.push('\n'),
            Some(b'r') => out.push('\r'),
            Some(b't') => out.push('\t'),
            Some(b'u') => {
                let high = hex4(raw, index + 1)?;
                index += 4;
                let code = if (0xd800..0xdbff).contains(&high) {
                    if raw.get(index + 1) != Some(&b'\\') || raw.get(index + 2) != Some(&b'u') {
                        return Err(JsonScanError::Malformed {
                            at: index,
                            reason: "lone high surrogate",
                        });
                    }
                    let low = hex4(raw, index + 3)?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return Err(JsonScanError::Malformed {
                            at: index,
                            reason: "lone high surrogate",
                        });
                    }
                    index += 6;
                    0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                } else if (0xdc00..=0xdfff).contains(&high) {
                    return Err(JsonScanError::Malformed {
                        at: index,
                        reason: "lone low surrogate",
                    });
                } else {
                    high
                };
                out.push(char::from_u32(code).ok_or_else(|| malformed(index))?);
            }
            _ => return Err(malformed(index)),
        }
        index += 1;
    }
    Ok(out)
}

fn utf8_width(byte: u8) -> usize {
    match byte {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(text: &str) -> Result<(), JsonScanError> {
        pre_scan(text.as_bytes())
    }

    #[test]
    fn accepts_the_controller_document_shapes() {
        for text in [
            "{}",
            "[]",
            "  {\"a\":1,\"b\":[true,false,null],\"c\":{\"d\":\"x\\u00e9y\"}}\n",
            "{\"empty\":{},\"list\":[[],[{}]]}",
            "{\"k\":\"\\ud83d\\ude00\",\"esc\":\"\\\"\\\\\\/\\b\\f\\n\\r\\t\"}",
            "{\"n\":-1.5e+10}",
            "{\"unicode\":\"中文😀\"}",
        ] {
            scan(text).unwrap_or_else(|error| panic!("{text:?}: {error}"));
        }
    }

    #[test]
    fn rejects_malformed_structure() {
        for text in [
            "",
            "{",
            "}",
            "[1,]",
            "{\"a\":1,}",
            "{\"a\" 1}",
            "{a:1}",
            "{\"a\":1} trailing",
            "{\"a\":1}{",
            "[1 2]",
            "{\"a\":\"unterminated",
            "{\"a\":\"raw\nnewline\"}",
            "{\"a\":\"bad\\x\"}",
            "{\"a\":\"bad\\u12g4\"}",
            "{\"a\":\"\\ud83d\"}",
            "{\"a\":\"\\ude00\"}",
            "{\"a\":\"\\ud83d\\u0041\"}",
            "{\"a\":\"\\ud83dx\"}",
            "{\"a\":tru}",
            "{\"a\":nul}",
            "{\"a\":+1}",
            "{\"a\":1,\"b\"\n}",
        ] {
            assert!(scan(text).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn token_grammar_is_left_to_serde_json() {
        // Deliberately not this pass's job: these pass the structural scan and
        // are rejected by the typed decoder instead.
        for text in ["{\"a\":-}", "[1.5.5]", "{\"a\":01}", "-+"] {
            assert!(scan(text).is_ok(), "rejected {text:?}");
        }
    }

    #[test]
    fn deep_documents_are_refused_by_depth_not_by_the_stack() {
        // Nesting exactly at the limit is fine; one more level is refused,
        // and an unclosed runaway document hits the same ceiling long before
        // any stack does.
        let at_limit = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert_eq!(scan(&at_limit), Ok(()));
        let objects_at_limit = format!(
            "{}\"leaf\"{}",
            "{\"a\":".repeat(MAX_DEPTH),
            "}".repeat(MAX_DEPTH)
        );
        assert_eq!(scan(&objects_at_limit), Ok(()));
        let over_limit = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert_eq!(scan(&over_limit), Err(JsonScanError::DepthExceeded));
        assert_eq!(scan(&"[".repeat(500_000)), Err(JsonScanError::DepthExceeded));
        assert_eq!(
            scan(&"{\"a\":".repeat(500_000)),
            Err(JsonScanError::DepthExceeded)
        );
        // Just under the limit, an unclosed document is malformed, not deep.
        assert!(matches!(
            scan(&"[".repeat(MAX_DEPTH)),
            Err(JsonScanError::Malformed { .. })
        ));
    }

    #[test]
    fn rejects_duplicate_keys_however_they_are_spelled() {
        for text in [
            "{\"a\":1,\"a\":2}",
            "{\"a\":{\"b\":1,\"b\":2}}",
            "{\"a\":1,\"\\u0061\":2}",
            "{\"a\":1,\"a\":2,\"a\":3}",
            "{\"x\":1,\"y\":{\"z\":1},\"x\":3}",
            "{\"label\":\"Allow\",\"label\":\"Deny\"}",
            "{\"ré\":1,\"r\\u00e9\":2}",
            "{\"😀\":1,\"\\ud83d\\ude00\":2}",
        ] {
            assert!(scan(text).is_err(), "accepted {text:?}");
        }
        assert_eq!(
            scan("{\"a\":1,\"a\":2}"),
            Err(JsonScanError::DuplicateKey("a".into()))
        );
        assert_eq!(
            scan("{\"a\":1,\"\\u0061\":2}"),
            Err(JsonScanError::DuplicateKey("a".into()))
        );
        // Equal text in sibling objects is not a duplicate, and array
        // positions are not keys.
        assert_eq!(scan("{\"a\":{\"k\":1},\"b\":{\"k\":2}}"), Ok(()));
        assert_eq!(scan("[{\"k\":1},{\"k\":2}]"), Ok(()));
        // The check is on decoded text: different keys that merely share a
        // prefix are both kept.
        assert_eq!(scan("{\"a\":1,\"ab\":2}"), Ok(()));
    }

    #[test]
    fn long_duplicate_keys_are_reported_bounded() {
        let key = "k".repeat(500);
        let text = format!("{{\"{key}\":1,\"{key}\":2}}");
        let error = scan(&text).unwrap_err();
        assert_eq!(error, JsonScanError::DuplicateKey(key));
        let shown = error.to_string();
        assert!(shown.ends_with('…'), "{shown}");
        assert!(shown.len() < 120, "{shown}");
        let short = scan("{\"code\":1,\"code\":2}").unwrap_err().to_string();
        assert_eq!(short, "response repeats the object key \"code\"");
    }

    #[test]
    fn rejects_invalid_utf8() {
        assert_eq!(pre_scan(b"\xff\xfe{}"), Err(JsonScanError::InvalidUtf8));
        assert_eq!(
            pre_scan(b"{\"a\":\"\xe2\x82"),
            Err(JsonScanError::InvalidUtf8)
        );
        // A byte-order mark is valid UTF-8 but not part of a JSON document.
        assert_eq!(
            pre_scan(b"\xef\xbb\xbf{}"),
            Err(JsonScanError::Malformed {
                at: 0,
                reason: "expected a JSON value"
            })
        );
    }

    #[test]
    fn wide_objects_are_scanned_in_linear_time() {
        // A hash set per object, not a linear search: 40 000 keys are fine,
        // and a duplicate at the far end is still found.
        let mut keys = String::from("{");
        for index in 0..40_000 {
            if index > 0 {
                keys.push(',');
            }
            keys.push_str(&format!("\"key{index}\":0"));
        }
        keys.push('}');
        assert_eq!(scan(&keys), Ok(()));
        keys.pop();
        keys.push_str(",\"key39999\":0}");
        assert_eq!(
            scan(&keys),
            Err(JsonScanError::DuplicateKey("key39999".into()))
        );
    }

    #[test]
    fn decoded_keys_match_serde_json_semantics() {
        // What the scanner treats as one key, serde_json must also treat as
        // one key — otherwise the duplicate check would be about a different
        // document than the one that gets decoded.
        let escaped = "{\"\\u0061\\u0062\":1}";
        assert_eq!(scan(escaped), Ok(()));
        let value: serde_json::Value = serde_json::from_str(escaped).unwrap();
        assert_eq!(value["ab"], 1);
        let paired = "{\"\\ud83d\\ude00\":1}";
        let value: serde_json::Value = serde_json::from_str(paired).unwrap();
        assert_eq!(value["😀"], 1);
    }

    #[test]
    fn accepts_rfc8259_whitespace_after_commas_in_objects() {
        // Pretty-printed JSON and Python's default json.dumps() place spaces
        // or newlines after ',' between object members.
        assert_eq!(scan(r#"{"a": 1, "b": 2}"#), Ok(()));
        assert_eq!(scan("{\n  \"a\": 1,\n  \"b\": {\n    \"c\": 2,\r\n\t\"d\": [1, 2]\n  }\n}"), Ok(()));
        assert_eq!(
            scan(r#"{"a": 1, "a": 2}"#),
            Err(JsonScanError::DuplicateKey("a".into()))
        );
    }
}
