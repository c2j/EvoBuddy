//! Local agent discovery for the settings list.
//!
//! Pure `stat`: nothing is spawned, downloaded or written. [`crate::agents`]
//! resolves bare command names on `PATH` only, and an app started from a
//! launcher inherits a short `PATH` — so an agent installed through nvm or
//! Homebrew can be on disk and still read as "not found". A hit here only tells
//! the settings page what exists; it never changes what gets spawned.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Hit {
    pub id: &'static str,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub dirs: Vec<PathBuf>,
    pub hits: Vec<Hit>,
}

impl Report {
    pub fn hit(&self, id: &str) -> Option<&Hit> {
        self.hits.iter().find(|hit| hit.id == id)
    }

    /// Locate a bare command name in the scanned directories. The working
    /// directory is never searched — it is the task workspace.
    pub fn locate(&self, name: &str) -> Option<PathBuf> {
        locate_in(&self.dirs, name)
    }

    /// A candidate is reported when its own ACP entry point is on disk, or when
    /// the CLI it adapts is — the settings page then says which one is missing.
    pub fn candidate_present(&self, entry: &crate::agents::AgentEntry) -> bool {
        if !entry.self_present() {
            return false;
        }
        self.hit(entry.id()).is_some()
            || entry
                .requires()
                .iter()
                .any(|name| self.locate(name).is_some())
    }

    pub fn summary(&self) -> String {
        let agents_present = crate::agents::all()
            .iter()
            .filter(|entry| self.candidate_present(entry))
            .count();
        let candidates_present = crate::agents::candidates()
            .iter()
            .filter(|entry| self.candidate_present(entry))
            .count();
        let total = crate::agents::all().len() + crate::agents::candidates().len();
        format!(
            "Scanned {} directories: {} of {} installed ({} agents, {} other CLIs).",
            self.dirs.len(),
            agents_present + candidates_present,
            total,
            agents_present,
            candidates_present
        )
    }
}

/// Walk both tiers of the manifest and report which entries exist on disk.
pub fn scan() -> Report {
    let dirs = dirs();
    let mut hits = Vec::new();
    for entries in [crate::agents::all(), crate::agents::candidates()] {
        for entry in entries {
            let Some(path) = entry_hit(&dirs, entry) else {
                continue;
            };
            hits.push(Hit {
                id: entry.id(),
                path,
            });
        }
    }
    Report { dirs, hits }
}

fn entry_hit(dirs: &[PathBuf], entry: &crate::agents::AgentEntry) -> Option<PathBuf> {
    if !entry.self_present() {
        return None;
    }
    entry
        .commands()
        .iter()
        .find_map(|command| locate_in(dirs, command))
}

/// An absolute or separator-bearing command is taken as written; a bare name is
/// looked up in `dirs` only.
fn locate_in(dirs: &[PathBuf], command: &str) -> Option<PathBuf> {
    if command.is_empty() {
        return None;
    }
    if command == "{self}" {
        return crate::agents::resolve_self();
    }
    let path = crate::agents::expand_tilde(command);
    if path.is_absolute() || path.components().count() > 1 {
        return usable(&path).then_some(path);
    }
    let name = path.file_name()?;
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|candidate| usable(candidate))
}

fn usable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `PATH` plus the directories an installer drops agents into. Only absolute
/// directories are kept, so a relative `PATH` entry can never point the scan at
/// the working directory.
fn dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            push(&mut dirs, dir);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for tail in [
            ".local/bin",
            ".opencode/bin",
            ".grok/bin",
            ".minimax-code/bin",
            ".bun/bin",
            ".cargo/bin",
            ".deno/bin",
            ".volta/bin",
            ".npm-global/bin",
            ".local/share/pnpm",
            "Library/pnpm",
        ] {
            push(&mut dirs, home.join(tail));
        }
        push_children(&mut dirs, &home.join(".nvm/versions/node"), "bin");
        push_children(
            &mut dirs,
            &home.join(".local/share/fnm/node-versions"),
            "installation/bin",
        );
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
        push(&mut dirs, PathBuf::from(dir));
    }
    for (name, tail) in [
        ("NVM_BIN", ""),
        ("FNM_MULTISHELL_PATH", ""),
        ("PNPM_HOME", ""),
        ("BUN_INSTALL", "bin"),
        ("CARGO_HOME", "bin"),
        ("NPM_CONFIG_PREFIX", "bin"),
        ("VOLTA_HOME", "bin"),
        ("APPDATA", "npm"),
        ("LOCALAPPDATA", "pnpm"),
    ] {
        if let Some(value) = std::env::var_os(name) {
            let base = PathBuf::from(value);
            push(&mut dirs, if tail.is_empty() { base } else { base.join(tail) });
        }
    }
    dirs
}

