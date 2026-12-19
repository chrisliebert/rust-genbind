// Copyright (C) 2017 Chris Liebert

use std::env;
use std::path::Path;
use std::process;

fn print_usage(program: &str) {
    eprintln!(
        "Usage: {program} [--raw | [--guard <NAME> | --pragma-once] [--include-std]] [--exported-only] [--features <LIST>] [--cfg <SPEC>] <input_source>.rs <output_header>.h"
    );
    eprintln!("       {program} [--help | --version]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --raw              Emit only the declarations: no include guard, no #include");
    eprintln!("                     lines, no extern \"C\" wrapper (for LuaJIT ffi.cdef / cffi)");
    eprintln!("  --guard <NAME>     Use a custom #ifndef/#define include guard macro name");
    eprintln!("  --pragma-once      Use #pragma once instead of an #ifndef include guard");
    eprintln!("  --include-std      Always include <stdbool.h>, <stddef.h>, and <stdint.h>");
    eprintln!("  --exported-only    Only emit types transitively referenced by exported functions");
    eprintln!(
        "  --features <LIST>  Comma-separated Cargo features enabled for #[cfg(feature = ...)]"
    );
    eprintln!("                     (repeatable; unset features default to false)");
    eprintln!("  --cfg <SPEC>       Enable a #[cfg(...)] flag: NAME or NAME=VALUE (repeatable)");
    eprintln!("  -h, --help         Print this help");
    eprintln!("  -V, --version      Print the version");
}

fn is_valid_guard_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {
            chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
        }
        _ => false,
    }
}

fn push_features(features: &mut Vec<String>, csv: &str) {
    for part in csv.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            features.push(trimmed.to_string());
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let program = args.first().map(String::as_str).unwrap_or("genbind");

    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "-h" || arg == "--help")
    {
        println!(
            "{} {} - {}",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_DESCRIPTION")
        );
        print_usage(program);
        return;
    }

    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "-V" || arg == "--version")
    {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return;
    }

    let mut raw = false;
    let mut guard: Option<String> = None;
    let mut pragma_once = false;
    let mut include_std = false;
    let mut exported_only = false;
    let mut features: Vec<String> = Vec::new();
    let mut cfgs: Vec<String> = Vec::new();
    let mut positional = Vec::new();

    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--raw" {
            raw = true;
        } else if arg == "--pragma-once" {
            pragma_once = true;
        } else if arg == "--include-std" {
            include_std = true;
        } else if arg == "--exported-only" {
            exported_only = true;
        } else if arg == "--features" {
            i += 1;
            let Some(list) = args.get(i) else {
                eprintln!("Error: --features requires a comma-separated feature list");
                print_usage(program);
                process::exit(1);
            };
            push_features(&mut features, list);
        } else if let Some(list) = arg.strip_prefix("--features=") {
            push_features(&mut features, list);
        } else if arg == "--cfg" {
            i += 1;
            let Some(spec) = args.get(i) else {
                eprintln!("Error: --cfg requires a NAME or NAME=VALUE spec");
                print_usage(program);
                process::exit(1);
            };
            if spec.trim().is_empty() {
                eprintln!("Error: invalid empty --cfg spec");
                process::exit(1);
            }
            cfgs.push(spec.clone());
        } else if let Some(spec) = arg.strip_prefix("--cfg=") {
            if spec.trim().is_empty() {
                eprintln!("Error: invalid empty --cfg spec");
                process::exit(1);
            }
            cfgs.push(spec.to_string());
        } else if arg == "--guard" {
            i += 1;
            let Some(name) = args.get(i) else {
                eprintln!("Error: --guard requires a macro name");
                print_usage(program);
                process::exit(1);
            };
            if !is_valid_guard_name(name) {
                eprintln!("Error: invalid include guard name {name:?}");
                process::exit(1);
            }
            guard = Some(name.clone());
        } else if let Some(name) = arg.strip_prefix("--guard=") {
            if !is_valid_guard_name(name) {
                eprintln!("Error: invalid include guard name {name:?}");
                process::exit(1);
            }
            guard = Some(name.to_string());
        } else if arg.starts_with('-') && arg.len() > 1 {
            eprintln!("Error: unknown option {arg}");
            print_usage(program);
            process::exit(1);
        } else {
            positional.push(arg);
        }
        i += 1;
    }

    if raw && (guard.is_some() || pragma_once || include_std) {
        eprintln!("Error: --raw cannot be combined with --guard, --pragma-once, or --include-std");
        print_usage(program);
        process::exit(1);
    }

    if guard.is_some() && pragma_once {
        eprintln!("Error: --guard and --pragma-once cannot be combined");
        print_usage(program);
        process::exit(1);
    }

    if positional.len() != 2 {
        print_usage(program);
        process::exit(1);
    }

    let input_file = positional[0];
    let output_file = positional[1];

    println!("Reading source from {input_file}");
    let mut options = genbind::HeaderOptions::new()
        .raw(raw)
        .pragma_once(pragma_once)
        .include_std(include_std)
        .exported_only(exported_only)
        .features(features)
        .cfgs(cfgs);
    if let Some(name) = guard {
        options = options.guard(name);
    }
    if let Err(err) = genbind::try_write_c_header_with_options(
        Path::new(input_file),
        Path::new(output_file),
        &options,
    ) {
        eprintln!("Error: {err}");
        process::exit(1);
    }
    println!("Wrote {output_file}");
}
