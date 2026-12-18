//! Process entry: stdout carries the JSON event stream, stdin answers
//! `--approval stdin` asks, stderr carries usage and configuration errors.

use eb_kernel_cli::{run, Io};
use std::io::{self, BufReader, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let stdin = io::stdin();
    // `Stdin`, not `StdinLock`: the lock guard is not `Send`, and
    // `--operator-stdin` reads stdin from a scoped thread.
    let mut input = BufReader::new(stdin);
    let code = match run(
        &args,
        Io { out: &mut out, input: &mut input, factories: Vec::new() },
    ) {
        Ok(code) => code,
        Err(message) => {
            let _ = out.flush();
            eprintln!("eb-kernel-cli: {message}");
            2
        }
    };
    let _ = out.flush();
    std::process::exit(code);
}
