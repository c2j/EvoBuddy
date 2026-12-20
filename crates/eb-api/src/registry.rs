//! Central policy registry for contribution points and the v1 manifest key set.
//!
//! This module is the single source of truth for policy metadata: which plugin
//! mechanisms may contribute to a point, the payload type, the approval surface
//! and the host-version lower bound (`Since`). Rendering stays explicit — the
//! host does not drive widgets from this table, and the table carries no
//! rejection logic.
//!
//! `Since` is a workspace host version lower bound derived from release tags
//! (see `docs/design/contribution-registry-checklist.md`): `0.4.0` for the M1
//! contribution points, `0.7.40` for workbenches and the baseline external
//! manifest keys, and `0.7.42` (the unreleased tree version when D0 landed;
//! the first release tag containing it is the real lower bound) for `engines`.

/// How a plugin may deliver a contribution to a point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// An in-process built-in plugin compiled into the host binary.
    Builtin,
    /// An out-of-process plugin discovered from `plugin.json` manifests.
    External,
}

impl Mechanism {
    pub fn as_str(self) -> &'static str {
        match self {
            Mechanism::Builtin => "builtin",
            Mechanism::External => "external",
        }
    }
}

/// The approval gate covering a contribution point.
///
/// For a point that allows both built-in and external mechanisms, this records
/// the extra gate on the external channel; built-in contributions are covered
/// by the host binary's own review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalSurface {
    /// Built-in only: covered by the host binary's own review and release.
    HostBinaryReview,
    /// External plugins pass manifest validation at discovery plus the
    /// per-plugin enable/disable switch in Settings → Plugins. No
    /// per-contribution user approval gate exists yet (Issue C phase 2).
    ManifestAndPluginToggle,
}

impl ApprovalSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalSurface::HostBinaryReview => "host-binary-review",
            ApprovalSurface::ManifestAndPluginToggle => "external-manifest-and-plugin-toggle",
        }
    }
}

/// One contribution point policy entry: the closed `Contribs` field set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContributionPoint {
    pub name: &'static str,
    pub mechanisms: &'static [Mechanism],
    pub data_type: &'static str,
    pub approval_surface: ApprovalSurface,
    /// Host version lower bound (`MAJOR.MINOR.PATCH`, no `v` prefix).
    pub since: &'static str,
}

/// The six contribution points of `crate::contrib::Contribs`.
pub const CONTRIBUTION_POINTS: &[ContributionPoint] = &[
    ContributionPoint {
        name: "nav",
        mechanisms: &[Mechanism::Builtin, Mechanism::External],
        data_type: "Vec<NavRow>",
        approval_surface: ApprovalSurface::ManifestAndPluginToggle,
        since: "0.4.0",
    },
    ContributionPoint {
        name: "workbenches",
        mechanisms: &[Mechanism::Builtin, Mechanism::External],
        data_type: "Vec<WorkbenchSpec>",
        approval_surface: ApprovalSurface::ManifestAndPluginToggle,
        since: "0.7.40",
    },
    ContributionPoint {
        name: "notices",
        mechanisms: &[Mechanism::Builtin],
        data_type: "Vec<(&'static str, &'static str)>",
        approval_surface: ApprovalSurface::HostBinaryReview,
        since: "0.4.0",
    },
    ContributionPoint {
        name: "menus",
        mechanisms: &[Mechanism::Builtin],
        data_type: "Vec<(&'static str, Vec<&'static str>)>",
        approval_surface: ApprovalSurface::HostBinaryReview,
        since: "0.4.0",
    },
    ContributionPoint {
        name: "composer_copy",
        mechanisms: &[Mechanism::Builtin],
        data_type: "Option<ComposerCopy>",
        approval_surface: ApprovalSurface::HostBinaryReview,
        since: "0.4.0",
    },
    ContributionPoint {
        name: "chips",
        mechanisms: &[Mechanism::Builtin],
        data_type: "Vec<ChipSpec>",
        approval_surface: ApprovalSurface::HostBinaryReview,
        since: "0.4.0",
    },
];

/// One of the four layers of the v1 `plugin.json` manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestLayer {
    Root,
    Nav,
    Workbench,
    Backend,
}

