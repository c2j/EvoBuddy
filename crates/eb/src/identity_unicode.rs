//! Unicode helpers for identity declarations: canonical NFC normalization and
//! grapheme-cluster segmentation.
//!
//! The workspace forbids adding dependencies to this crate, so the tables in
//! `identity_unicode_tables.rs` are generated offline from Python's
//! `unicodedata` (Unicode 13.0.0). NFC is implemented per UAX #15 (canonical
//! decomposition, canonical ordering, canonical composition, Hangul
//! algorithmic). Grapheme boundaries follow UAX #29's extended cluster rules
//! for the classes that matter to an avatar initial; Extended_Pictographic is
//! approximated by the emoji/symbol blocks, which is enough for GB11 (ZWJ
//! sequences) without a full properties file.

use crate::identity_unicode_tables::{CCC_RANGES, COMPOSE, DECOMP, GCB_RANGES};

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

fn lookup_range(table: &[(u32, u32, u8)], cp: u32) -> u8 {
    let mut lo = 0usize;
    let mut hi = table.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (start, end, value) = table[mid];
        if cp < start {
            hi = mid;
        } else if cp > end {
            lo = mid + 1;
        } else {
            return value;
        }
    }
    0
}

pub(crate) fn ccc(ch: char) -> u8 {
    lookup_range(CCC_RANGES, ch as u32)
}

fn decompose_into(cp: u32, out: &mut Vec<char>) {
    if (S_BASE..S_BASE + S_COUNT).contains(&cp) {
        let s = cp - S_BASE;
        let l = L_BASE + s / N_COUNT;
        let v = V_BASE + (s % N_COUNT) / T_COUNT;
        let t = T_BASE + (s % N_COUNT) % T_COUNT;
        out.push(char::from_u32(l).unwrap_or('\u{FFFD}'));
        out.push(char::from_u32(v).unwrap_or('\u{FFFD}'));
        if t != T_BASE {
            out.push(char::from_u32(t).unwrap_or('\u{FFFD}'));
        }
        return;
    }
    if let Ok(index) = DECOMP.binary_search_by_key(&cp, |(key, _)| *key) {
        for &part in DECOMP[index].1 {
            out.push(char::from_u32(part).unwrap_or('\u{FFFD}'));
        }
        return;
    }
    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
}

fn compose_pair(a: char, b: char) -> Option<char> {
    let ac = a as u32;
    let bc = b as u32;
    // Hangul L + V -> LV.
    if (L_BASE..L_BASE + L_COUNT).contains(&ac) && (V_BASE..V_BASE + V_COUNT).contains(&bc) {
        let s = S_BASE + ((ac - L_BASE) * V_COUNT + (bc - V_BASE)) * T_COUNT;
        return char::from_u32(s);
    }
    // Hangul LV + T -> LVT.
    if (S_BASE..S_BASE + S_COUNT).contains(&ac)
        && (ac - S_BASE) % T_COUNT == 0
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&bc)
    {
        return char::from_u32(ac + (bc - T_BASE));
    }
    COMPOSE
        .binary_search_by_key(&(ac, bc), |&(x, y, _)| (x, y))
        .ok()
        .and_then(|index| char::from_u32(COMPOSE[index].2))
}

