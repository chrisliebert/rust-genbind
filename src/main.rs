// Copyright (C) 2017 Chris Liebert

use std::env;
use std::path::Path;
use std::process;

fn print_usage(program: &str) {
    eprintln!("Usage: {program} [--raw] <input_source>.rs <output_header>.h");
    eprintln!("       {program} [--help | --version]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --raw          Emit only the declarations: no include guard, no #include");
    eprintln!("                 lines, no extern \"C\" wrapper (for LuaJIT ffi.cdef / cffi)");
    eprintln!("  -h, --help     Print this help");
    eprintln!("  -V, --version  Print the version");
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
    let mut positional = Vec::new();
    for arg in args.iter().skip(1) {
        if arg == "--raw" {
            raw = true;
        } else if arg.starts_with('-') && arg.len() > 1 {
            eprintln!("Error: unknown option {arg}");
            print_usage(program);
            process::exit(1);
        } else {
            positional.push(arg);
        }
    }

    if positional.len() != 2 {
        print_usage(program);
        process::exit(1);
    }

    let input_file = positional[0];
    let output_file = positional[1];

    println!("Reading source from {input_file}");
    let options = genbind::HeaderOptions::new().raw(raw);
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
