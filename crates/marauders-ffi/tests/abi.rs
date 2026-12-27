//! Behaviour of the C ABI (called as Rust functions.
//!
//! Each `unsafe` block states why the pointers it passes are valid. Servers
//! run on 127.0.0.1 only; nothing reaches the public internet.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "tests report failures by panic"
)]

use std::ffi::{CStr, CString, c_char, c_int};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::ptr;
use std::thread;

use marauders_ffi::{
    MM_ERR_CONFIG, MM_ERR_INVALID_URL, MM_ERR_INVALID_UTF8, MM_ERR_NUL_IN_DATA,
    MM_ERR_NULL_POINTER, MM_ERR_UNKNOWN_KEY, MM_OK, MmConfig, MmExtracted, MmResult,
    mm_config_free, mm_config_new, mm_config_set_bool, mm_config_set_str, mm_config_set_u64,
    mm_error_code, mm_extract_json, mm_extracted_free, mm_extracted_json, mm_fetch, mm_last_error,
    mm_result_body, mm_result_final_url, mm_result_free, mm_result_kind, mm_result_plan,
    mm_result_retry_after, mm_result_status, mm_result_stop_reason, mm_result_warning,
    mm_result_warning_count,
};

/// Serves every connection with the same raw HTTP response. Returns the base URL.
fn serve(response: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(&response);
        }
    });
    format!("http://127.0.0.1:{port}/page")
}

fn html_response(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("test strings have no NUL")
}

/// A config that may reach 127.0.0.1 and skips robots.txt, for local tests only.
fn local_config() -> *mut MmConfig {
    let mut cfg: *mut MmConfig = ptr::null_mut();
    // SAFETY: `cfg` is a valid out-pointer to a null pointer slot.
    assert_eq!(unsafe { mm_config_new(&raw mut cfg) }, MM_OK);
    assert!(!cfg.is_null());
    let key = cstr("ssrf_block");
    // SAFETY: `cfg` came from mm_config_new and is not freed; `key` is a live NUL-terminated string.
    assert_eq!(
        unsafe { mm_config_set_bool(cfg, key.as_ptr(), false) },
        MM_OK
    );
    let key = cstr("robots_respect");
    // SAFETY: as above.
    assert_eq!(
        unsafe { mm_config_set_bool(cfg, key.as_ptr(), false) },
        MM_OK
    );
    cfg
}

fn fetch_ok(cfg: *const MmConfig, url: &str) -> *mut MmResult {
    let url = cstr(url);
    let mut res: *mut MmResult = ptr::null_mut();
    // SAFETY: `cfg` is a live config handle; `url` is NUL-terminated; `&raw mut res` is a valid out-pointer.
    let rc = unsafe { mm_fetch(cfg, url.as_ptr(), &raw mut res) };
    assert_eq!(rc, MM_OK, "mm_fetch failed: {}", last_error());
    assert!(!res.is_null());
    res
}

