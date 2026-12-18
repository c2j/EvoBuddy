//! A tolerant XML scanner shared by the artifact previews.
//!
//! It walks tags and text and stops at the first malformed point rather than
//! guessing the rest of the document: a preview must never invent content it
//! could not read. Nothing here interprets what an element means — the
//! callers do that, each for its own format.
//!
//! [`scan`] hands back an iterator, so a caller that consumes events as it
//! goes holds one event at a time instead of a vector of every event in the
//! document. What a document costs in memory is therefore its largest single
//! event — a tag, or one run of text — and not a multiple of the file's size.
//!
//! An entity this scanner cannot read is copied through exactly as the source
//! wrote it: `&x;` stays `&x;` rather than collapsing to a bare `&`, so the
//! text a preview shows is the text the file holds.

/// One XML event the body scanner produces.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum XmlEvent {
    Start { name: String, attrs: Vec<(String, String)> },
    End { name: String },
    Empty { name: String, attrs: Vec<(String, String)> },
    Text(String),
}

/// Decode the entities in `raw`.
///
/// Entities this scanner cannot read — an unknown name, a malformed or
/// out-of-range numeric reference — are copied through verbatim, because
/// replacing them with a bare `&` would show text the file never held. Every
/// replacement is no longer than what it replaced, so a document full of
/// entities cannot grow here.
pub(crate) fn decode_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        let Some(end) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        match decode_entity(&rest[1..end]) {
            Some(ch) => out.push(ch),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The character an entity body names, if it names one this scanner knows.
fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// The events of one document, produced one at a time.
///
/// A caller that stops early — because a limit was crossed, or because it has
/// seen enough — leaves the rest of the document unread.
pub(crate) struct Scanner<'a> {
    xml: &'a str,
    index: usize,
    finished: bool,
}

/// A tolerant XML scanner: it walks tags and text and stops at the first
/// malformed point rather than guessing the rest of the document.
pub(crate) fn scan(xml: &str) -> Scanner<'_> {
    Scanner {
        xml,
        index: 0,
        finished: false,
    }
}

impl Iterator for Scanner<'_> {
    type Item = XmlEvent;

    fn next(&mut self) -> Option<XmlEvent> {
        let xml = self.xml;
        let bytes = xml.as_bytes();
        while !self.finished && self.index < bytes.len() {
            if bytes[self.index] != b'<' {
                let end = xml[self.index..]
                    .find('<')
                    .map(|at| self.index + at)
                    .unwrap_or(bytes.len());
                let text = &xml[self.index..end];
                self.index = end;
                // Whitespace between tags is layout, not content; the body
                // scanner keeps only what sits inside a text run, where
                // `xml:space="preserve"` makes it meaningful.
                return Some(XmlEvent::Text(decode_entities(text)));
            }
            if xml[self.index..].starts_with("<!--") {
                match xml[self.index..].find("-->") {
                    Some(end) => self.index += end + 3,
                    None => self.finished = true,
                }
                continue;
            }
            if xml[self.index..].starts_with("<?") || xml[self.index..].starts_with("<!") {
                match xml[self.index..].find('>') {
                    Some(end) => self.index += end + 1,
                    None => self.finished = true,
                }
                continue;
            }
            let Some(end) = xml[self.index..].find('>') else {
                self.finished = true;
                continue;
            };
            let raw = &xml[self.index + 1..self.index + end];
            self.index += end + 1;
            if let Some(name) = raw.strip_prefix('/') {
                return Some(XmlEvent::End {
                    name: name.trim().to_string(),
                });
            }
            let (body, self_closing) = match raw.strip_suffix('/') {
                Some(body) => (body, true),
                None => (raw, false),
            };
            let (name, attrs) = parse_tag(body);
            return Some(if self_closing {
                XmlEvent::Empty { name, attrs }
            } else {
                XmlEvent::Start { name, attrs }
            });
        }
        None
    }
}

pub(crate) fn parse_tag(body: &str) -> (String, Vec<(String, String)>) {
    let mut chars = body.char_indices();
    let mut name_end = body.len();
    for (index, ch) in chars.by_ref() {
        if ch.is_whitespace() {
            name_end = index;
            break;
        }
    }
    let name = body[..name_end].to_string();
    let mut attrs = Vec::new();
    let mut rest = body[name_end..].trim();
    while !rest.is_empty() {
        let Some(equals) = rest.find('=') else { break };
        let key = rest[..equals].trim().to_string();
        let after = rest[equals + 1..].trim_start();
        let (value, consumed) = match after.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let inner = &after[1..];
                match inner.find(quote) {
                    Some(end) => (inner[..end].to_string(), 1 + end + 1),
                    None => (inner.to_string(), after.len()),
                }
            }
            _ => match after.find(char::is_whitespace) {
                Some(end) => (after[..end].to_string(), end),
                None => (after.to_string(), after.len()),
            },
        };
        attrs.push((key, decode_entities(&value)));
        rest = after[consumed..].trim_start();
    }
    (name, attrs)
}

pub(crate) fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

pub(crate) fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

