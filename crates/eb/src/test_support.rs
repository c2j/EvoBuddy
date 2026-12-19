//! Test-only fixtures shared by modules that talk to the local mock server.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

/// The local OpenAI-compatible mock, reaped when the test drops it — including
/// while unwinding from a failed assertion or a panic in the constructor.
pub(crate) struct MockServer {
    child: Child,
    pub(crate) address: String,
}

impl MockServer {
    pub(crate) fn start(mode: &str) -> Self {
        let child = Command::new("python3")
            .args(["tests/fixtures/openai_mock.py"])
            .env("MOCK_MODE", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start mock server");
        // Drop runs on every early exit below, so a failed handshake cannot
        // leave the child behind either.
        let mut server = Self {
            child,
            address: String::new(),
        };
        let stdout = server.child.stdout.take().expect("mock server stdout");
        let mut lines = BufReader::new(stdout).lines();
        server.address = lines
            .next()
            .expect("mock server prints its address")
            .expect("mock server address line");
        server
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
