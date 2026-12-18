//! A tolerant XML scanner shared by the artifact previews.
//!
//! It walks tags and text and stops at the first malformed point rather than
//! guessing the rest of the document: a preview must never invent content it
//! could not read. Nothing here interprets what an element means — the
//! callers do that, each for its own format.

/// One XML event the body scanner produces.
pub(crate) enum XmlEvent {
    Start { name: String, attrs: Vec<(String, String)> },
    End { name: String },
    Empty { name: String, attrs: Vec<(String, String)> },
    Text(String),
}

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
        let entity = &rest[1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                match u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32) {
                    Some(ch) => out.push(ch),
                    None => out.push('&'),
                }
            }
            _ if entity.starts_with('#') => match entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            {
                Some(ch) => out.push(ch),
                None => out.push('&'),
            },
            _ => out.push('&'),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A tolerant XML scanner: it walks tags and text and stops at the first
/// malformed point rather than guessing the rest of the document.
pub(crate) fn scan(xml: &str) -> Vec<XmlEvent> {
    let bytes = xml.as_bytes();
    let mut events = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'<' => {
                if xml[index..].starts_with("<!--") {
                    match xml[index..].find("-->") {
                        Some(end) => index += end + 3,
                        None => break,
                    }
                    continue;
                }
                if xml[index..].starts_with("<?") || xml[index..].starts_with("<!") {
                    match xml[index..].find('>') {
                        Some(end) => index += end + 1,
                        None => break,
                    }
                    continue;
                }
                let Some(end) = xml[index..].find('>') else {
                    break;
                };
                let raw = &xml[index + 1..index + end];
                index += end + 1;
                if let Some(name) = raw.strip_prefix('/') {
                    events.push(XmlEvent::End {
                        name: name.trim().to_string(),
                    });
                    continue;
                }
                let (body, self_closing) = match raw.strip_suffix('/') {
                    Some(body) => (body, true),
                    None => (raw, false),
                };
                let (name, attrs) = parse_tag(body);
                if self_closing {
                    events.push(XmlEvent::Empty { name, attrs });
                } else {
                    events.push(XmlEvent::Start { name, attrs });
                }
            }
            _ => {
                let end = xml[index..].find('<').map(|at| index + at).unwrap_or(bytes.len());
                let text = &xml[index..end];
                // Whitespace between tags is layout, not content; the body
                // scanner keeps only what sits inside a text run, where
                // `xml:space="preserve"` makes it meaningful.
                events.push(XmlEvent::Text(decode_entities(text)));
                index = end;
            }
        }
    }
    events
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
