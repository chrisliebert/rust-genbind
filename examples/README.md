# Examples

- `library` (`examplelib`): A small Rust library built as `cdylib` + `staticlib` + `rlib` whose [build.rs](library/build.rs) writes a raw-mode `example.h` (declarations only, for LuaJIT's `ffi.cdef`) from [lib.rs](library/lib.rs). Run `cargo build` and `cargo test` inside `examples/library`, or `luajit example_luajitffi.lua` if you have LuaJIT installed.
- `cmake_C_example`: Builds `examplelib` as a static library, generates a default (guarded, `extern "C"`-wrapped) `example.h`, compiles [example.c](cmake_C_example/example.c) and [test.c](cmake_C_example/test.c) with CMake (3.16+), and runs the Rust FFI tests alongside the compiled `c_test` binary. Run `cargo test` inside `examples/cmake_C_example`.
