// Copyright (C) 2017 Chris Liebert

use std::env;
use std::path::Path;
use std::process;

fn print_usage(program: &str) {
    eprintln!("Usage: {program} <input_source>.rs <output_header>.h");
    eprintln!("       {program} [--help | --version]");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let program = args.first().map(String::as_str).unwrap_or("genbind");

    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!(
            "{} {} - {}",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_DESCRIPTION")
        );
        print_usage(program);
        return;
    }

    if args.iter().any(|arg| arg == "-V" || arg == "--version") {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return;
    }

    if args.len() != 3 {
        print_usage(program);
        process::exit(1);
    }

    let input_file = &args[1];
    let output_file = &args[2];

    println!("Reading source from {input_file}");
    if let Err(err) = genbind::try_write_c_header(Path::new(input_file), Path::new(output_file)) {
        eprintln!("Error: {err}");
        process::exit(1);
    }
    println!("Wrote {output_file}");
}