impl ManifestLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            ManifestLayer::Root => "root",
            ManifestLayer::Nav => "nav",
            ManifestLayer::Workbench => "workbench",
            ManifestLayer::Backend => "backend",
        }
    }
}

/// One known key of the v1 manifest. Pure data: rejection logic lands separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManifestKey {
    pub layer: ManifestLayer,
    pub name: &'static str,
    /// Host version lower bound (`MAJOR.MINOR.PATCH`, no `v` prefix).
    pub since: &'static str,
}

/// Every key the v1 manifest parser knows today, across all four layers.
pub const MANIFEST_KEYS: &[ManifestKey] = &[
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "schema_version",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "id",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "version",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "nav",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "workbench",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "backend",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Nav,
        name: "glyph",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Nav,
        name: "label",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Nav,
        name: "badge",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Workbench,
        name: "web_dir",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Workbench,
        name: "entry_html",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Workbench,
        name: "layout_mode",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Workbench,
        name: "allow_chat_drawer",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Backend,
        name: "command",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Backend,
        name: "args",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Backend,
        name: "activation",
        since: "0.7.40",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "engines",
        since: "0.7.42",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "capabilities",
        since: "0.7.42",
    },
    ManifestKey {
        layer: ManifestLayer::Root,
        name: "execution",
        since: "0.7.42",
    },
];

pub fn manifest_keys_in(layer: ManifestLayer) -> impl Iterator<Item = &'static ManifestKey> {
    MANIFEST_KEYS.iter().filter(move |key| key.layer == layer)
}

/// One host-controlled method callable by plugins through `host.invoke`.
///
/// The six-tuple is normative protocol data (EvoPlugin-Spec §6.7.2):
/// `(service, method)` is the unique call key, `capability` is both the
/// required manifest declaration and the host catalog entry, `mutation`
/// separates read paths from write paths, `idempotent` has no default, and
/// `since` is the host-version lower bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostInvokeEntry {
    pub service: &'static str,
    pub method: &'static str,
    pub capability: &'static str,
    pub mutation: bool,
    pub idempotent: bool,
    pub since: &'static str,
}

impl HostInvokeEntry {
    pub fn key(&self) -> (&'static str, &'static str) {
        (self.service, self.method)
    }
}

/// Capabilities the host is able to enforce for `host.invoke`. A method whose
/// capability is absent here is refused as `undeclared` even if a plugin
/// declares it (EvoPlugin-Spec §6.5, §6.7.3 step 4).
pub const HOST_CAPABILITY_CATALOG: &[&str] = &["schedule.read", "secrets.own"];

/// Registered `host.invoke` methods. The first batch opens only read paths
/// (`mutation = false`); mutation methods stay out of this open table until
/// the mutation authorization surface lands.
pub const HOST_INVOKE_METHODS: &[HostInvokeEntry] = &[
    HostInvokeEntry {
        service: "schedule",
        method: "list",
        capability: "schedule.read",
        mutation: false,
        idempotent: true,
        since: "0.7.42",
    },
    HostInvokeEntry {
        service: "schedule",
        method: "get",
        capability: "schedule.read",
        mutation: false,
        idempotent: true,
        since: "0.7.42",
    },
    HostInvokeEntry {
        service: "secrets",
        method: "list",
        capability: "secrets.own",
        mutation: false,
        idempotent: true,
        since: "0.7.42",
    },
    HostInvokeEntry {
        service: "secrets",
        method: "get",
        capability: "secrets.own",
        mutation: false,
        idempotent: true,
        since: "0.7.42",
    },
];

