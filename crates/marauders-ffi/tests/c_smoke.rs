//! Runs the C smoke program (`tests/rust/ffi_smoke.c`) against the built
//! library and checks that every allocation the ABI hands out is freed .
//!
//! Where it runs: Linux under valgrind (memcheck, leak check on definite leaks),
//! and macOS under `leaks`. Windows, and any machine without a C compiler or
//! without the leak tool, skips with the reason printed. Setting
//! `MARAUDERS_REQUIRE_C_TESTS=1` (CI on Linux) turns each skip into a failure.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "tests report failures by panic"
)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

const REQUIRE_VAR: &str = "MARAUDERS_REQUIRE_C_TESTS";

/// Prints the reason and returns, or panics when the run is required.
fn skip(reason: &str) {
    let required = std::env::var_os(REQUIRE_VAR).is_some_and(|v| v == "1");
    assert!(!required, "C smoke test required but cannot run: {reason}");
    eprintln!("SKIPPED ffi_free_is_called_for_every_alloc: {reason}");
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    manifest_dir().join("../..")
}

/// The target directory of this test binary: `target/<profile>`.
fn profile_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    // target/<profile>/deps/<binary>
    exe.parent()
        .and_then(Path::parent)
        .expect("target profile directory")
        .to_path_buf()
}

fn find_cc() -> Option<String> {
    let candidates = std::env::var("CC").ok().into_iter().chain([
        "cc".to_owned(),
        "gcc".to_owned(),
        "clang".to_owned(),
    ]);
    candidates.into_iter().find(|c| {
        Command::new(c)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// True when `name` is a file on PATH. Runs nothing, so tools without a
/// `--version` flag (such as `leaks`) are found too.
fn tool_exists(name: &str) -> bool {
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(&exe).is_file()))
}

/// Builds the cdylib with the same profile as this test binary.
fn build_library(profile: &Path) {
    let mut cmd = Command::new(env!("CARGO"));
    cmd.args(["build", "--locked", "-p", "marauders-ffi", "--lib"])
        .current_dir(repo_root());
    // The same target directory too: under `cargo llvm-cov` it is not `target/`,
    // and the C program links against what is next to this test binary.
    if let Some(target) = profile.parent() {
        cmd.arg("--target-dir").arg(target);
    }
    if profile.ends_with("release") {
        cmd.arg("--release");
    }
    let status = cmd.status().expect("run cargo build");
    assert!(status.success(), "cargo build of marauders-ffi failed");
}

/// One HTTP response per connection on 127.0.0.1. Returns the page URL.
fn serve_page() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf);
            let body = "<html><body><h1>Smoke title</h1></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}/smoke")
}

#[test]
fn ffi_free_is_called_for_every_alloc() {
    if cfg!(windows) {
        skip("Windows: the leak tools used here are not available");
        return;
    }
    let Some(cc) = find_cc() else {
        skip("no C compiler (tried $CC, cc, gcc, clang)");
        return;
    };
    let leak_tool: Vec<&str> = if cfg!(target_os = "linux") && tool_exists("valgrind") {
        vec![
            "valgrind",
            "--leak-check=full",
            "--errors-for-leak-kinds=definite",
            "--error-exitcode=99",
            "--quiet",
        ]
    } else if cfg!(target_os = "macos") && tool_exists("leaks") {
        vec!["leaks", "--atExit", "--"]
    } else {
        skip("no leak checker: valgrind on Linux, leaks on macOS");
        return;
    };

    let profile = profile_dir();
    build_library(&profile);

    let work = std::env::temp_dir().join(format!("mm-ffi-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&work).expect("create work dir");
    let exe = work.join(if cfg!(windows) {
        "ffi_smoke.exe"
    } else {
        "ffi_smoke"
    });
    let include = manifest_dir().join("include");
    let source = repo_root().join("tests/rust/ffi_smoke.c");
    let compiled = Command::new(&cc)
        .arg("-std=c11")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-g")
        .arg(format!("-I{}", include.display()))
        .arg(&source)
        .arg(format!("-L{}", profile.display()))
        .arg("-lmarauders_ffi")
        .arg(format!("-Wl,-rpath,{}", profile.display()))
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("run C compiler");
    assert!(compiled.success(), "C smoke program failed to compile");

    let url = serve_page();
    let mut run = Command::new(leak_tool[0]);
    run.args(&leak_tool[1..]).arg(&exe).arg(&url);
    let out = run.output().expect("run leak checker");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        out.status.success(),
        "ffi_smoke under {} failed:\n{text}",
        leak_tool[0]
    );
    assert!(
        text.contains("ffi smoke ok"),
        "smoke program did not finish:\n{text}"
    );
    if leak_tool[0] == "leaks" {
        // `leaks` exits 0 whether or not it could read the heap, so the report
        // line is the evidence.
        assert!(
            text.contains("0 leaks for 0 total leaked bytes"),
            "no leak report from leaks:\n{text}"
        );
    }
}
