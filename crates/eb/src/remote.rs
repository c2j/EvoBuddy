//! EvoRemote Controller entry points for the host: configuration from the
//! process environment and the headless `evobuddy remote …` subcommands.
//!
//! The client itself is `eb_api::evoremote` — no GTK, unit- and
//! integration-tested against a loopback mock. This module is the thin host
//! seam around it: it turns an operator's environment into a validated
//! [`ControllerClient`], parses the command line, and prints one JSON
//! document on stdout or one report on stderr.
//!
//! ```text
//! evobuddy remote observability
//! evobuddy remote approvals --task <id> [--attempt <id>]
//! evobuddy remote batch-answer --task <id> --answers <file.json>
//! ```
//!
//! Exit status: `0` the request succeeded (including an empty queue and a
//! fully applied batch); `1` the Controller could not be reached, refused, or
//! answered unreadably; `2` usage, configuration or input was wrong and
//! nothing was sent; `3` the batch was applied only in part — every per-item
//! result is on stdout, nothing is dropped.
//!
//! The environment follows the E5 transfer wiring ([`crate::transfer`]):
//!
//! | variable | meaning |
//! |---|---|
//! | `EVOBUDDY_REMOTE_CONTROLLER_URL` | required; `http://host[:port]`, on loopback or a private address |
//! | `EVOBUDDY_REMOTE_TOKEN` | the device bearer credential — or … |
//! | `EVOBUDDY_REMOTE_TOKEN_FILE` | … a file holding it (one trailing newline allowed; on Unix readable by its owner only) |
//! | `EVOBUDDY_REMOTE_LOOPBACK_ONLY` | `1` tightens the host policy to loopback only (overrides `EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST`, fail-closed) |
//! | `EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST` | names one public host that may be reached over plain HTTP (ignored when `EVOBUDDY_REMOTE_LOOPBACK_ONLY=1`) |
//! | `EVOBUDDY_REMOTE_TIMEOUT_MS` | total budget per request (default 30000) |

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eb_api::evoremote::{
    AttemptId, BatchAnswerItem, BatchAnswerOutcome, ClientConfig, ClientError, ControllerClient,
    DeviceToken, HostPolicy, TaskId,
};
use serde::Serialize;

const CONTROLLER_URL: &str = "EVOBUDDY_REMOTE_CONTROLLER_URL";
const TOKEN: &str = "EVOBUDDY_REMOTE_TOKEN";
const TOKEN_FILE: &str = "EVOBUDDY_REMOTE_TOKEN_FILE";
const LOOPBACK_ONLY: &str = "EVOBUDDY_REMOTE_LOOPBACK_ONLY";
const ALLOW_PUBLIC_HOST: &str = "EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST";
const TIMEOUT_MS: &str = "EVOBUDDY_REMOTE_TIMEOUT_MS";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// An answers file larger than this is not read.
const MAX_ANSWERS_FILE_BYTES: u64 = 256 * 1024;

pub(crate) const EXIT_REQUEST_FAILED: i32 = 1;
pub(crate) const EXIT_USAGE: i32 = 2;
pub(crate) const EXIT_PARTIAL: i32 = 3;

const USAGE: &str = "usage: evobuddy remote observability\n       evobuddy remote approvals --task <id> [--attempt <id>]\n       evobuddy remote batch-answer --task <id> --answers <file.json>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteCommand {
    Observability,
    Approvals {
        task: TaskId,
        attempt: Option<AttemptId>,
    },
    BatchAnswer {
        task: TaskId,
        answers: PathBuf,
    },
}

/// At most 64 characters of command-line text reach a message.
fn preview(value: &str) -> &str {
    match value.char_indices().nth(64) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

fn take_value<'a>(
    args: &mut impl Iterator<Item = &'a String>,
    option: &str,
) -> Result<String, String> {
    args.next()
        .map(Clone::clone)
        .ok_or_else(|| format!("{option} needs a value\n{USAGE}"))
}

pub(crate) fn parse_command(args: &[String]) -> Result<RemoteCommand, String> {
    let mut args = args.iter();
    match args.next().map(String::as_str) {
        Some("observability") if args.next().is_none() => Ok(RemoteCommand::Observability),
        Some("observability") => Err(format!("observability takes no arguments\n{USAGE}")),
        Some("approvals") => {
            let mut task: Option<String> = None;
            let mut attempt: Option<String> = None;
            while let Some(argument) = args.next() {
                match argument.as_str() {
                    "--task" if task.is_none() => task = Some(take_value(&mut args, "--task")?),
                    "--attempt" if attempt.is_none() => {
                        attempt = Some(take_value(&mut args, "--attempt")?)
                    }
                    other => {
                        return Err(format!(
                            "unknown or repeated argument {:?} for approvals\n{USAGE}",
                            preview(other)
                        ))
                    }
                }
            }
            let task = task.ok_or_else(|| format!("approvals needs --task <id>\n{USAGE}"))?;
            Ok(RemoteCommand::Approvals {
                task: TaskId::new(task).map_err(|error| format!("{error}\n{USAGE}"))?,
                attempt: attempt
                    .map(AttemptId::new)
                    .transpose()
                    .map_err(|error| format!("{error}\n{USAGE}"))?,
            })
        }
        Some("batch-answer") => {
            let mut task: Option<String> = None;
            let mut answers: Option<String> = None;
            while let Some(argument) = args.next() {
                match argument.as_str() {
                    "--task" if task.is_none() => task = Some(take_value(&mut args, "--task")?),
                    "--answers" if answers.is_none() => {
                        answers = Some(take_value(&mut args, "--answers")?)
                    }
                    other => {
                        return Err(format!(
                            "unknown or repeated argument {:?} for batch-answer\n{USAGE}",
                            preview(other)
                        ))
                    }
                }
            }
            let task = task.ok_or_else(|| format!("batch-answer needs --task <id>\n{USAGE}"))?;
            let answers =
                answers.ok_or_else(|| format!("batch-answer needs --answers <file.json>\n{USAGE}"))?;
            Ok(RemoteCommand::BatchAnswer {
                task: TaskId::new(task).map_err(|error| format!("{error}\n{USAGE}"))?,
                answers: PathBuf::from(answers),
            })
        }
        _ => Err(USAGE.into()),
    }
}

