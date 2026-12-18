//! Mutating file tools: write, precise edit, delete. Each goes through the
//! permission gate declared by its class.

use super::*;

/// `write_file(path, content)` — create or overwrite a UTF-8 file.
pub struct WriteFile;

impl BuiltinTool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Create or overwrite a UTF-8 text file (parents are created). Requires \
permission. For small edits inside an existing file prefer replace_in_file."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "path": { "type": "string", "description": "File path" },
            "content": { "type": "string", "description": "Full file content" }
        })
    }

    fn class(&self) -> PermClass {
        PermClass::Write
    }

    fn run(&self, args: &serde_json::Value, ctx: &mut ToolContext, _ask: AskFn) -> String {
        let raw = args["path"].as_str().unwrap_or_default().to_string();
        let content = args["content"].as_str().unwrap_or_default();
        let path = match resolve_in(ctx.root, &raw) {
            Ok(path) => path,
            Err(error) => {
                return report(ctx, "Failed", format!("Write {raw}"), error);
            }
        };
        let write = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
            .and_then(|_| std::fs::write(&path, content));
        match write {
            Ok(()) => {
                let _ = ctx.sink.send(eb_api::AgentEvent::FileReport {
                    touches: vec![eb_api::files::FileTouch {
                        path: raw.clone(),
                        action: eb_api::files::FileAction::Write,
                    }],
                });
                report(
                    ctx,
                    "Ran",
                    format!("Write {raw}"),
                    format!("wrote {} bytes to {raw}", content.len()),
                )
            }
            Err(error) => report(
                ctx,
                "Failed",
                format!("Write {raw}"),
                format!("write failed: {error}"),
            ),
        }
    }
}

/// `replace_in_file(path, old_string, new_string)` — one precise, literal
/// replacement. Deliberately no regex: the model writes the pattern, and a
/// regex would turn a stray `(` into a confusing failure. Zero or multiple
/// matches are errors on purpose, so the model widens its context instead of
/// editing the wrong place.
pub struct ReplaceInFile;

impl BuiltinTool for ReplaceInFile {
    fn name(&self) -> &'static str {
        "replace_in_file"
    }

    fn description(&self) -> &'static str {
        "Replace one exact occurrence of old_string with new_string in a \
UTF-8 text file. The match must be unique: 0 matches or several matches are \
errors, so include enough surrounding lines to disambiguate. Requires \
permission."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "path": { "type": "string", "description": "File path" },
            "old_string": { "type": "string", "description": "Exact text to replace (must occur exactly once)" },
            "new_string": { "type": "string", "description": "Replacement text" }
        })
    }

    fn class(&self) -> PermClass {
        PermClass::Write
    }

    fn run(&self, args: &serde_json::Value, ctx: &mut ToolContext, _ask: AskFn) -> String {
        let raw = args["path"].as_str().unwrap_or_default().to_string();
        let old = args["old_string"].as_str().unwrap_or_default();
        let new = args["new_string"].as_str().unwrap_or_default();
        let path = match resolve_in(ctx.root, &raw) {
            Ok(path) => path,
            Err(error) => {
                return report(ctx, "Failed", format!("Edit {raw}"), error);
            }
        };
        if old.is_empty() {
            return report(
                ctx,
                "Failed",
                format!("Edit {raw}"),
                "error: old_string is empty".to_string(),
            );
        }
        let edit = std::fs::read_to_string(&path).and_then(|content| {
            let hits = content.matches(old).count();
            match hits {
                0 => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "old_string not found in file; re-read the file and include \
more surrounding context to make the match unique",
                )),
                1 => {
                    // Where the replacement landed, 1-based, in the file the
                    // edit started from — the line that begins the block.
                    let start_line = content
                        .find(old)
                        .map(|offset| content[..offset].matches('\n').count() + 1)
                        .unwrap_or(1);
                    std::fs::write(&path, content.replacen(old, new, 1))?;
                    Ok(start_line)
                }
                n => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "old_string matches {n} places; include more surrounding \
context to make it unique"
                    ),
                )),
            }
        });
        match edit {
            Ok(start_line) => {
                let _ = ctx.sink.send(eb_api::AgentEvent::FileReport {
                    touches: vec![eb_api::files::FileTouch {
                        path: raw.clone(),
                        action: eb_api::files::FileAction::Write,
                    }],
                });
                let added = new.lines().count();
                let removed = old.lines().count();
                // The change block carries exactly what this call replaced —
                // the tool's own report, never a diff the host reconstructed.
                // V2 review keeps it as reported text and decides on its own
                // whether a baseline and a target version back it.
                //
                // The hunk header is part of that report: it says where the
                // edit landed, which is the only thing that can locate a
                // pure deletion and the tie-breaker when the new text occurs
                // more than once in the file.
                let mut lines: Vec<eb_api::model::DiffLine> = Vec::with_capacity(added + removed + 1);
                lines.push(eb_api::model::DiffLine::Context(format!(
                    "@@ -{start_line},{removed} +{start_line},{added} @@"
                )));
                lines.extend(
                    old.lines()
                        .map(|line| eb_api::model::DiffLine::Remove(line.to_string())),
                );
                lines.extend(
                    new.lines()
                        .map(|line| eb_api::model::DiffLine::Add(line.to_string())),
                );
                let _ = ctx.sink.send(eb_api::AgentEvent::Block {
                    block: eb_api::model::Block::Diff {
                        path: raw.clone(),
                        added: added as u32,
                        removed: removed as u32,
                        lines,
                    },
                });
                report(
                    ctx,
                    "Ran",
                    format!("Edit {raw}"),
                    format!("replaced {removed} line(s) with {added} line(s) in {raw}"),
                )
            }
            Err(error) => report(
                ctx,
                "Failed",
                format!("Edit {raw}"),
                format!("replace failed: {error}"),
            ),
        }
    }
}

