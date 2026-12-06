// Copyright (C) 2017 Chris Liebert

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn build_example_staticlib(out_dir: &Path) -> PathBuf {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let target_dir = out_dir.join("examplelib-target");

    let mut cmd = Command::new(cargo);
    cmd.args([
        "rustc",
        "--manifest-path",
        "../library/Cargo.toml",
        "--lib",
        "--crate-type",
        "staticlib",
        "--target-dir",
    ])
    .arg(&target_dir);

    if profile == "release" {
        cmd.arg("--release");
    }

    if let Ok(target) = env::var("TARGET") {
        cmd.args(["--target", &target]);
        let status = cmd
            .status()
            .expect("Failed to invoke cargo to build examplelib staticlib");
        assert!(status.success(), "Building examplelib staticlib failed");
        return target_dir.join(target).join(profile);
    }

    let status = cmd
        .status()
        .expect("Failed to invoke cargo to build examplelib staticlib");
    assert!(status.success(), "Building examplelib staticlib failed");
    target_dir.join(profile)
}

fn query_native_static_libs(out_dir: &Path) -> Vec<String> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let probe_rs = out_dir.join("native_libs_probe.rs");
    let probe_lib = out_dir.join("native_libs_probe.a");
    fs::write(&probe_rs, "").expect("Failed to write native-static-libs probe file");

    let mut cmd = Command::new(rustc);
    cmd.args(["--crate-type", "staticlib", "--print=native-static-libs"])
        .arg(&probe_rs)
        .arg("-o")
        .arg(&probe_lib);

    if let Ok(target) = env::var("TARGET") {
        cmd.args(["--target", &target]);
    }

    let output = cmd
        .output()
        .expect("Failed to invoke rustc for native-static-libs");
    let _ = fs::remove_file(&probe_rs);
    let _ = fs::remove_file(&probe_lib);

    assert!(
        output.status.success(),
        "rustc --print=native-static-libs failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut libs = Vec::new();
    for line in stderr.lines() {
        if let Some((_, rest)) = line.split_once("native-static-libs:") {
            let mut tokens = rest.split_whitespace();
            while let Some(tok) = tokens.next() {
                if tok.starts_with('/') {
                    // Skip MSVC linker directives such as `/defaultlib:msvcrt`.
                    continue;
                }
                if tok == "-framework" {
                    if let Some(fw) = tokens.next() {
                        libs.push(format!("-framework {fw}"));
                    }
                    continue;
                }
                let cleaned = tok.strip_prefix("-l").unwrap_or(tok);
                if !cleaned.is_empty() {
                    libs.push(cleaned.to_string());
                }
            }
        }
    }
    libs
}

fn main() {
    println!("cargo:rerun-if-changed=../library/lib.rs");
    println!("cargo:rerun-if-changed=../library/Cargo.toml");
    println!("cargo:rerun-if-changed=CMakeLists.txt");
    println!("cargo:rerun-if-changed=example.c");
    println!("cargo:rerun-if-changed=test.c");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let lib_dir = build_example_staticlib(&out_dir);
    let native_libs = query_native_static_libs(&out_dir);

    let header_path = out_dir.join("example.h");
    genbind::write_c_header(Path::new("../library/lib.rs"), &header_path);

    let mut cfg = cmake::Config::new(".");
    cfg.define("EXAMPLE_INCLUDE_DIR", &out_dir)
        .define("EXAMPLE_LIB_DIR", &lib_dir);
    if !native_libs.is_empty() {
        cfg.define("RUST_NATIVE_LIBS", native_libs.join(";"));
    }
    let dst = cfg.build();

    println!("cargo:rustc-link-search=native={}", dst.display());
}