pub(crate) fn cut_text(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut cut = text[..end].to_string();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    /// Counts what the running thread holds at once, so a test can state a
    /// memory bound instead of guessing at one.
    struct Counting;

    thread_local! {
        static LIVE: Cell<usize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }

    fn note_allocated(size: usize) {
        let _ = LIVE.try_with(|live| {
            let now = live.get().saturating_add(size);
            live.set(now);
            let _ = PEAK.try_with(|peak| {
                if now > peak.get() {
                    peak.set(now);
                }
            });
        });
    }

    fn note_freed(size: usize) {
        let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(size)));
    }

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc(layout) };
            if !pointer.is_null() {
                note_allocated(layout.size());
            }
            pointer
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            note_freed(layout.size());
            unsafe { System.dealloc(pointer, layout) };
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let moved = unsafe { System.realloc(pointer, layout, new_size) };
            if !moved.is_null() {
                note_freed(layout.size());
                note_allocated(new_size);
            }
            moved
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    fn live() -> usize {
        LIVE.try_with(Cell::get).unwrap_or(0)
    }

    fn peak() -> usize {
        PEAK.try_with(Cell::get).unwrap_or(0)
    }

    fn events(xml: &str) -> Vec<XmlEvent> {
        scan(xml).collect()
    }

    #[test]
    fn tags_and_text_come_out_in_document_order() {
        assert_eq!(
            events("<!-- note --><?xml version=\"1.0\"?><!DOCTYPE a><a k=\"v\">t&amp;x</a><b/>"),
            vec![
                XmlEvent::Start {
                    name: "a".into(),
                    attrs: vec![("k".into(), "v".into())],
                },
                XmlEvent::Text("t&x".into()),
                XmlEvent::End { name: "a".into() },
                XmlEvent::Empty {
                    name: "b".into(),
                    attrs: Vec::new()
                },
            ]
        );
    }

    #[test]
    fn a_tag_that_never_closes_stops_the_scan_instead_of_guessing() {
        assert_eq!(
            events("<a>ok</a><b never closed"),
            vec![
                XmlEvent::Start {
                    name: "a".into(),
                    attrs: Vec::new()
                },
                XmlEvent::Text("ok".into()),
                XmlEvent::End { name: "a".into() },
            ]
        );
        assert_eq!(events("plain"), vec![XmlEvent::Text("plain".into())]);
        assert!(events("").is_empty());
    }

    #[test]
    fn an_unreadable_tail_ends_the_scan_instead_of_looping_or_guessing() {
        for xml in ["<!--", "<?", "<!", "<", "<a", "<a k=\"v", "</"] {
            assert!(events(xml).is_empty(), "{xml}");
        }
        assert_eq!(events("<a>x</a><b").len(), 3);
        assert_eq!(events("<a>x</a><!-- note").len(), 3);
    }

    #[test]
    fn an_unknown_entity_stays_exactly_as_the_source_wrote_it() {
        assert_eq!(decode_entities("&x;"), "&x;");
        assert_eq!(decode_entities("a&b;c"), "a&b;c");
        assert_eq!(decode_entities("&#xZZ;"), "&#xZZ;");
        assert_eq!(decode_entities("&#1114112;"), "&#1114112;");
        assert_eq!(decode_entities("&"), "&");
        assert_eq!(decode_entities("a & b"), "a & b");
    }

    #[test]
    fn an_unknown_entity_in_an_attribute_value_stays_literal_too() {
        let (name, attrs) = parse_tag("a href=\"https://example.com/?x=1&y;\"");
        assert_eq!(name, "a");
        assert_eq!(attr(&attrs, "href"), Some("https://example.com/?x=1&y;"));
    }

    #[test]
    fn known_and_numeric_entities_still_decode() {
        assert_eq!(decode_entities("&amp;&lt;&gt;&quot;&apos;"), "&<>\"'");
        assert_eq!(decode_entities("&#65;&#x41;&#X41;"), "AAA");
        assert_eq!(decode_entities("&#x4e2d;"), "中");
    }

    #[test]
    fn decoding_never_makes_text_longer() {
        for raw in [
            "&x;",
            "&amp;",
            "&#x10FFFF;",
            "&#1114111;",
            "&;",
            "&#xZZ;",
            "plain text",
            "&amp;&x;&#65;",
        ] {
            assert!(decode_entities(raw).len() <= raw.len(), "{raw}");
        }
    }

    /// 16 MB of the smallest tag there is: the shape that made a materialized
    /// event vector cost twenty times the input it came from.
    #[test]
    fn scanning_a_large_document_holds_one_event_rather_than_all_of_them() {
        const UNIT: &str = "<a/>";
        const BYTES: usize = 16 * 1024 * 1024;

        let mut document = String::with_capacity(BYTES + UNIT.len());
        while document.len() < BYTES {
            document.push_str(UNIT);
        }
        let tags = document.len() / UNIT.len();

        let before = live();
        let _ = PEAK.try_with(|peak| peak.set(before));

        let mut seen = 0usize;
        for event in scan(&document) {
            seen += 1;
            drop(event);
        }

        let held = peak().saturating_sub(before);
        assert_eq!(seen, tags, "every tag should still be scanned");
        assert!(
            held <= 64 * 1024,
            "scanning {} bytes held {held} extra bytes at once",
            document.len()
        );
    }
}