/// Reserved `mutation = true` methods in the six-tuple registry format.
///
/// These entries are shown by Settings → Plugins (side-effect marker, required
/// capability, approval state) and matched by the `host.invoke` gate's
/// unopened-method branch, but they are deliberately absent from
/// [`HOST_INVOKE_METHODS`]: no mutation method is open for execution in this
/// phase. Callers must treat them as `not_registered` (protocol §6.7.1
/// Bootstrap window / §6.7.3 step 3); once a method opens, `mutation` never
/// exempts it from the approval gate (§6.7.2).
pub const HOST_INVOKE_MUTATION_METHODS: &[HostInvokeEntry] = &[
    HostInvokeEntry {
        service: "schedule",
        method: "schedule",
        capability: "schedule.write",
        mutation: true,
        idempotent: false,
        since: "0.7.42",
    },
    HostInvokeEntry {
        service: "secrets",
        method: "put",
        capability: "secrets.own",
        mutation: true,
        idempotent: true,
        since: "0.7.42",
    },
    HostInvokeEntry {
        service: "secrets",
        method: "delete",
        capability: "secrets.own",
        mutation: true,
        idempotent: true,
        since: "0.7.42",
    },
    HostInvokeEntry {
        service: "secrets",
        method: "clear",
        capability: "secrets.own",
        mutation: true,
        idempotent: true,
        since: "0.7.42",
    },
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::contrib::{ChipSpec, ComposerCopy, Contribs, NavRow, WorkbenchSpec};

    #[test]
    fn contribution_points_match_contribs_closed_set() {
        // Exhaustive destructure: adding a field to `Contribs` breaks this
        // test's compilation until the closed set below and the registry agree.
        let Contribs {
            nav,
            workbenches,
            notices,
            menus,
            composer_copy,
            chips,
        } = Contribs::default();
        let _: (
            Vec<NavRow>,
            Vec<WorkbenchSpec>,
            Vec<(&'static str, &'static str)>,
            Vec<(&'static str, Vec<&'static str>)>,
            Option<ComposerCopy>,
            Vec<ChipSpec>,
        ) = (nav, workbenches, notices, menus, composer_copy, chips);

        let mut fields = [
            "nav",
            "workbenches",
            "notices",
            "menus",
            "composer_copy",
            "chips",
        ];
        fields.sort_unstable();
        let mut registered: Vec<&str> = CONTRIBUTION_POINTS.iter().map(|p| p.name).collect();
        registered.sort_unstable();
        assert_eq!(registered, fields);
    }

    #[test]
    fn contribution_points_are_complete_and_unique() {
        let mut names = BTreeSet::new();
        for point in CONTRIBUTION_POINTS {
            assert!(!point.name.is_empty(), "contribution point name is empty");
            assert!(
                names.insert(point.name),
                "duplicate contribution point '{}'",
                point.name
            );
            assert!(
                !point.mechanisms.is_empty(),
                "'{}' allows no mechanism",
                point.name
            );
            let mut mechanisms = BTreeSet::new();
            for mechanism in point.mechanisms {
                assert!(
                    mechanisms.insert(mechanism.as_str()),
                    "'{}' lists a duplicate mechanism",
                    point.name
                );
            }
            assert!(
                !point.data_type.is_empty(),
                "'{}' has an empty data type",
                point.name
            );
            assert!(
                !point.approval_surface.as_str().is_empty(),
                "'{}' has an empty approval surface",
                point.name
            );
            assert!(
                valid_since(point.since),
                "'{}' has an invalid Since '{}'",
                point.name,
                point.since
            );
        }
    }

    #[test]
    fn manifest_keys_cover_all_four_layers_and_are_complete() {
        for layer in [
            ManifestLayer::Root,
            ManifestLayer::Nav,
            ManifestLayer::Workbench,
            ManifestLayer::Backend,
        ] {
            assert!(
                manifest_keys_in(layer).next().is_some(),
                "layer '{}' has no keys",
                layer.as_str()
            );
        }
        let mut seen = BTreeSet::new();
        for key in MANIFEST_KEYS {
            assert!(!key.name.is_empty(), "manifest key name is empty");
            assert!(
                seen.insert((key.layer.as_str(), key.name)),
                "duplicate manifest key '{}' in '{}'",
                key.name,
                key.layer.as_str()
            );
            assert!(
                valid_since(key.since),
                "manifest key '{}.{}' has invalid Since '{}'",
                key.layer.as_str(),
                key.name,
                key.since
            );
        }
    }

    #[test]
    fn host_invoke_registry_is_unique_lexical_and_read_only() {
        let mut keys = BTreeSet::new();
        for entry in HOST_INVOKE_METHODS {
            assert!(
                valid_identifier(entry.service),
                "invalid host.invoke service '{}'",
                entry.service
            );
            assert!(
                valid_identifier(entry.method),
                "invalid host.invoke method '{}'",
                entry.method
            );
            assert!(
                keys.insert((entry.service, entry.method)),
                "duplicate host.invoke method '{}.{}'",
                entry.service, entry.method
            );
            assert!(
                valid_capability(entry.capability),
                "invalid host.invoke capability '{}'",
                entry.capability
            );
            assert!(
                HOST_CAPABILITY_CATALOG.contains(&entry.capability),
                "host.invoke capability '{}' is not in the host catalog",
                entry.capability
            );
            assert!(
                !entry.mutation,
                "first-batch host.invoke method '{}.{}' must remain a read path",
                entry.service,
                entry.method
            );
            assert!(
                valid_since(entry.since),
                "host.invoke method '{}.{}' has invalid Since '{}'",
                entry.service,
                entry.method,
                entry.since
            );
        }
    }

    #[test]
    fn host_invoke_entries_declare_the_current_tree_since() {
        for entry in HOST_INVOKE_METHODS.iter().chain(HOST_INVOKE_MUTATION_METHODS) {
            assert_eq!(entry.since, "0.7.42");
        }
    }

    #[test]
    fn mutation_entries_are_well_formed_and_not_open_for_execution() {
        const SPEC_PR10_CANDIDATES: &[HostInvokeEntry] = &[
            HostInvokeEntry {
                service: "schedule",
                method: "schedule",
                capability: "schedule.write",
                mutation: true,
                idempotent: false,
                since: "0.7.42",
            },
            HostInvokeEntry {
                service: "secrets",
                method: "put",
                capability: "secrets.own",
                mutation: true,
                idempotent: true,
                since: "0.7.42",
            },
            HostInvokeEntry {
                service: "secrets",
                method: "delete",
                capability: "secrets.own",
                mutation: true,
                idempotent: true,
                since: "0.7.42",
            },
            HostInvokeEntry {
                service: "secrets",
                method: "clear",
                capability: "secrets.own",
                mutation: true,
                idempotent: true,
                since: "0.7.42",
            },
        ];
        assert_eq!(
            HOST_INVOKE_MUTATION_METHODS, SPEC_PR10_CANDIDATES,
            "reserved mutation=true entries must match EvoPlugin-Spec PR#10 exactly"
        );
        let open_keys: BTreeSet<(&str, &str)> =
            HOST_INVOKE_METHODS.iter().map(HostInvokeEntry::key).collect();
        let mut keys = BTreeSet::new();
        for entry in HOST_INVOKE_MUTATION_METHODS {
            assert!(
                valid_identifier(entry.service),
                "invalid host.invoke service '{}'",
                entry.service
            );
            assert!(
                valid_identifier(entry.method),
                "invalid host.invoke method '{}'",
                entry.method
            );
            assert!(
                keys.insert(entry.key()),
                "duplicate mutation method '{}.{}'",
                entry.service,
                entry.method
            );
            assert!(
                !open_keys.contains(&entry.key()),
                "mutation method '{}.{}' must not be in the open execution table",
                entry.service,
                entry.method
            );
            assert!(
                valid_capability(entry.capability),
                "invalid host.invoke capability '{}'",
                entry.capability
            );
            assert!(
                entry.mutation,
                "reserved method '{}.{}' must declare mutation = true",
                entry.service,
                entry.method
            );
            assert!(
                valid_since(entry.since),
                "host.invoke method '{}.{}' has invalid Since '{}'",
                entry.service,
                entry.method,
                entry.since
            );
        }
    }

    #[test]
    fn host_capability_catalog_is_unique_and_lexical() {
        let mut seen = BTreeSet::new();
        for capability in HOST_CAPABILITY_CATALOG {
            assert!(
                valid_capability(capability),
                "invalid host capability '{capability}'"
            );
            assert!(
                seen.insert(*capability),
                "duplicate host capability '{capability}'"
            );
        }
    }

    fn valid_identifier(value: &str) -> bool {
        let bytes = value.as_bytes();
        (1..=64).contains(&bytes.len())
            && bytes[0].is_ascii_lowercase()
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    }

    fn valid_capability(value: &str) -> bool {
        value.len() <= 64 && value.split('.').count() >= 2 && value.split('.').all(valid_identifier)
    }

    fn valid_since(since: &str) -> bool {
        let mut parts = since.split('.');
        let numeric = (0..3).all(|_| {
            parts
                .next()
                .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        });
        numeric && parts.next().is_none()
    }
}