/// `delete_files(paths[])` — delete files or directories inside the
/// workspace. Its own permission class: deleting is a step beyond writing.
pub struct DeleteFiles;

impl BuiltinTool for DeleteFiles {
    fn name(&self) -> &'static str {
        "delete_files"
    }

    fn description(&self) -> &'static str {
        "Delete files or directories (recursively) inside the task workspace. \
Requires permission; deleting is gated separately from writing."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Paths to delete, relative to the workspace"
            }
        })
    }

    fn class(&self) -> PermClass {
        PermClass::Delete
    }

    fn run(&self, args: &serde_json::Value, ctx: &mut ToolContext, _ask: AskFn) -> String {
        let Some(paths) = args["paths"].as_array() else {
            return report(
                ctx,
                "Failed",
                "Delete".to_string(),
                "error: paths must be an array of strings".to_string(),
            );
        };
        let mut results: Vec<String> = Vec::new();
        let mut any_failed = false;
        // File paths deleted by this call, reported to the artifact
        // registry as one batch once the loop finishes.
        let mut deleted: Vec<eb_api::files::FileTouch> = Vec::new();
        for value in paths {
            let Some(raw) = value.as_str() else {
                continue;
            };
            let outcome = resolve_in(ctx.root, raw)
                .map_err(|error| error)
                .and_then(|path| {
                    // Compare canonicalized: on macOS /var is a symlink to
                    // /private/var, so a textual equality check can miss.
                    let canonical = std::fs::canonicalize(&path).unwrap_or(path.clone());
                    let root_canonical =
                        std::fs::canonicalize(ctx.root).unwrap_or_else(|_| ctx.root.to_path_buf());
                    if canonical == root_canonical {
                        Err("refusing to delete the workspace root".to_string())
                    } else if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                            .map(|_| (format!("deleted directory {raw}"), false))
                            .map_err(|error| format!("delete failed: {error}"))
                    } else {
                        std::fs::remove_file(&path)
                            .map(|_| (format!("deleted {raw}"), true))
                            .map_err(|error| format!("delete failed: {error}"))
                    }
                });
            match outcome {
                Ok((message, is_file)) => {
                    if is_file {
                        deleted.push(eb_api::files::FileTouch {
                            path: raw.to_string(),
                            action: eb_api::files::FileAction::Delete,
                        });
                    }
                    results.push(message);
                }
                Err(message) => {
                    any_failed = true;
                    results.push(format!("{raw}: {message}"));
                }
            }
        }
        if !deleted.is_empty() {
            let _ = ctx
                .sink
                .send(eb_api::AgentEvent::FileReport { touches: deleted });
        }
        let joined = results.join("\n");
        report(
            ctx,
            if any_failed { "Failed" } else { "Ran" },
            format!("Delete {}", gate_title(args)),
            truncate_tail(&joined, TOOL_OUTPUT_CAP),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(root: &Path, args: serde_json::Value) -> Vec<String> {
        let (sink, stream) = eb_api::AgentSink::channel();
        let mut jobs = JobTable::default();
        let mut ask = |_class: &str, _path: Option<&std::path::Path>, _title: &str| PermissionDecision::Cancelled;
        let mut ctx = ToolContext {
            root,
            sink: &sink,
            jobs: &mut jobs,
        };
        let result = ReplaceInFile.run(&args, &mut ctx, &mut ask);
        assert!(result.contains("replaced"), "{result}");
        let mut headers = Vec::new();
        while let Ok(event) = stream.try_recv() {
            if let eb_api::AgentEvent::Block {
                block: eb_api::model::Block::Diff { lines, .. },
            } = event
            {
                headers.extend(lines.iter().filter_map(|line| match line {
                    eb_api::model::DiffLine::Context(text) => Some(text.clone()),
                    _ => None,
                }));
            }
        }
        headers
    }

    /// Review locates a change from the block the tool reported, so the
    /// report has to say where the edit landed: a pure deletion leaves
    /// nothing to match in the new version, and repeated new text matches in
    /// several places.
    #[test]
    fn a_reported_edit_names_the_line_it_landed_on() {
        let root = std::env::temp_dir().join("eb-fs-edit-lines");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();

        let deleted = edit(
            &root,
            serde_json::json!({ "path": "a.txt", "old_string": "three\n", "new_string": "" }),
        );
        assert_eq!(deleted, ["@@ -3,1 +3,0 @@"]);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\ntwo\nfour\n"
        );

        let replaced = edit(
            &root,
            serde_json::json!({ "path": "a.txt", "old_string": "two\n", "new_string": "TWO\n" }),
        );
        assert_eq!(replaced, ["@@ -2,1 +2,1 @@"]);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
