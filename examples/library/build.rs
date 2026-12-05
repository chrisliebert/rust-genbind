// Copyright (C) 2017 Chris Liebert

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=lib.rs");
    genbind::write_c_header(Path::new("lib.rs"), Path::new("example.h"));
}