fn canonical_order(chars: &mut [char]) {
    let mut index = 0;
    while index < chars.len() {
        if ccc(chars[index]) == 0 {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && ccc(chars[index]) != 0 {
            index += 1;
        }
        // Stable insertion sort by combining class within the non-starter run.
        for i in start + 1..index {
            let current = chars[i];
            let current_cc = ccc(current);
            let mut j = i;
            while j > start && ccc(chars[j - 1]) > current_cc {
                chars[j] = chars[j - 1];
                j -= 1;
            }
            chars[j] = current;
        }
    }
}

/// Normalize a string to Unicode Normalization Form C.
pub(crate) fn nfc(input: &str) -> String {
    let mut decomposed: Vec<char> = Vec::with_capacity(input.len());
    for ch in input.chars() {
        decompose_into(ch as u32, &mut decomposed);
    }
    canonical_order(&mut decomposed);

    let mut composed: Vec<char> = Vec::with_capacity(decomposed.len());
    let mut starter: Option<usize> = None;
    let mut last_cc: u8 = 0;
    for ch in decomposed {
        let cc = ccc(ch);
        if let Some(index) = starter {
            if last_cc == 0 || last_cc < cc {
                if let Some(merged) = compose_pair(composed[index], ch) {
                    composed[index] = merged;
                    continue;
                }
            }
        }
        if cc == 0 {
            starter = Some(composed.len());
            last_cc = 0;
        } else {
            last_cc = cc;
        }
        composed.push(ch);
    }
    composed.into_iter().collect()
}

pub(crate) fn is_nfc(input: &str) -> bool {
    if input.is_ascii() {
        return true;
    }
    nfc(input) == input
}

/// Unicode general category Cf (format controls), Unicode 16.0.0 ranges.
/// Covers bidi overrides/isolates (U+202A–U+202E, U+2066–U+2069), bidi marks
/// (U+200E/U+200F, U+061C), zero-width characters, BOM, and tag characters.
/// ZWNJ (U+200C) and ZWJ (U+200D) are join controls for script shaping and
/// emoji sequences, so they are kept out of render stripping.
fn is_format_control(cp: u32) -> bool {
    if matches!(cp, 0x200C | 0x200D) {
        return false;
    }
    matches!(
        cp,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Remove Unicode Cf format controls. Rendering-layer only: claims and their
/// fingerprints keep the original bytes (see #84).
pub(crate) fn strip_format_controls(input: &str) -> String {
    input
        .chars()
        .filter(|ch| !is_format_control(*ch as u32))
        .collect()
}

// Grapheme cluster break classes, matching the numeric table encoding.
const GCR: u8 = 1;
const GLF: u8 = 2;
const GCONTROL: u8 = 3;
const GEXTEND: u8 = 4;
const GZWJ: u8 = 5;
const GRI: u8 = 6;
const GPREPEND: u8 = 7;
const GSPACINGMARK: u8 = 8;
const GL: u8 = 9;
const GV: u8 = 10;
const GT: u8 = 11;
const GLV: u8 = 12;
const GLVT: u8 = 13;

fn gcb(ch: char) -> u8 {
    let cp = ch as u32;
    if cp == 0x000D {
        return GCR;
    }
    if cp == 0x000A {
        return GLF;
    }
    if (0x1100..=0x115F).contains(&cp) || (0xA960..=0xA97C).contains(&cp) {
        return GL;
    }
    if (0x1160..=0x11A7).contains(&cp) || (0xD7B0..=0xD7C6).contains(&cp) {
        return GV;
    }
    if (0x11A8..=0x11FF).contains(&cp) || (0xD7CB..=0xD7FB).contains(&cp) {
        return GT;
    }
    if (S_BASE..S_BASE + S_COUNT).contains(&cp) {
        return if (cp - S_BASE) % T_COUNT == 0 { GLV } else { GLVT };
    }
    lookup_range(GCB_RANGES, cp)
}

fn is_extended_pictographic(cp: u32) -> bool {
    matches!(cp,
        0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139
        | 0x2194..=0x2199 | 0x21A9..=0x21AA
        | 0x2300..=0x23FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF
        | 0x3030 | 0x303D | 0x3297 | 0x3299
        | 0x1F000..=0x1FAFF
    ) && !(0x1F1E6..=0x1F1FF).contains(&cp)
}

/// Split `input` into extended grapheme clusters (as `&str` slices).
pub(crate) fn graphemes(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    if input.is_empty() {
        return out;
    }
    let mut iter = input.char_indices();
    let mut cluster_start = 0usize;
    let Some((_, first)) = iter.next() else {
        return out;
    };
    let mut prev = gcb(first);
    let mut ri_run: usize = usize::from(prev == GRI);
    let mut ep_state: u8 = if is_extended_pictographic(first as u32) { 1 } else { 0 };
    let mut before_zwj = false;

    while let Some((index, ch)) = iter.next() {
        let cur = gcb(ch);
        let cur_ep = is_extended_pictographic(ch as u32);
        let join = if prev == GCR && cur == GLF {
            true
        } else if prev == GCONTROL || prev == GCR || prev == GLF {
            false
        } else if cur == GCONTROL || cur == GCR || cur == GLF {
            false
        } else if prev == GL && matches!(cur, GL | GV | GLV | GLVT) {
            true
        } else if matches!(prev, GLV | GV) && matches!(cur, GV | GT) {
            true
        } else if matches!(prev, GLVT | GT) && cur == GT {
            true
        } else if cur == GEXTEND || cur == GZWJ {
            true
        } else if cur == GSPACINGMARK {
            true
        } else if prev == GPREPEND {
            true
        } else if cur_ep && prev == GZWJ && before_zwj {
            true
        } else if prev == GRI && cur == GRI && ri_run % 2 == 1 {
            true
        } else {
            false
        };
        if !join {
            out.push(&input[cluster_start..index]);
            cluster_start = index;
        }
        // Advance the small amount of look-back state the rules need.
        if cur == GZWJ {
            before_zwj = ep_state == 1;
            ep_state = 0;
        } else {
            before_zwj = false;
            if cur == GEXTEND {
                // Keep ep_state == 1 across Extend*; any other state resets.
                if ep_state != 1 {
                    ep_state = 0;
                }
            } else if cur_ep {
                ep_state = 1;
            } else {
                ep_state = 0;
            }
        }
        if cur == GRI {
            ri_run = if prev == GRI { ri_run + 1 } else { 1 };
        } else {
            ri_run = 0;
        }
        prev = cur;
    }
    out.push(&input[cluster_start..]);
    out
}

pub(crate) fn grapheme_count(input: &str) -> usize {
    graphemes(input).len()
}

/// The first extended grapheme cluster of `input`.
pub(crate) fn first_grapheme(input: &str) -> Option<&str> {
    graphemes(input).into_iter().next()
}

/// Uppercase `input` using full Unicode mappings, then return the first
/// grapheme cluster of the result.
pub(crate) fn uppercase_first_grapheme(input: &str) -> Option<String> {
    let normalized = nfc(input);
    let upper: String = normalized.chars().flat_map(char::to_uppercase).collect();
    first_grapheme(&upper).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfc_composes_and_reorders() {
        assert_eq!(nfc("e\u{0301}"), "é");
        assert_eq!(nfc("a\u{0323}\u{0302}"), "ậ");
        assert_eq!(nfc("각"), "각");
        assert_eq!(nfc("\u{1100}\u{1161}\u{11A8}"), "각");
        assert!(is_nfc("é"));
        assert!(!is_nfc("e\u{0301}"));
        assert!(!is_nfc("a\u{0323}\u{0302}"));
        assert!(is_nfc("EvoBuddy"));
    }

    #[test]
    fn graphemes_handle_combining_emoji_and_flags() {
        assert_eq!(graphemes("e\u{0301}x").len(), 2);
        assert_eq!(first_grapheme("e\u{0301}x"), Some("e\u{0301}"));
        assert_eq!(graphemes("👨‍👩‍👧‍👦!".trim()).first().copied(), Some("👨‍👩‍👧‍👦"));
        assert_eq!(graphemes("🇺🇸🇨🇳").len(), 2);
        assert_eq!(graphemes("👍🏽!").len(), 2);
        assert_eq!(first_grapheme("中文"), Some("中"));
        assert_eq!(uppercase_first_grapheme("ßeta").as_deref(), Some("S"));
        assert_eq!(uppercase_first_grapheme("élan").as_deref(), Some("É"));
        assert_eq!(first_grapheme(""), None);
    }
}
