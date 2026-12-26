//! Test helper for the Python test server (PLAN 9.5).
//!
//! Runs `python -m tests.server` from the repository root as a child process,
//! reads the port it prints, and kills the child when the handle drops.
//!
//! Use it from a crate test file (not from a library module):
//!
//! ```ignore
//! #[path = "../../../tests/rust/server.rs"]
//! mod server;
//!
//! let s = server::TestServer::start();
//! let r = s.get("/f/static/");
//! ```
//!
//! Each test calls `TestServer::start()` for its own server, so counters and
//! robots content never leak between tests. The Python used is `$MARAUDERS_TEST_PYTHON`
//! if set, else `<repo>/.venv/bin/python` if it exists, else `python3`. It must
//! be Python 3.9 or newer; the repo venv is 3.10.
//!
//! Requests are plain HTTP over `127.0.0.1` only. Nothing leaves the machine.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

/// How long `start` waits for the server's port line.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);

/// A response received from the test server.
pub struct Response {
    pub status: u16,
    /// Header names are lower-cased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// Value of the first header with this name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        let want = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == want)
            .map(|(_, v)| v.as_str())
    }

    /// Body as text, lossily decoded.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One running `tests.server` process. Killed on drop.
pub struct TestServer {
    child: Child,
    // Held open: the server stops when its stdin reaches end-of-file.
    stdin: Option<ChildStdin>,
    port: u16,
}

impl TestServer {
    /// Starts a server on an ephemeral loopback port and waits for its port line.
    pub fn start() -> Self {
        let root = repo_root();
        let python = python_path(&root);
        let mut child = Command::new(&python)
            .arg("-m")
            .arg("tests.server")
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {}: {e}", python.display()));
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .unwrap_or_else(|| panic!("test server has no stdout"));

        // A thread reads the child's stdout so the startup wait can time out.
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let mut port = None;
        for _ in 0..4 {
            let Ok(line) = rx.recv_timeout(STARTUP_TIMEOUT) else {
                break;
            };
            if let Some(p) = line.trim().strip_prefix("PORT=") {
                port = p.parse::<u16>().ok();
                break;
            }
        }
        let Some(port) = port else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("test server did not print PORT=<n>");
        };
        Self { child, stdin, port }
    }

    /// The loopback port the server listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `http://127.0.0.1:<port>`.
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Absolute URL for `path`, which starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url())
    }

    /// `GET path` with `Connection: close`.
    pub fn get(&self, path: &str) -> Response {
        self.request("GET", path, &[])
    }

    /// `POST path` with a raw body.
    pub fn post(&self, path: &str, body: &[u8]) -> Response {
        self.request("POST", path, body)
    }

    /// Clears request counters and robots content (`POST /__reset`).
    pub fn reset(&self) {
        let r = self.post("/__reset", &[]);
        assert_eq!(r.status, 200, "reset failed: {}", r.text());
    }

    /// Serves the robots content of fixture `name` at `/robots.txt`.
    pub fn set_robots_fixture(&self, name: &str) {
        let body = format!("{{\"fixture\": \"{name}\"}}");
        let r = self.post("/__set_robots", body.as_bytes());
        assert_eq!(r.status, 200, "set_robots failed: {}", r.text());
    }

    /// Serves `body` with `status` at `/robots.txt`.
    pub fn set_robots(&self, status: u16, body: &str) {
        let json = serde_json_free_object(status, body);
        let r = self.post("/__set_robots", json.as_bytes());
        assert_eq!(r.status, 200, "set_robots failed: {}", r.text());
    }

    fn request(&self, method: &str, path: &str, body: &[u8]) -> Response {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port))
            .unwrap_or_else(|e| panic!("connect to test server: {e}"));
        let timeout = Some(Duration::from_secs(60));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            self.port,
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .unwrap_or_else(|e| panic!("write request: {e}"));
        stream
            .write_all(body)
            .unwrap_or_else(|e| panic!("write body: {e}"));
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .unwrap_or_else(|e| panic!("read response: {e}"));
        parse_response(&raw)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Closing stdin asks the server to stop. Kill covers a server that is stuck.
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Builds `{"status": N, "body": "..."}` without a JSON crate. Quotes and
/// backslashes in `body` are escaped; other control characters are not used.
fn serde_json_free_object(status: u16, body: &str) -> String {
    let escaped = body
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("{{\"status\": {status}, \"body\": \"{escaped}\"}}")
}

fn parse_response(raw: &[u8]) -> Response {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed response: no header end"));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("malformed status line: {status_line}"));
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    Response {
        status,
        headers,
        body,
    }
}

/// Walks up from this crate's manifest dir to the directory that holds `tests/server`.
fn repo_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        if dir
            .join("tests")
            .join("server")
            .join("__main__.py")
            .is_file()
        {
            return dir;
        }
        assert!(dir.pop(), "repository root with tests/server not found");
    }
}

fn python_path(root: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os("MARAUDERS_TEST_PYTHON") {
        return PathBuf::from(p);
    }
    let venv = if cfg!(windows) {
        root.join(".venv").join("Scripts").join("python.exe")
    } else {
        root.join(".venv").join("bin").join("python")
    };
    if venv.is_file() {
        venv
    } else {
        PathBuf::from("python3")
    }
}