fn last_error() -> String {
    // SAFETY: mm_last_error takes no arguments and returns a pointer to a NUL-terminated buffer owned by the library for this thread.
    let p = unsafe { mm_last_error() };
    assert!(!p.is_null());
    // SAFETY: `p` is non-null and points to a NUL-terminated string valid until the next call on this thread; it is copied at once.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

#[test]
fn ffi_fetch_returns_status() {
    let url = serve(html_response(
        "200 OK",
        "<html><body><h1>hello smoke</h1></body></html>",
    ));
    let cfg = local_config();
    let res = fetch_ok(cfg, &url);

    let mut status: u16 = 0;
    // SAFETY: `res` is a live result handle; `&raw mut status` is a valid u16 out-pointer.
    assert_eq!(unsafe { mm_result_status(res, &raw mut status) }, MM_OK);
    assert_eq!(status, 200);

    let mut body: *const c_char = ptr::null();
    // SAFETY: `res` is live; `&raw mut body` is a valid out-pointer for a char pointer.
    assert_eq!(unsafe { mm_result_body(res, &raw mut body) }, MM_OK);
    assert!(!body.is_null());
    // SAFETY: `body` is owned by `res`, NUL-terminated, and read before `res` is freed.
    let text = unsafe { CStr::from_ptr(body) }
        .to_string_lossy()
        .into_owned();
    assert!(text.contains("hello smoke"), "body was {text:?}");

    let mut kind: *const c_char = ptr::null();
    // SAFETY: `res` is live; `&raw mut kind` is a valid out-pointer.
    assert_eq!(unsafe { mm_result_kind(res, &raw mut kind) }, MM_OK);
    assert!(!kind.is_null());

    // SAFETY: each handle is freed exactly once, after its borrowed strings were read.
    unsafe {
        mm_result_free(res);
        mm_config_free(cfg);
    }
}

#[test]
fn ffi_fetch_reports_non_200_status() {
    let url = serve(html_response("404 Not Found", "<p>missing</p>"));
    let cfg = local_config();
    let res = fetch_ok(cfg, &url);
    let mut status: u16 = 0;
    // SAFETY: `res` is live; `&raw mut status` is a valid out-pointer.
    assert_eq!(unsafe { mm_result_status(res, &raw mut status) }, MM_OK);
    assert_eq!(status, 404);
    // SAFETY: each handle is freed once.
    unsafe {
        mm_result_free(res);
        mm_config_free(cfg);
    }
}

#[test]
fn null_pointers_are_error_codes() {
    let key = cstr("max_redirects");
    // SAFETY: every null argument is checked by the library; the key is valid.
    unsafe {
        assert_eq!(mm_config_new(ptr::null_mut()), MM_ERR_NULL_POINTER);
        assert_eq!(
            mm_config_set_u64(ptr::null_mut(), key.as_ptr(), 1),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_config_set_str(ptr::null_mut(), key.as_ptr(), key.as_ptr()),
            MM_ERR_NULL_POINTER
        );
        let cfg = local_config();
        assert_eq!(mm_config_set_u64(cfg, ptr::null(), 1), MM_ERR_NULL_POINTER);
        let mut res: *mut MmResult = ptr::null_mut();
        assert_eq!(
            mm_fetch(ptr::null(), key.as_ptr(), &raw mut res),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_fetch(cfg, ptr::null(), &raw mut res),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_fetch(cfg, key.as_ptr(), ptr::null_mut()),
            MM_ERR_NULL_POINTER
        );
        let mut status: u16 = 0;
        assert_eq!(
            mm_result_status(ptr::null(), &raw mut status),
            MM_ERR_NULL_POINTER
        );
        let mut body: *const c_char = ptr::null();
        assert_eq!(
            mm_result_body(ptr::null(), &raw mut body),
            MM_ERR_NULL_POINTER
        );
        let mut ex: *mut MmExtracted = ptr::null_mut();
        assert_eq!(
            mm_extract_json(ptr::null(), key.as_ptr(), key.as_ptr(), &raw mut ex),
            MM_ERR_NULL_POINTER
        );
        mm_config_free(cfg);
    }
}

#[test]
fn invalid_utf8_is_error_code() {
    let cfg = local_config();
    let bad: &[u8] = &[0xff, 0xfe, 0x00];
    // SAFETY: `bad` is NUL-terminated (the trailing 0 byte); `cfg` is live.
    unsafe {
        assert_eq!(
            mm_config_set_str(cfg, bad.as_ptr().cast(), c"user_agent".as_ptr()),
            MM_ERR_INVALID_UTF8
        );
        assert_eq!(
            mm_config_set_u64(cfg, bad.as_ptr().cast(), 1),
            MM_ERR_INVALID_UTF8
        );
        let mut ex: *mut MmExtracted = ptr::null_mut();
        assert_eq!(
            mm_extract_json(
                c"{}".as_ptr(),
                c"http://example.test/".as_ptr(),
                bad.as_ptr().cast(),
                &raw mut ex
            ),
            MM_ERR_INVALID_UTF8
        );
        mm_config_free(cfg);
    }
}

#[test]
fn unknown_key_and_bad_values_are_error_codes() {
    let cfg = local_config();
    // SAFETY: `cfg` is live; all keys and values are NUL-terminated.
    unsafe {
        assert_eq!(
            mm_config_set_u64(cfg, c"no_such_key".as_ptr(), 1),
            MM_ERR_UNKNOWN_KEY
        );
        assert_eq!(
            mm_config_set_bool(cfg, c"max_redirects".as_ptr(), true),
            MM_ERR_UNKNOWN_KEY
        );
        // Out of range for the field (u8), refused at set time.
        assert_eq!(
            mm_config_set_u64(cfg, c"max_redirects".as_ptr(), 300),
            MM_ERR_CONFIG
        );
        // Range rules that need the whole config are checked at fetch time.
        assert_eq!(
            mm_config_set_str(cfg, c"user_agent".as_ptr(), c"bad\x01agent".as_ptr()),
            MM_OK
        );
        mm_config_free(cfg);
    }
}

#[test]
fn invalid_config_fails_fetch_with_config_code() {
    let url = serve(html_response("200 OK", "<p>x</p>"));
    let cfg = local_config();
    // SAFETY: `cfg` is live; the value is NUL-terminated; control characters are rejected by core.
    unsafe {
        assert_eq!(
            mm_config_set_str(cfg, c"user_agent".as_ptr(), c"bad\x01agent".as_ptr()),
            MM_OK
        );
    }
    let url_c = cstr(&url);
    let mut res: *mut MmResult = ptr::null_mut();
    // SAFETY: `cfg` is live; `url_c` is NUL-terminated; `res` is a valid out-pointer.
    let rc = unsafe { mm_fetch(cfg, url_c.as_ptr(), &raw mut res) };
    assert_eq!(rc, MM_ERR_CONFIG);
    assert_eq!(mm_error_code_now(), MM_ERR_CONFIG);
    assert!(res.is_null());
    assert!(
        last_error().contains("user_agent"),
        "message: {}",
        last_error()
    );
    // SAFETY: `cfg` is freed once.
    unsafe { mm_config_free(cfg) };
}

fn mm_error_code_now() -> c_int {
    // SAFETY: takes no arguments and reads thread-local state only.
    unsafe { mm_error_code() }
}

#[test]
fn invalid_url_is_error_code_without_echoing_userinfo() {
    let cfg = local_config();
    let url = cstr("http://user:hunter2@[not-a-host/");
    let mut res: *mut MmResult = ptr::null_mut();
    // SAFETY: `cfg` is live; `url` is NUL-terminated; `res` is a valid out-pointer.
    let rc = unsafe { mm_fetch(cfg, url.as_ptr(), &raw mut res) };
    assert_eq!(rc, MM_ERR_INVALID_URL);
    let msg = last_error();
    assert!(!msg.is_empty());
    assert!(!msg.contains("hunter2"), "credential leaked: {msg}");
    assert!(!msg.contains("user:"), "userinfo leaked: {msg}");
    // SAFETY: `cfg` is freed once.
    unsafe { mm_config_free(cfg) };
}

#[test]
fn body_with_nul_byte_is_error_code_not_truncated() {
    let mut raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nab".to_vec();
    raw.extend_from_slice(b"\0cd");
    let url = serve(raw);
    let cfg = local_config();
    let res = fetch_ok(cfg, &url);
    let mut body: *const c_char = ptr::null();
    // SAFETY: `res` is live; `&raw mut body` is a valid out-pointer.
    let rc = unsafe { mm_result_body(res, &raw mut body) };
    assert_eq!(rc, MM_ERR_NUL_IN_DATA);
    assert!(body.is_null());
    // SAFETY: each handle is freed once.
    unsafe {
        mm_result_free(res);
        mm_config_free(cfg);
    }
}

#[test]
fn extract_json_returns_fields() {
    let schema = r#"{"name":"t","fields":{"title":{"css":"h1","type":"str","required":true}}}"#;
    let html = "<html><body><h1>Placeholder title</h1></body></html>";
    let schema_c = cstr(schema);
    let url_c = cstr("https://example.test/a");
    let html_c = cstr(html);
    let mut ex: *mut MmExtracted = ptr::null_mut();
    // SAFETY: all strings are NUL-terminated and live; `ex` is a valid out-pointer.
    let rc = unsafe {
        mm_extract_json(
            schema_c.as_ptr(),
            url_c.as_ptr(),
            html_c.as_ptr(),
            &raw mut ex,
        )
    };
    assert_eq!(rc, MM_OK, "extract failed: {}", last_error());
    let mut json: *const c_char = ptr::null();
    // SAFETY: `ex` is live; `&raw mut json` is a valid out-pointer.
    assert_eq!(unsafe { mm_extracted_json(ex, &raw mut json) }, MM_OK);
    // SAFETY: `json` is owned by `ex`, NUL-terminated, and read before `ex` is freed.
    let text = unsafe { CStr::from_ptr(json) }
        .to_string_lossy()
        .into_owned();
    let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(value["fields"]["title"], "Placeholder title");
    // SAFETY: `ex` is freed once.
    unsafe { mm_extracted_free(ex) };
}

#[test]
fn free_functions_accept_null() {
    // SAFETY: free functions accept null by contract.
    unsafe {
        mm_config_free(ptr::null_mut());
        mm_result_free(ptr::null_mut());
        mm_extracted_free(ptr::null_mut());
    }
}

#[test]
fn last_error_is_per_thread() {
    let cfg = local_config();
    // SAFETY: `cfg` is live; the key is NUL-terminated.
    let rc = unsafe { mm_config_set_u64(cfg, c"no_such_key".as_ptr(), 1) };
    assert_eq!(rc, MM_ERR_UNKNOWN_KEY);
    let other = thread::spawn(last_error).join().expect("thread");
    assert!(other.is_empty(), "other thread saw {other:?}");
    assert!(!last_error().is_empty());
    // SAFETY: `cfg` is freed once.
    unsafe { mm_config_free(cfg) };
}

#[test]
fn unknown_key_does_not_echo_the_key() {
    // A swapped argument puts a value where a key belongs. The value may hold
    // a proxy password, so the error must not repeat it.
    let cfg = local_config();
    let secret_key = cstr("http://user:hunter2@proxy.example:8080");
    // SAFETY: `cfg` is live; `secret_key` is NUL-terminated.
    let rc = unsafe { mm_config_set_u64(cfg, secret_key.as_ptr(), 1) };
    assert_eq!(rc, MM_ERR_UNKNOWN_KEY);
    let msg = last_error();
    assert!(!msg.is_empty());
    assert!(!msg.contains("hunter2"), "key echoed into error: {msg}");
    assert!(
        !msg.contains("proxy.example"),
        "key echoed into error: {msg}"
    );
    // SAFETY: `cfg` is freed once.
    unsafe { mm_config_free(cfg) };
}

/// Reads a `const char*` accessor of a live result. NULL is `None`.
fn text_of(
    res: *const MmResult,
    read: unsafe extern "C" fn(*const MmResult, *mut *const c_char) -> c_int,
) -> Option<String> {
    let mut out: *const c_char = ptr::null();
    // SAFETY: `res` is a live result handle; `&raw mut out` is a valid out-pointer.
    assert_eq!(unsafe { read(res, &raw mut out) }, MM_OK);
    // SAFETY: a non-null answer is NUL-terminated and owned by `res`.
    (!out.is_null()).then(|| {
        unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned()
    })
}

fn retry_after_of(res: *const MmResult) -> i64 {
    let mut secs = 0_i64;
    // SAFETY: `res` is live; `&raw mut secs` is a valid out-pointer.
    assert_eq!(unsafe { mm_result_retry_after(res, &raw mut secs) }, MM_OK);
    secs
}

fn warnings_of(res: *const MmResult) -> Vec<String> {
    let mut count = 0_usize;
    // SAFETY: `res` is live; `&raw mut count` is a valid out-pointer.
    assert_eq!(
        unsafe { mm_result_warning_count(res, &raw mut count) },
        MM_OK
    );
    (0..=count)
        .filter_map(|index| {
            let mut out: *const c_char = ptr::null();
            // SAFETY: `res` is live; `&raw mut out` is a valid out-pointer.
            assert_eq!(
                unsafe { mm_result_warning(res, index, &raw mut out) },
                MM_OK
            );
            assert_eq!(out.is_null(), index == count);
            // SAFETY: a non-null answer is NUL-terminated and owned by `res`.
            (!out.is_null()).then(|| {
                unsafe { CStr::from_ptr(out) }
                    .to_string_lossy()
                    .into_owned()
            })
        })
        .collect()
}

#[test]
fn a_page_reports_its_plan_final_url_and_warnings() {
    let url = serve(html_response("200 OK", "<h1>x</h1>"));
    let cfg = local_config();
    let res = fetch_ok(cfg, &url);
    assert!(text_of(res, mm_result_plan).is_some());
    assert_eq!(text_of(res, mm_result_stop_reason), None);
    assert_eq!(retry_after_of(res), -1);
    assert_eq!(text_of(res, mm_result_final_url), Some(url));
    assert!(warnings_of(res).iter().any(|w| w.contains("robots")));
    // SAFETY: each handle is freed once.
    unsafe {
        mm_result_free(res);
        mm_config_free(cfg);
    }
}

#[test]
fn a_stop_reports_its_reason_and_retry_after() {
    let url = serve(
        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_vec(),
    );
    let cfg = local_config();
    let res = fetch_ok(cfg, &url);
    assert_eq!(text_of(res, mm_result_plan).as_deref(), Some("stop"));
    assert_eq!(
        text_of(res, mm_result_stop_reason).as_deref(),
        Some("rate_limited")
    );
    assert_eq!(retry_after_of(res), 7);
    // SAFETY: each handle is freed once.
    unsafe {
        mm_result_free(res);
        mm_config_free(cfg);
    }
}

#[test]
fn result_accessors_reject_null() {
    let mut text: *const c_char = ptr::null();
    let mut secs = 0_i64;
    let mut count = 0_usize;
    // SAFETY: every null argument is checked by the library.
    unsafe {
        for read in [mm_result_plan, mm_result_stop_reason, mm_result_final_url] {
            assert_eq!(read(ptr::null(), &raw mut text), MM_ERR_NULL_POINTER);
        }
        assert_eq!(
            mm_result_retry_after(ptr::null(), &raw mut secs),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_result_warning_count(ptr::null(), &raw mut count),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_result_warning(ptr::null(), 0, &raw mut text),
            MM_ERR_NULL_POINTER
        );
    }
    let url = serve(html_response("200 OK", "<p>x</p>"));
    let cfg = local_config();
    let res = fetch_ok(cfg, &url);
    // SAFETY: `res` is live; the null out-pointers are checked by the library.
    unsafe {
        assert_eq!(mm_result_plan(res, ptr::null_mut()), MM_ERR_NULL_POINTER);
        assert_eq!(
            mm_result_retry_after(res, ptr::null_mut()),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_result_warning_count(res, ptr::null_mut()),
            MM_ERR_NULL_POINTER
        );
        assert_eq!(
            mm_result_warning(res, 0, ptr::null_mut()),
            MM_ERR_NULL_POINTER
        );
        mm_result_free(res);
        mm_config_free(cfg);
    }
}

fn extract_url(url: &str) -> (c_int, String) {
    let schema = cstr(r#"{"name":"t","fields":{"link":{"css":"a::attr(href)","type":"url"}}}"#);
    let url = cstr(url);
    let html = cstr("<a href='/z'>x</a>");
    let mut ex: *mut MmExtracted = ptr::null_mut();
    // SAFETY: all strings are NUL-terminated and live; `ex` is a valid out-pointer.
    let rc = unsafe { mm_extract_json(schema.as_ptr(), url.as_ptr(), html.as_ptr(), &raw mut ex) };
    let mut text = String::new();
    if rc == MM_OK {
        let mut json: *const c_char = ptr::null();
        // SAFETY: `ex` is live; `&raw mut json` is a valid out-pointer.
        assert_eq!(unsafe { mm_extracted_json(ex, &raw mut json) }, MM_OK);
        // SAFETY: `json` is owned by `ex` and copied before `ex` is freed.
        text = unsafe { CStr::from_ptr(json) }
            .to_string_lossy()
            .into_owned();
    }
    // SAFETY: `ex` is NULL or freed exactly once.
    unsafe { mm_extracted_free(ex) };
    (rc, text)
}

#[test]
fn extract_json_strips_userinfo() {
    let (rc, json) = extract_url("http://user:s3cret@h.test/p");
    assert_eq!(rc, MM_OK, "{}", last_error());
    assert!(
        !json.contains("s3cret") && !json.contains("user@"),
        "{json}"
    );
    assert!(json.contains("http://h.test/z"), "{json}");
}

#[test]
fn extract_json_requires_http_or_https() {
    for url in ["file:///etc/passwd", "ftp://user:s3cret@h.test/p"] {
        assert_eq!(extract_url(url).0, MM_ERR_INVALID_URL, "{url}");
        assert!(!last_error().contains("s3cret"));
    }
}
