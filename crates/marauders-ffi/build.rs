//! Sets the shared library's install name (macOS) or soname (Linux), so a
//! program that links it records a name the loader can resolve at run time.

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arg = match target_os.as_str() {
        "macos" => Some("-Wl,-install_name,@rpath/libmarauders_ffi.dylib"),
        "linux" => Some("-Wl,-soname,libmarauders_ffi.so"),
        _ => None,
    };
    if let Some(arg) = arg {
        println!("cargo:rustc-cdylib-link-arg={arg}");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
