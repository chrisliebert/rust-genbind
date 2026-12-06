// Copyright (C) 2017 Chris Liebert

// Do not append to this file, additional test declarations can be added to test_module.rs
// which is compiled before running to tests to ensure no errors exist

#[unsafe(no_mangle)]
pub extern "C" fn simple() {}

// mangled() should not show up since it is not marked with #[no_mangle]
pub extern "C" fn mangled() {}

// rust_abi_no_mangle() should not show up: it has #[no_mangle] but uses the Rust ABI,
// which C can't call.
#[no_mangle]
pub fn rust_abi_no_mangle() {}

mod test_module;
