// Copyright (C) 2017 Chris Liebert

use std::env;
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

fn main() {
    println!("cargo:rerun-if-changed=../library/lib.rs");
    println!("cargo:rerun-if-changed=../library/Cargo.toml");
    println!("cargo:rerun-if-changed=CMakeLists.txt");
    println!("cargo:rerun-if-changed=example.c");
    println!("cargo:rerun-if-changed=test.c");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let lib_dir = build_example_staticlib(&out_dir);

    let header_path = out_dir.join("example.h");
    genbind::write_c_header(Path::new("../library/lib.rs"), &header_path);

    let dst = cmake::Config::new(".")
        .define("EXAMPLE_INCLUDE_DIR", &out_dir)
        .define("EXAMPLE_LIB_DIR", &lib_dir)
        .build();

    println!("cargo:rustc-link-search=native={}", dst.display());
}