/// A setting as the environment presents it: unset, or set to a non-blank
/// value. Set-but-blank is a mistake worth naming.
fn setting(
    lookup: &dyn Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Option<String>, String> {
    match lookup(name) {
        None => Ok(None),
        Some(value) if value.trim().is_empty() => Err(format!("{name} must not be empty when set")),
        Some(value) => Ok(Some(value)),
    }
}

fn token_from(lookup: &dyn Fn(&str) -> Option<String>) -> Result<DeviceToken, String> {
    let inline = setting(lookup, TOKEN)?;
    let file = setting(lookup, TOKEN_FILE)?;
    match (inline, file) {
        (Some(_), Some(_)) => Err(format!(
            "{TOKEN} and {TOKEN_FILE} name the same credential twice; set one"
        )),
        (None, None) => Err(format!("one of {TOKEN} or {TOKEN_FILE} is required")),
        (Some(token), None) => DeviceToken::new(token).map_err(|error| format!("{TOKEN}: {error}")),
        (None, Some(path)) => read_token_file(Path::new(&path))
            .and_then(|token| DeviceToken::new(token).map_err(|error| format!("{TOKEN_FILE}: {error}"))),
    }
}

/// Open a regular file without blocking on a FIFO. Checks the target metadata
/// before opening (following symlinks so a symlink to a regular file keeps
/// working) and re-checks the opened file descriptor afterwards to close the
/// TOCTOU window. On Unix `O_NONBLOCK` ensures `open()` never hangs even if a
/// FIFO is swapped in between the two checks.
fn open_regular_file(path: &Path, label: &str) -> Result<(std::fs::File, std::fs::Metadata), String> {
    let named = |message: String| format!("{}: {message}", path.display());
    let pre = std::fs::metadata(path)
        .map_err(|error| named(format!("cannot open {label}: {error}")))?;
    if !pre.is_file() {
        return Err(named(format!("{label} must be a regular file")));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|error| named(format!("cannot open {label}: {error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| named(format!("cannot stat {label}: {error}")))?;
    if !metadata.is_file() {
        return Err(named(format!("{label} must be a regular file")));
    }
    Ok((file, metadata))
}

/// The credential is read from a regular file, no larger than a credential,
/// readable by its owner alone. One trailing newline is tolerated — the way
/// `echo` and editors leave a file.
fn read_token_file(path: &Path) -> Result<String, String> {
    let named = |message: String| format!("{}: {message}", path.display());
    let (file, metadata) = open_regular_file(path, "token file")?;
    let ceiling = DeviceToken::MAX_BYTES as u64 + 2;
    if metadata.len() > ceiling {
        return Err(named("token file is too large".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(named(
                "token file must be readable by its owner only (chmod 600)".into(),
            ));
        }
    }
    // The size on disk was checked a moment ago; the cap on the read is what
    // holds if the file grows in between.
    let mut bytes = Vec::new();
    file.take(ceiling + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| named(format!("cannot read token file: {error}")))?;
    if bytes.len() as u64 > ceiling {
        return Err(named("token file is too large".into()));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| named("token file is not UTF-8".into()))?;
    let token = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    Ok(token.to_string())
}

/// Build the client the environment describes. Every rule that can be broken
/// by a typo is applied here, before a socket is opened.
pub(crate) fn client_from_lookup(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<ControllerClient, String> {
    let url = setting(lookup, CONTROLLER_URL)?
        .ok_or_else(|| format!("{CONTROLLER_URL} is required"))?;
    let token = token_from(lookup)?;
    let mut config = ClientConfig::new(url, token);
    match setting(lookup, LOOPBACK_ONLY)?.as_deref() {
        None => {}
        Some("1") => config = config.with_host_policy(HostPolicy::LoopbackOnly),
        Some(other) => {
            return Err(format!(
                "{LOOPBACK_ONLY} must be 1 or unset, got {:?}",
                preview(other)
            ))
        }
    }
    if let Some(host) = setting(lookup, ALLOW_PUBLIC_HOST)? {
        config = config
            .allow_public_host(host)
            .map_err(|error| format!("{ALLOW_PUBLIC_HOST}: {error}"))?;
    }
    let timeout = match setting(lookup, TIMEOUT_MS)? {
        None => DEFAULT_TIMEOUT_MS,
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|milliseconds| *milliseconds > 0)
            .ok_or_else(|| format!("{TIMEOUT_MS} must be a positive whole number of milliseconds"))?,
    };
    config = config.with_total_timeout(Duration::from_millis(timeout));
    ControllerClient::new(config).map_err(|error| error.to_string())
}

pub(crate) fn client_from_env() -> Result<ControllerClient, String> {
    client_from_lookup(&|name| std::env::var(name).ok())
}

/// A finished request: the JSON document for stdout and the exit status it
/// earned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub json: String,
    pub exit_code: i32,
}

/// A request that did not succeed, with the report to print for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub report: String,
    pub exit_code: i32,
}

impl Failure {
    fn new(error: ClientError, mutation: bool) -> Self {
        // Errors in the caller's own input or configuration sent nothing;
        // everything else means the request left and did not come back clean.
        let exit_code = match &error {
            ClientError::Config(_)
            | ClientError::EndpointDenied { .. }
            | ClientError::InvalidInput(_)
            | ClientError::BatchTooLarge { .. } => EXIT_USAGE,
            _ => EXIT_REQUEST_FAILED,
        };
        let mut report = format!("remote: {}: {error}", error.code());
        if let Some(api) = error.api() {
            if !api.details.is_null() {
                let _ = write!(report, "\nremote: details: {}", api.details);
            }
        }
        if mutation && error.outcome_unknown() {
            let _ = write!(
                report,
                "\nremote: the Controller may have applied part of this batch. Re-read the queue \
                 (evobuddy remote approvals --task <id>) before deciding anything; re-sending the \
                 same answers with the same idempotency keys is safe."
            );
        }
        Self { report, exit_code }
    }
}

/// The answers file is a JSON array of `BatchAnswerItem`s — exactly the
/// Controller's wire items, so an operator can cut them out of
/// `evobuddy remote approvals` output and add an `idempotency_key`.
fn read_answers(path: &Path) -> Result<Vec<BatchAnswerItem>, String> {
    let named = |message: String| format!("{}: {message}", path.display());
    let (file, _) = open_regular_file(path, "answers file")?;
    let mut bytes = Vec::new();
    file.take(MAX_ANSWERS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| named(format!("cannot read answers file: {error}")))?;
    if bytes.len() as u64 > MAX_ANSWERS_FILE_BYTES {
        return Err(named(format!(
            "answers file exceeds {MAX_ANSWERS_FILE_BYTES} bytes"
        )));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| named(format!("answers file must be a JSON array of answers: {error}")))
}

/// What the operator gets for a batch: the per-item outcome plus the two
/// counts that say whether anything needs attention.
#[derive(Serialize)]
struct BatchReport<'a> {
    succeeded: usize,
    failed: usize,
    #[serde(flatten)]
    outcome: &'a BatchAnswerOutcome,
}

pub(crate) fn execute(client: &ControllerClient, command: &RemoteCommand) -> Result<Outcome, Failure> {
    match command {
        RemoteCommand::Observability => {
            let snapshot = client
                .observability()
                .map_err(|error| Failure::new(error, false))?;
            Ok(Outcome {
                json: serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".into()),
                exit_code: 0,
            })
        }
        RemoteCommand::Approvals { task, attempt } => {
            let queue = client
                .pending_approvals(task, attempt.as_ref())
                .map_err(|error| Failure::new(error, false))?;
            Ok(Outcome {
                json: serde_json::to_string_pretty(&queue).unwrap_or_else(|_| "{}".into()),
                exit_code: 0,
            })
        }
        RemoteCommand::BatchAnswer { task, answers } => {
            let answers = read_answers(answers).map_err(|message| {
                Failure::new(ClientError::InvalidInput(message), false)
            })?;
            let outcome = client
                .batch_answer_approvals(task, answers)
                .map_err(|error| Failure::new(error, true))?;
            let report = BatchReport {
                succeeded: outcome.succeeded(),
                failed: outcome.failed(),
                outcome: &outcome,
            };
            Ok(Outcome {
                json: serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into()),
                // A partially applied batch is not a success: the document
                // is printed in full, and the status says to look at it.
                exit_code: if outcome.is_fully_succeeded() {
                    0
                } else {
                    EXIT_PARTIAL
                },
            })
        }
    }
}

/// `evobuddy remote …`: parse, configure, run, print. Never opens a window.
pub(crate) fn run(args: Vec<String>) -> i32 {
    let command = match parse_command(&args) {
        Ok(command) => command,
        Err(usage) => {
            eprintln!("remote: {usage}");
            return EXIT_USAGE;
        }
    };
    let client = match client_from_env() {
        Ok(client) => client,
        Err(error) => {
            eprintln!("remote: {error}");
            return EXIT_USAGE;
        }
    };
    match execute(&client, &command) {
        Ok(outcome) => {
            println!("{}", outcome.json);
            outcome.exit_code
        }
        Err(failure) => {
            eprintln!("{}", failure.report);
            failure.exit_code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    const TOKEN: &str = "test-device-token-7f3a9c";

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn parse_command_accepts_the_three_forms_and_nothing_else() {
        assert_eq!(parse_command(&args(&["observability"])), Ok(RemoteCommand::Observability));
        assert_eq!(
            parse_command(&args(&["approvals", "--task", "task-1"])),
            Ok(RemoteCommand::Approvals {
                task: TaskId::new("task-1").unwrap(),
                attempt: None
            })
        );
        assert_eq!(
            parse_command(&args(&["approvals", "--attempt", "attempt-2", "--task", "task-1"])),
            Ok(RemoteCommand::Approvals {
                task: TaskId::new("task-1").unwrap(),
                attempt: Some(AttemptId::new("attempt-2").unwrap())
            })
        );
        assert_eq!(
            parse_command(&args(&["batch-answer", "--task", "task-1", "--answers", "/tmp/a.json"])),
            Ok(RemoteCommand::BatchAnswer {
                task: TaskId::new("task-1").unwrap(),
                answers: PathBuf::from("/tmp/a.json")
            })
        );
        for (bad, expected) in [
            (vec![], "usage: evobuddy remote observability"),
            (args(&["observe"]), "usage: evobuddy remote observability"),
            (args(&["observability", "--task", "x"]), "observability takes no arguments"),
            (args(&["approvals"]), "approvals needs --task <id>"),
            (args(&["approvals", "--task"]), "--task needs a value"),
            (args(&["approvals", "--task", "a", "--task", "b"]), "unknown or repeated argument \"--task\""),
            (args(&["approvals", "--task", "a", "--yes"]), "unknown or repeated argument \"--yes\""),
            (args(&["approvals", "--task", "../audit"]), "is not a valid wire id"),
            (args(&["approvals", "--task", "a", "--attempt", "bad id"]), "is not a valid wire id"),
            (args(&["batch-answer", "--task", "a"]), "batch-answer needs --answers <file.json>"),
            (args(&["batch-answer", "--answers", "/tmp/a.json"]), "batch-answer needs --task <id>"),
            (args(&["batch-answer", "--task", "a", "--answers", "/a", "--answers", "/b"]), "unknown or repeated argument \"--answers\""),
            (args(&["batch-answer", "--task", "a", "--answers", "/a", "extra"]), "unknown or repeated argument \"extra\""),
        ] {
            let error = parse_command(&bad).err().unwrap_or_else(|| panic!("accepted {bad:?}"));
            assert!(error.contains(expected), "{bad:?}: {error}");
            assert!(error.ends_with(USAGE), "{bad:?}: {error}");
        }
        // A long unknown argument is echoed bounded.
        let long = "x".repeat(500);
        let error = parse_command(&args(&["observability", long.as_str()])).unwrap_err();
        assert!(error.len() < USAGE.len() + 120, "{error}");
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn client_settings_are_validated_before_a_socket_opens() {
        let ok = client_from_lookup(&env(&[
            ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:8080"),
            ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
        ]))
        .unwrap();
        assert_eq!(ok.config().base_url(), "http://127.0.0.1:8080");
        assert_eq!(ok.config().total_timeout(), Duration::from_millis(30_000));
        assert_eq!(ok.config().host_policy(), HostPolicy::LoopbackAndPrivate);

        let tight = client_from_lookup(&env(&[
            ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:8080"),
            ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
            ("EVOBUDDY_REMOTE_LOOPBACK_ONLY", "1"),
            ("EVOBUDDY_REMOTE_TIMEOUT_MS", "2500"),
        ]))
        .unwrap();
        assert_eq!(tight.config().host_policy(), HostPolicy::LoopbackOnly);
        assert_eq!(tight.config().total_timeout(), Duration::from_millis(2500));

        // A public host needs its exact name, and then is admitted — unless
        // LOOPBACK_ONLY is set, which fails closed and still refuses it.
        let named = client_from_lookup(&env(&[
            ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://8.8.8.8:80"),
            ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
            ("EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST", "8.8.8.8"),
        ]))
        .unwrap();
        assert_eq!(named.config().allowed_public_hosts(), &["8.8.8.8".to_string()]);

        let loopback_wins = client_from_lookup(&env(&[
            ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://8.8.8.8:80"),
            ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
            ("EVOBUDDY_REMOTE_LOOPBACK_ONLY", "1"),
            ("EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST", "8.8.8.8"),
        ]))
        .err()
        .expect("LOOPBACK_ONLY=1 must refuse public host even when allowlisted");
        assert!(
            loopback_wins.contains("8.8.8.8") && loopback_wins.contains("policy"),
            "{loopback_wins}"
        );

        for (pairs, expected) in [
            (vec![], "EVOBUDDY_REMOTE_CONTROLLER_URL is required"),
            (vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1")], "one of EVOBUDDY_REMOTE_TOKEN or EVOBUDDY_REMOTE_TOKEN_FILE is required"),
            (
                vec![
                    ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"),
                    ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
                    ("EVOBUDDY_REMOTE_TOKEN_FILE", "/tmp/token"),
                ],
                "name the same credential twice; set one",
            ),
            (
                vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"), ("EVOBUDDY_REMOTE_TOKEN", " ")],
                "EVOBUDDY_REMOTE_TOKEN must not be empty when set",
            ),
            (
                vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"), ("EVOBUDDY_REMOTE_TOKEN", "bad token")],
                "EVOBUDDY_REMOTE_TOKEN: invalid input: device token must be visible ASCII without whitespace",
            ),
            (
                vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"), ("EVOBUDDY_REMOTE_TOKEN_FILE", "/nonexistent/evobuddy-token")],
                "cannot open token file",
            ),
            (
                vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", " "), ("EVOBUDDY_REMOTE_TOKEN", TOKEN)],
                "EVOBUDDY_REMOTE_CONTROLLER_URL must not be empty when set",
            ),
            (
                vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", "https://127.0.0.1:1"), ("EVOBUDDY_REMOTE_TOKEN", TOKEN)],
                "controller configuration: https:// is not supported",
            ),
            (
                vec![("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://8.8.8.8"), ("EVOBUDDY_REMOTE_TOKEN", TOKEN)],
                "controller host 8.8.8.8 resolves to 8.8.8.8",
            ),
            (
                vec![
                    ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"),
                    ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
                    ("EVOBUDDY_REMOTE_LOOPBACK_ONLY", "yes"),
                ],
                "EVOBUDDY_REMOTE_LOOPBACK_ONLY must be 1 or unset, got \"yes\"",
            ),
            (
                vec![
                    ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"),
                    ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
                    ("EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST", "*.example.com"),
                ],
                "EVOBUDDY_REMOTE_ALLOW_PUBLIC_HOST: invalid input: controller base_url host \"*.example.com\" is not a valid host name",
            ),
            (
                vec![
                    ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"),
                    ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
                    ("EVOBUDDY_REMOTE_TIMEOUT_MS", "0"),
                ],
                "EVOBUDDY_REMOTE_TIMEOUT_MS must be a positive whole number of milliseconds",
            ),
            (
                vec![
                    ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"),
                    ("EVOBUDDY_REMOTE_TOKEN", TOKEN),
                    ("EVOBUDDY_REMOTE_TIMEOUT_MS", "soon"),
                ],
                "EVOBUDDY_REMOTE_TIMEOUT_MS must be a positive whole number of milliseconds",
            ),
        ] {
            let error = client_from_lookup(&env(&pairs)).err().unwrap_or_else(|| panic!("accepted {pairs:?}"));
            assert!(error.contains(expected), "{pairs:?}: {error}");
        }
    }

    /// A private scratch directory (0700) that removes itself.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);

            let pid = std::process::id();
            let base = std::env::temp_dir();
            for _ in 0..128 {
                let seq = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|passed| passed.as_nanos())
                    .unwrap_or_default();
                let path = base.join(format!("evobuddy-remote-{pid}-{nonce}-{seq}"));
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&path) {
                    Ok(()) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                                .expect("private scratch");
                        }
                        return Self(path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("scratch: {error}"),
                }
            }
            panic!("scratch: could not create a unique directory after 128 attempts");
        }

        fn file(&self, name: &str, contents: &[u8], mode: u32) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).expect("write fixture");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                    .expect("chmod fixture");
            }
            let _ = mode;
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn from_file(path: &Path) -> Result<ControllerClient, String> {
        client_from_lookup(&env(&[
            ("EVOBUDDY_REMOTE_CONTROLLER_URL", "http://127.0.0.1:1"),
            ("EVOBUDDY_REMOTE_TOKEN_FILE", &path.display().to_string()),
        ]))
    }

    #[test]
    fn a_token_file_is_read_like_a_credential_not_like_text() {
        let scratch = Scratch::new();
        let plain = scratch.file("token", TOKEN.as_bytes(), 0o600);
        assert!(from_file(&plain).is_ok());
        // One trailing newline, either flavour, is what editors leave.
        let newline = scratch.file("token.newline", format!("{TOKEN}\n").as_bytes(), 0o600);
        assert!(from_file(&newline).is_ok());
        let crlf = scratch.file("token.crlf", format!("{TOKEN}\r\n").as_bytes(), 0o600);
        assert!(from_file(&crlf).is_ok());
        // Two newlines are whitespace inside the credential.
        let doubled = scratch.file("token.doubled", format!("{TOKEN}\n\n").as_bytes(), 0o600);
        assert!(from_file(&doubled).unwrap_err().contains("visible ASCII"));

        // The credential is what the file holds, byte for byte.
        let other = "another-device-token";
        let swapped = scratch.file("token.other", other.as_bytes(), 0o600);
        let client = from_file(&swapped).unwrap();
        assert_eq!(client.config().base_url(), "http://127.0.0.1:1");
        let shown = format!("{:?}", client.config());
        assert!(shown.contains("<redacted>") && !shown.contains(other), "{shown}");

        #[cfg(unix)]
        {
            let shared = scratch.file("token.shared", TOKEN.as_bytes(), 0o644);
            assert!(
                from_file(&shared)
                    .unwrap_err()
                    .contains("readable by its owner only (chmod 600)")
            );
            let group = scratch.file("token.group", TOKEN.as_bytes(), 0o640);
            assert!(from_file(&group).unwrap_err().contains("chmod 600"));
        }
        let not_utf8 = scratch.file("token.latin1", b"caf\xe9", 0o600);
        assert!(from_file(&not_utf8).unwrap_err().contains("not UTF-8"));
        let huge = scratch.file("token.huge", &vec![b't'; 5000], 0o600);
        assert!(from_file(&huge).unwrap_err().contains("too large"));
        assert!(from_file(&scratch.0).unwrap_err().contains("regular file"));
        assert!(read_answers(&scratch.0).unwrap_err().contains("regular file"));
        #[cfg(unix)]
        {
            let fifo = scratch.0.join("pipe");
            let status = std::process::Command::new("mkfifo")
                .args(["-m", "600"])
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success(), "mkfifo failed: {status}");
            let token_fifo = fifo.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send((read_token_file(&token_fifo), read_answers(&token_fifo)));
            });
            let (token_err, answers_err) = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("FIFO path must fail immediately without blocking");
            assert!(
                token_err.unwrap_err().contains("regular file"),
                "token FIFO must be rejected as non-regular"
            );
            assert!(
                answers_err.unwrap_err().contains("regular file"),
                "answers FIFO must be rejected as non-regular"
            );

            // Symlink semantics: target 0600 regular file accepted, 0644 refused, dangling refused.
            let link_ok = scratch.0.join("link.ok");
            std::os::unix::fs::symlink(&plain, &link_ok).expect("symlink ok");
            assert!(from_file(&link_ok).is_ok());

            let shared = scratch.file("token.link_shared", TOKEN.as_bytes(), 0o644);
            let link_bad = scratch.0.join("link.bad");
            std::os::unix::fs::symlink(&shared, &link_bad).expect("symlink bad");
            assert!(from_file(&link_bad).unwrap_err().contains("chmod 600"));

            let link_dangling = scratch.0.join("link.dangling");
            std::os::unix::fs::symlink(scratch.0.join("missing"), &link_dangling)
                .expect("symlink dangling");
            assert!(from_file(&link_dangling).is_err());
        }
        let empty = scratch.file("token.empty", b"", 0o600);
        assert!(from_file(&empty).unwrap_err().contains("must not be empty"));
    }

    #[test]
    fn failure_reports_carry_the_status_and_the_next_step() {
        let refused = ClientError::Api(eb_api::evoremote::ApiError {
            http_status: 404,
            code: "task_not_found".into(),
            message: "task not found".into(),
            operation_id: None,
            authoritative_state_required: false,
            details: serde_json::Value::Null,
        });
        let failure = Failure::new(refused, false);
        assert_eq!(failure.exit_code, EXIT_REQUEST_FAILED);
        assert_eq!(failure.report, "remote: api_error: controller returned HTTP 404 task_not_found: task not found");

        let blocked = ClientError::Api(eb_api::evoremote::ApiError {
            http_status: 503,
            code: "service_blocked".into(),
            message: "blocked".into(),
            operation_id: None,
            authoritative_state_required: true,
            details: serde_json::json!({"blocked": true}),
        });
        let failure = Failure::new(blocked, true);
        assert_eq!(failure.exit_code, EXIT_REQUEST_FAILED);
        assert!(failure.report.contains("remote: details: {\"blocked\":true}"));
        assert!(failure.report.contains("may have applied part of this batch"));
        assert!(failure.report.contains("same idempotency keys is safe"));
        // For a read the same envelope is just an error: there is no batch
        // whose outcome could be in question.
        let read = Failure::new(ClientError::Transport(eb_api::evoremote::TransportError {
            kind: eb_api::evoremote::TransportKind::TimedOut,
            message: "timed out".into(),
            request_sent: true,
        }), false);
        assert!(!read.report.contains("may have applied"));

        for input in [
            ClientError::Config("x".into()),
            ClientError::EndpointDenied { host: "8.8.8.8".into(), address: None },
            ClientError::InvalidInput("x".into()),
            ClientError::BatchTooLarge { count: 65, max: 64 },
        ] {
            let failure = Failure::new(input.clone(), true);
            assert_eq!(failure.exit_code, EXIT_USAGE, "{input:?}");
            assert!(!failure.report.contains("may have applied"), "{input:?}");
        }
        // The device token in a message is the caller's doing; nothing here
        // adds one.
        assert!(!Failure::new(ClientError::Protocol("odd".into()), true).report.contains(TOKEN));
    }

    // - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - -
    // A loopback mock daemon: just enough HTTP/1.1 for the three routes.
    // - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - - -

    type Reply = Box<dyn FnOnce() -> (u16, String) + Send>;

    struct Mock {
        base_url: String,
        requests: Arc<Mutex<Vec<(String, String, Vec<u8>)>>>,
        /// The next reply an authorised request gets, set by the test thread
        /// and taken by the server thread.
        replies: Arc<Mutex<Option<Reply>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Mock {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon");
            let address = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_requests = requests.clone();
            let thread_replies = replies.clone();
            let thread_stop = stop.clone();
            let handle = thread::spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buffer = Vec::new();
                    let mut scratch = [0u8; 4096];
                    loop {
                        let read = stream.read(&mut scratch).unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&scratch[..read]);
                        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                            let length: usize = head
                                .lines()
                                .filter_map(|line| line.split_once(':'))
                                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, value)| value.trim().parse().ok())
                                .unwrap_or(0);
                            if buffer.len() >= position + 4 + length {
                                let method_target: Vec<String> = head
                                    .lines()
                                    .next()
                                    .unwrap_or("")
                                    .split_whitespace()
                                    .map(str::to_string)
                                    .collect();
                                let body = buffer[position + 4..position + 4 + length].to_vec();
                                let authorised = head
                                    .lines()
                                    .any(|line| line.eq_ignore_ascii_case(&format!("authorization: Bearer {TOKEN}")));
                                thread_requests
                                    .lock()
                                    .unwrap()
                                    .push((method_target.first().cloned().unwrap_or_default(), method_target.get(1).cloned().unwrap_or_default(), body));
                                let reply: Option<Reply> = thread_replies.lock().unwrap().take();
                                let (status, body) = if authorised {
                                    reply.map(|reply| reply()).unwrap_or((404, r#"{"code":"route_not_found","message":"no route","operation_id":null,"authoritative_state_required":false,"details":{},"status":404}"#.into()))
                                } else {
                                    (401, r#"{"code":"unauthenticated","message":"unknown device credential","operation_id":null,"authoritative_state_required":false,"details":{},"status":401}"#.into())
                                };
                                let head = format!(
                                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                                let _ = stream.flush();
                                break;
                            }
                        }
                    }
                    let _ = stream.shutdown(Shutdown::Both);
                }
            });
            Self {
                base_url: format!("http://{address}"),
                requests,
                replies,
                stop,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<(String, String, Vec<u8>)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Queue the reply the mock gives the next authorised request.
    fn will_reply(mock: &Mock, reply: impl FnOnce() -> (u16, String) + Send + 'static) {
        *mock.replies.lock().unwrap() = Some(Box::new(reply));
    }

    fn client_for(mock: &Mock) -> ControllerClient {
        ControllerClient::new(ClientConfig::new(
            &mock.base_url,
            DeviceToken::new(TOKEN).unwrap(),
        ))
        .unwrap()
    }

    fn envelope(status: u16, code: &str, authoritative: bool) -> String {
        serde_json::json!({
            "code": code,
            "message": code,
            "operation_id": null,
            "authoritative_state_required": authoritative,
            "details": {},
            "status": status
        })
        .to_string()
    }

    const OBSERVABILITY: &str = r#"{"schema_version":1,"generated_at_unix_ms":1700000000000,"tenant_id":"tenant-a","service":{"incarnation":"inc-1","service_blocked":false},"counters":{"migrations_total":0,"active_migrations":0,"active_tasks":0,"active_executions":0,"migrations_by_phase":{},"active_uploads":0,"unconsumed_ready_credentials":0,"pending_approvals":0,"unknown_effect_reviews":0,"active_fences":0,"frozen_runners":0,"pending_cancels":0,"dispatches_total":0,"events_total":0,"audits_total":0,"idempotency_records":0,"approval_idempotency_records":0,"tenant_storage_bytes":0},"quotas":{"active_migrations":{"used":0,"limit":64,"remaining":64,"warn_percent":80},"active_tasks":{"used":0,"limit":64,"remaining":64,"warn_percent":80},"storage_bytes":{"used":0,"warn_bytes":1048576,"critical_bytes":10485760}},"alerts":[]}"#;

    #[test]
    fn observability_and_approvals_print_json_and_exit_zero() {
        let mock = Mock::start();
        will_reply(&mock, || (200, OBSERVABILITY.to_string()));
        let client = client_for(&mock);
        let outcome = execute(&client, &RemoteCommand::Observability).unwrap();
        assert_eq!(outcome.exit_code, 0);
        let printed: serde_json::Value = serde_json::from_str(&outcome.json).unwrap();
        assert_eq!(printed["tenant_id"], "tenant-a");
        assert_eq!(printed["schema_version"], 1);

        // An empty queue is a clean exit and an honest document.
        will_reply(&mock, || {
            (
                200,
                r#"{"task_id":"task-1","attempt_id":null,"count":0,"pending":[]}"#.to_string(),
            )
        });
        let command = RemoteCommand::Approvals {
            task: TaskId::new("task-1").unwrap(),
            attempt: None,
        };
        let outcome = execute(&client, &command).unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&outcome.json).unwrap()["count"], 0);

        let requests = mock.requests();
        assert_eq!(
            requests.iter().map(|(method, target, _)| (method.as_str(), target.as_str())).collect::<Vec<_>>(),
            vec![("GET", "/v1/observability"), ("GET", "/v1/tasks/task-1/approvals")]
        );
    }

    #[test]
    fn a_missing_task_is_an_error_not_an_empty_queue() {
        let mock = Mock::start();
        let client = client_for(&mock);
        let command = RemoteCommand::Approvals {
            task: TaskId::new("task-9").unwrap(),
            attempt: None,
        };
        let failure = execute(&client, &command).unwrap_err();
        assert_eq!(failure.exit_code, EXIT_REQUEST_FAILED);
        assert!(failure.report.contains("HTTP 404 route_not_found"), "{}", failure.report);
        assert!(!failure.report.contains("may have applied"));
    }

    fn answer_json(approval_id: &str, key: &str) -> serde_json::Value {
        serde_json::json!({
            "approval_id": approval_id,
            "option_id": "allow_once",
            "execution_epoch": 2,
            "attempt_id": "attempt-1",
            "grant_version": 3,
            "idempotency_key": key
        })
    }

    fn batch_command(scratch: &Scratch, answers: &serde_json::Value) -> RemoteCommand {
        let path = scratch.file(
            "answers.json",
            serde_json::to_vec(answers).unwrap().as_slice(),
            0o600,
        );
        RemoteCommand::BatchAnswer {
            task: TaskId::new("task-1").unwrap(),
            answers: path,
        }
    }

    #[test]
    fn a_partly_applied_batch_exits_three_and_keeps_every_result() {
        let scratch = Scratch::new();
        let mock = Mock::start();
        will_reply(&mock, || {
            (
                200,
                serde_json::json!({
                    "task_id": "task-1",
                    "total": 2,
                    "succeeded": 1,
                    "failed": 1,
                    "results": [
                        {"index": 0, "approval_id": "ap-1", "ok": true, "status": 200,
                         "response": {"approval_id": "ap-1", "answered": true, "option_id": "allow_once"}},
                        {"index": 1, "approval_id": "ap-2", "ok": false, "status": 409,
                         "code": "approval_rejected", "message": "approval answer rejected: reason=expired",
                         "details": {"reason": "expired"}}
                    ]
                })
                .to_string(),
            )
        });
        let client = client_for(&mock);
        let command = batch_command(
            &scratch,
            &serde_json::json!([answer_json("ap-1", "k-1"), answer_json("ap-2", "k-2")]),
        );
        let outcome = execute(&client, &command).unwrap();
        assert_eq!(outcome.exit_code, EXIT_PARTIAL);
        let printed: serde_json::Value = serde_json::from_str(&outcome.json).unwrap();
        assert_eq!(printed["succeeded"], 1);
        assert_eq!(printed["failed"], 1);
        assert_eq!(printed["results"][1]["outcome"], "rejected");
        assert_eq!(printed["results"][1]["error"]["code"], "approval_rejected");
        assert_eq!(printed["results"][1]["error"]["details"]["reason"], "expired");
        // The wire request carried both keys.
        let (_, target, body) = &mock.requests()[0];
        assert_eq!(target, "/v1/tasks/task-1/approvals/batch-answer");
        let sent: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(sent["body"]["answers"][0]["idempotency_key"], "k-1");
        assert_eq!(sent["body"]["answers"][1]["idempotency_key"], "k-2");
    }

    #[test]
    fn a_fully_applied_batch_exits_zero() {
        let scratch = Scratch::new();
        let mock = Mock::start();
        will_reply(&mock, || {
            (
                200,
                serde_json::json!({
                    "task_id": "task-1",
                    "total": 1,
                    "succeeded": 1,
                    "failed": 0,
                    "results": [
                        {"index": 0, "approval_id": "ap-1", "ok": true, "status": 200,
                         "response": {"approval_id": "ap-1", "answered": true, "option_id": "allow_once"}}
                    ]
                })
                .to_string(),
            )
        });
        let client = client_for(&mock);
        let command = batch_command(&scratch, &serde_json::json!([answer_json("ap-1", "k-1")]));
        let outcome = execute(&client, &command).unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&outcome.json).unwrap()["failed"], 0);
    }

    #[test]
    fn a_blocked_batch_says_its_outcome_is_unknown() {
        let scratch = Scratch::new();
        let mock = Mock::start();
        will_reply(&mock, || (503, envelope(503, "service_blocked", true)));
        let client = client_for(&mock);
        let command = batch_command(&scratch, &serde_json::json!([answer_json("ap-1", "k-1")]));
        let failure = execute(&client, &command).unwrap_err();
        assert_eq!(failure.exit_code, EXIT_REQUEST_FAILED);
        assert!(failure.report.contains("HTTP 503 service_blocked"), "{}", failure.report);
        assert!(failure.report.contains("may have applied part of this batch"), "{}", failure.report);
        assert!(failure.report.contains("evobuddy remote approvals --task <id>"), "{}", failure.report);
    }

    #[test]
    fn bad_answers_files_are_usage_errors_and_send_nothing() {
        let scratch = Scratch::new();
        let mock = Mock::start();
        let client = client_for(&mock);
        let item = |approval_id: &str, key: &str| {
            serde_json::to_string(&answer_json(approval_id, key)).unwrap()
        };
        let many = format!(
            "[{}]",
            (0..65)
                .map(|index| item("ap-1", &format!("k{index}")))
                .collect::<Vec<_>>()
                .join(",")
        );
        let with_unknown_field = format!(
            "[{}]",
            item("ap-1", "k").replace(
                "\"idempotency_key\":\"k\"",
                "\"idempotency_key\":\"k\",\"auto\":true",
            )
        );
        assert!(with_unknown_field.contains("\"auto\""));
        assert!(with_unknown_field.starts_with('['));
        for (name, text, expected) in [
            ("object", "{\"answers\":[]}".to_string(), "must be a JSON array of answers"),
            ("incomplete", "[{\"approval_id\":\"ap-1\",\"option_id\":\"allow_once\"}]".to_string(), "missing field"),
            ("unknown", with_unknown_field, "unknown field `auto`"),
            ("bad id", item("bad/id", "k"), "must be a JSON array of answers"),
            ("too many", many, "batch_too_large"),
        ] {
            let command = RemoteCommand::BatchAnswer {
                task: TaskId::new("task-1").unwrap(),
                answers: scratch.file(&format!("{name}.json"), text.as_bytes(), 0o600),
            };
            let failure = execute(&client, &command).unwrap_err();
            assert_eq!(failure.exit_code, EXIT_USAGE, "{name}");
            assert!(failure.report.contains(expected), "{name}: {}", failure.report);
            assert!(!failure.report.contains("may have applied"), "{name}");
        }
        // Unreadable and oversized files.
        let absent = RemoteCommand::BatchAnswer {
            task: TaskId::new("task-1").unwrap(),
            answers: scratch.0.join("missing.json"),
        };
        assert!(execute(&client, &absent).unwrap_err().report.contains("cannot open answers file"));
        let oversized = scratch.file("huge.json", &vec![b' '; 300 * 1024], 0o600);
        let command = RemoteCommand::BatchAnswer {
            task: TaskId::new("task-1").unwrap(),
            answers: oversized,
        };
        assert!(execute(&client, &command).unwrap_err().report.contains("exceeds 262144 bytes"));
        // None of that reached the wire.
        assert!(mock.requests().is_empty(), "{:?}", mock.requests());

        // An empty batch is a valid no-op, not an error.
        let command = RemoteCommand::BatchAnswer {
            task: TaskId::new("task-1").unwrap(),
            answers: scratch.file("empty.json", b"[]", 0o600),
        };
        will_reply(&mock, || {
            (
                200,
                serde_json::json!({"task_id": "task-1", "total": 0, "succeeded": 0, "failed": 0, "results": []})
                    .to_string(),
            )
        });
        assert_eq!(execute(&client, &command).unwrap().exit_code, 0);
        assert_eq!(mock.requests().len(), 1);
    }

    #[test]
    fn the_wrong_token_is_reported_as_the_controllers_answer() {
        let mock = Mock::start();
        let client = ControllerClient::new(ClientConfig::new(
            &mock.base_url,
            DeviceToken::new("another-device-token").unwrap(),
        ))
        .unwrap();
        let failure = execute(&client, &RemoteCommand::Observability).unwrap_err();
        assert_eq!(failure.exit_code, EXIT_REQUEST_FAILED);
        assert!(failure.report.contains("HTTP 401 unauthenticated"), "{}", failure.report);
        assert!(!failure.report.contains("another-device-token"));
    }
}
