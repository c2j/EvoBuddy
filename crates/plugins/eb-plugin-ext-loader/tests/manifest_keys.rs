//! Reconciliation between the eb-api registry's v1 manifest key set and the
//! keys `manifest.rs` actually reads. The EvoPlugin-Spec schema mirror is
//! checked by the Spec#7 conformance wave (see docs/design checklist).

use std::collections::BTreeSet;

use eb_api::registry::{ManifestLayer, MANIFEST_KEYS};

const SOURCE: &str = include_str!("../src/manifest.rs");

fn parse_source() -> &'static str {
    SOURCE
        .split_once("#[cfg(test)]")
        .map(|(head, _)| head)
        .unwrap_or(SOURCE)
}

/// Find `needle` followed by a quoted literal; also return the identifier
/// immediately before `needle` (the receiver of a `.get` call).
fn literal_calls(source: &str, needle: &str) -> Vec<(String, String)> {
    let mut calls = Vec::new();
    let mut search_from = 0;
    while let Some(offset) = source[search_from..].find(needle) {
        let needle_start = search_from + offset;
        let key_start = needle_start + needle.len();
        let Some(end) = source[key_start..].find('"') else {
            break;
        };
        let key = &source[key_start..key_start + end];
        let before = source[..needle_start].trim_end();
        let receiver_start = before
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |i| i + 1);
        calls.push((before[receiver_start..].to_string(), key.to_string()));
        search_from = key_start + end + 1;
    }
    calls
}

fn registry_keys(layer: ManifestLayer) -> BTreeSet<String> {
    MANIFEST_KEYS
        .iter()
        .filter(|entry| entry.layer == layer)
        .map(|entry| entry.name.to_string())
        .collect()
}

#[test]
fn manifest_keys_match_registry() {
    let source = parse_source();
    let mut root = BTreeSet::new();
    let mut nav = BTreeSet::new();
    let mut workbench = BTreeSet::new();
    let mut backend = BTreeSet::new();
    let mut engines = BTreeSet::new();
    let mut unexpected = Vec::new();

    for (receiver, key) in literal_calls(source, ".get(\"") {
        match receiver.as_str() {
            "value" => {
                root.insert(key);
            }
            // `nav.get(key)` is the dynamic accessor, not a literal key.
            "nav" => {}
            "wb" => {
                workbench.insert(key);
            }
            "be" => {
                backend.insert(key);
            }
            // `engines` is a root key whose own object holds the closed subkey set.
            "engines" => {
                engines.insert(key);
            }
            other => unexpected.push(format!("{other}.get(\"{key}\")")),
        }
    }
    for (_, key) in literal_calls(source, "nav_str(\"") {
        nav.insert(key);
    }

    assert!(
        unexpected.is_empty(),
        "manifest.rs reads keys through unclassified receivers: {unexpected:?}"
    );
    assert_eq!(
        root,
        registry_keys(ManifestLayer::Root),
        "root keys drifted"
    );
    assert_eq!(nav, registry_keys(ManifestLayer::Nav), "nav keys drifted");
    assert_eq!(
        workbench,
        registry_keys(ManifestLayer::Workbench),
        "workbench keys drifted"
    );
    assert_eq!(
        backend,
        registry_keys(ManifestLayer::Backend),
        "backend keys drifted"
    );
    assert_eq!(
        engines,
        BTreeSet::from(["evobuddy".to_string()]),
        "engines subkeys drifted"
    );
    assert_eq!(
        MANIFEST_KEYS.len(),
        root.len() + nav.len() + workbench.len() + backend.len(),
        "registry has keys outside the four manifest layers"
    );
}
