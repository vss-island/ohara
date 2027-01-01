//! Cargo build script for ohara-embed.
//!
//! Sole purpose: link clang's compiler-rt on macOS. The ONNX Runtime
//! prebuilt for macOS contains CoreML objects whatever features ohara is
//! built with, and their Objective-C `@available(...)` checks call
//! `__isPlatformVersionAtLeast` from `libclang_rt.osx.a`. Without an
//! explicit link, release builds fail with "Undefined symbols:
//! ___isPlatformVersionAtLeast".
//!
//! This only affects linking. Whether the CoreML execution provider is
//! used is decided by the `coreml` feature; `ort-sys` links the Apple
//! frameworks itself.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    // Ask the active toolchain where its runtime lives; the path changes
    // with every Xcode / Command Line Tools version.
    let Some(clang) = command_stdout("xcrun", &["--find", "clang"]) else {
        return;
    };
    let Some(resource_dir) = command_stdout(&clang, &["--print-resource-dir"]) else {
        return;
    };
    println!("cargo:rustc-link-search=native={resource_dir}/lib/darwin");
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!stdout.is_empty()).then_some(stdout)
}
