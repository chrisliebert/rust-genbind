// Copyright (C) 2017 Chris Liebert

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=lib.rs");
    // Raw mode: LuaJIT's ffi.cdef can't parse preprocessor directives
    // (include guard, #include, extern "C" wrapper).
    genbind::write_c_header_with_options(
        Path::new("lib.rs"),
        Path::new("example.h"),
        &genbind::HeaderOptions::new().raw(true),
    );
}