fn push(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if dir.is_absolute() && !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

fn push_children(dirs: &mut Vec<PathBuf>, root: &Path, tail: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path().join(tail))
        .collect();
    found.sort();
    for dir in found {
        push(dirs, dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("eb-agent-scan-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[cfg(unix)]
    fn executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_bare_name_is_looked_up_in_the_given_directories_only() {
        let with = scratch("with");
        let without = scratch("without");
        #[cfg(unix)]
        executable(&with.join("fake-agent"));

        let dirs = vec![without.clone()];
        assert_eq!(locate_in(&dirs, "fake-agent"), None);
        assert_eq!(locate_in(&dirs, ""), None);

        let dirs = vec![without, with.clone()];
        assert_eq!(locate_in(&dirs, "fake-agent"), Some(with.join("fake-agent")));
    }

    #[test]
    fn an_absolute_command_is_taken_as_written() {
        let root = scratch("absolute");
        let program = root.join("fake-agent");
        #[cfg(unix)]
        executable(&program);
        #[cfg(not(unix))]
        std::fs::write(&program, "x").unwrap();

        assert_eq!(locate_in(&[], program.to_str().unwrap()), Some(program.clone()));
        assert_eq!(locate_in(&[], "/definitely/not/here"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_the_executable_bit_is_not_a_hit() {
        let root = scratch("mode");
        let plain = root.join("plain");
        std::fs::write(&plain, "#!/bin/sh\n").unwrap();
        assert!(!usable(&plain));

        executable(&plain);
        assert!(usable(&plain));
        assert!(!usable(&root));
    }

    #[test]
    fn the_scanned_directories_are_absolute_and_unique() {
        let dirs = dirs();
        assert!(dirs.iter().all(|dir| dir.is_absolute()));
        let mut unique = dirs.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(dirs.len(), unique.len());
    }

    #[test]
    fn self_command_resolves_to_the_running_binary() {
        assert_eq!(locate_in(&[], "{self}"), crate::agents::resolve_self());
        assert!(locate_in(&[], "{self}").is_some());
    }

    #[test]
    fn a_self_backed_entry_without_its_home_is_not_a_hit() {
        let missing = std::env::temp_dir().join(format!(
            "eb-agent-scan-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let missing_entry: crate::agents::AgentEntry = serde_json::from_value(serde_json::json!({
            "id": "self-test",
            "label": "self",
            "description": "d",
            "commands": ["{self}"],
            "args": [],
            "home": [missing.display().to_string()],
            "source": {"kind": "user"}
        }))
        .unwrap();
        assert!(!missing_entry.self_present());
        assert!(!missing_entry.installed());
        assert_eq!(entry_hit(&[], &missing_entry), None);
        assert!(!Report::default().candidate_present(&missing_entry));

        let present = scratch("self-present");
        let present_entry: crate::agents::AgentEntry = serde_json::from_value(serde_json::json!({
            "id": "self-test",
            "label": "self",
            "description": "d",
            "commands": ["{self}"],
            "args": [],
            "home": [present.display().to_string()],
            "source": {"kind": "user"}
        }))
        .unwrap();
        assert!(present_entry.self_present());
        assert_eq!(entry_hit(&[], &present_entry), crate::agents::resolve_self());
    }

    #[test]
    fn summary_counts_the_same_rows_as_the_table() {
        let _guard = crate::agents::home_test_lock();
        let report = scan();
        let agents_present = crate::agents::all()
            .iter()
            .filter(|entry| report.candidate_present(entry))
            .count();
        let candidates_present = crate::agents::candidates()
            .iter()
            .filter(|entry| report.candidate_present(entry))
            .count();
        let total = crate::agents::all().len() + crate::agents::candidates().len();
        let count = format!(
            "{} of {} installed ({} agents, {} other CLIs)",
            agents_present + candidates_present,
            total,
            agents_present,
            candidates_present
        );
        assert!(report.summary().contains(&count), "{}", report.summary());
    }

    #[test]
    fn every_hit_names_a_manifest_entry() {
        let _guard = crate::agents::home_test_lock();
        for hit in scan().hits {
            let known = crate::agents::find(hit.id).is_some()
                || crate::agents::candidates()
                    .iter()
                    .any(|entry| entry.id() == hit.id);
            assert!(known, "scan reported unknown id {}", hit.id);
        }
    }
}
