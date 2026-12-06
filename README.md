# rust-genbind

`genbind` parses a Rust crate starting from its root file (following `mod` declarations into submodules) and writes C header declarations for any `#[repr(C)]` types and `#[unsafe(no_mangle)]` / `#[no_mangle]` `extern "C"` functions it finds.

It parses syntax with `syn` rather than running `rustc` or expanding macros. By default the header is self-contained for C and C++: it has an include guard, the standard `#include`s its declarations need, and an `extern "C"` block. Raw mode (`--raw`, or `HeaderOptions::new().raw(true)`) emits only the declarations, with no preprocessor lines, so the output can go straight to LuaJIT's `ffi.cdef` or Python's `cffi`.

## How to use it

You'll need Rust 1.85 or newer (2024 edition).

In your library's `Cargo.toml`, set `crate-type` to build a C-compatible library and add `genbind` as a build dependency:

```toml
[lib]
crate-type = ["cdylib", "staticlib", "rlib"]

[build-dependencies]
genbind = { path = "path/to/rust-genbind" }
```

Then call it from `build.rs`:

```rust
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=src/lib.rs");
    genbind::write_c_header(Path::new("src/lib.rs"), Path::new("bindings.h"));
}
```

If you want a `Result` instead of panicking on bad input, use `genbind::try_write_c_header` or `genbind::try_get_c_declarations`. For raw output, use `genbind::write_c_header_with_options` / `try_write_c_header_with_options` with `&genbind::HeaderOptions::new().raw(true)`.

You can also run it directly as a CLI tool:

```sh
cargo run -- path/to/lib.rs path/to/output.h        # guarded C/C++ header
cargo run -- --raw path/to/lib.rs path/to/output.h  # declarations only (LuaJIT / cffi)
```

`genbind` refuses to write the header over the input file or any module file it parsed (including through a symlink or, on Unix, a hard link), and exits with an error without touching it.

## What it outputs

Given a file like this:

```rust
use core::ffi::c_char;

#[repr(C)]
pub struct IntVector3 {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

/// # Safety
/// `a` and `b` must be non-null, aligned pointers to `IntVector3`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn add_vectors(a: *const IntVector3, b: *const IntVector3) -> IntVector3 {
    unsafe {
        IntVector3 {
            x: (*a).x + (*b).x,
            y: (*a).y + (*b).y,
            z: (*a).z + (*b).z,
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn print_cstr(msg: *const c_char) { /* ... */ }
```

`genbind` writes (to `bindings.h`):

```c
#ifndef GENBIND_BINDINGS_H
#define GENBIND_BINDINGS_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct IntVector3 { int x; int y; int z; } IntVector3;
extern IntVector3 add_vectors(const IntVector3* a, const IntVector3* b);
extern void print_cstr(const char* msg);

#ifdef __cplusplus
}
#endif

#endif /* GENBIND_BINDINGS_H */
```

The guard macro is `GENBIND_` plus the output file name upper-cased, with anything other than ASCII letters and digits replaced by `_` (`my-lib.h` → `GENBIND_MY_LIB_H`). `#include <stdbool.h>`, `<stddef.h>`, and `<stdint.h>` are added only when the declarations use `bool`, `size_t`/`ptrdiff_t`, or the `<stdint.h>` types (e.g. `uint32_t` for Rust `char`). With `--raw`, only the three declaration lines are written.

Alongside regular `#[repr(C)]` structs, unions, and C-style enums (including integer discriminants), it handles:

- `#[unsafe(no_mangle)]` and `#[no_mangle]` functions with a C-callable ABI (`extern "C"`, `extern "system"`, their `-unwind` variants, `unsafe`, and variadic `...` args). A `#[no_mangle] pub fn` without `extern "C"` uses the Rust ABI, so it's skipped with a warning.
- Nested inline `mod foo { ... }` blocks, external `mod foo;` files, and `#[path = "..."]` attributes (anything under `#[cfg(test)]` is ignored)
- Opaque structs (unit structs or structs containing only `PhantomData` / `[T; 0]` become `typedef struct Foo Foo;`) and self-referential or cyclic pointers (`struct Foo*`)
- Non-generic `type` aliases and integer `const` values used in `[T; N]` array sizes and enum discriminants, including ones brought in with `use`, `crate::`, `super::`, or `self::` paths
- Zero-length arrays with alignment above 1 byte (`[u64; 0]`) are dropped, and their alignment is applied to the next field with `__attribute__((aligned(...)))`, the same GCC/Clang attribute used for `packed`/`align`. For primitive and pointer element types the alignment comes from a helper struct (`typedef struct genbind_align_unsigned_long_long { unsigned long long x; } genbind_align_unsigned_long_long;` + `__alignof__(genbind_align_unsigned_long_long)`), so it matches Rust on every target, including i686 where `u64`/`f64` are 4-byte aligned
- Pointers to crate types without `#[repr(C)]` (`*mut Engine`, `Box<Engine>`) become opaque `typedef struct Engine Engine;` + `Engine*`. A `#[repr(C)]` type that can't be emitted (generic, tuple struct, enum with fields, or a field that can't be emitted) is declared opaque the same way, with a warning

## Type mapping

`c_*` types work from `core::ffi`, `std::ffi`, `std::os::raw`, `libc`, or bare names.

| Rust | C |
| --- | --- |
| `()` / `!` | `void` |
| `bool` | `bool` |
| `char` | `uint32_t` (Rust `char` is a 32-bit Unicode scalar value) |
| `c_void` | `void` |
| `c_char`, `c_schar` | `char` |
| `c_uchar`, `u8` | `unsigned char` |
| `i8` | `signed char` |
| `c_short`, `i16` | `short` |
| `c_ushort`, `u16` | `unsigned short` |
| `c_int`, `i32` | `int` |
| `c_uint`, `u32` | `unsigned int` |
| `c_long` / `c_ulong` | `long` / `unsigned long` |
| `c_longlong`, `i64` | `long long` |
| `c_ulonglong`, `u64` | `unsigned long long` |
| `c_float`, `f32` | `float` |
| `c_double`, `f64` | `double` |
| `usize` / `isize` | `size_t` / `ptrdiff_t` |
| `*const T` / `&T` | `const T*` (`T* const*` for pointers to pointers) |
| `*mut T` / `&mut T` / `Box<T>` / `NonNull<T>` | `T*` |
| `Option<Box<T>>` / `Option<NonNull<T>>` / `Option<&T>` | `T*` / `const T*` |
| `[T; N]` | `T name[N]` |
| `extern "C" fn(A) -> R` (or `Option<...>`) | `R (*name)(A)` |
| `extern "C" fn()` / no parameters | `R (*name)(void)` / `R f(void)` |
| pointer to an unknown type | `void*` |

## Caveats

A few things to keep in mind since `genbind` only walks syntax:

- `#[cfg(...)]` attributes other than `#[cfg(test)]` aren't evaluated.
- Generics, enums with fields, and non-opaque tuple structs don't have a direct C equivalent, so they're skipped with a warning on `stderr`. Unrecognized types fall back to `void*` (pointers to unrecognized types are `void*` too, never `void**`).
- `libc::int8_t` through `uint64_t` map to `char`/`short`/`int`/`long` for backwards compatibility with older tests (`long` is 32-bit on Windows), so stick to `i8`..`u64` or `c_*` types in new code.
- Raw-mode headers (and `try_get_c_declarations`) have no `#include` lines, so C code compiled in pre-C23 mode needs `<stdbool.h>` for `bool`, `<stddef.h>` for `size_t` / `ptrdiff_t`, and `<stdint.h>` for `uint32_t` (Rust `char`) and `intptr_t` / `uintptr_t` before including them. Default-mode headers include what they need.

## Examples and tests

Run `cargo test` in the repo root to run the unit tests, doc tests, CLI tests, and a C compile check via `cc`.

There are also two example crates under [examples/](examples/README.md): a small Rust library with a LuaJIT FFI script (`examples/library`) and a CMake C project that links against it (`examples/cmake_C_example`).

## SWIG and LuaJIT

With a `.h` file generated, you can feed it to SWIG to target Python or other languages. Create `mywrapper.i`:

```swig
#ifndef _MYWRAPPER_I_
#define _MYWRAPPER_I_

#ifdef SWIG

 %module mywrapperlibrary

 %{
  #include "mywrapper.i"
  #include <stdbool.h>
  #include <stddef.h>
  #include <stdint.h>
  #include "mywrapper.h"
 %}

 %include "mywrapper.h"

#endif /* SWIG */

#endif /* _MYWRAPPER_I_ */
```

Then run e.g. `swig -python mywrapper.i` (see https://www.swig.org/tutorial.html).

SWIG understands the default (guarded) header: it skips the `#include`s and handles the `__cplusplus` block.

Building as `"cdylib"` also lets you load the library from LuaJIT with `ffi.load` and `ffi.cdef` — generate the header with `--raw` (`ffi.cdef` can't parse preprocessor lines) and pass `ffi.load` the full library file name (`target/debug/libexamplelib.so`, `.dylib`, or `examplelib.dll`). See [examples/library/example_luajitffi.lua](examples/library/example_luajitffi.lua). If you return heap-allocated `#[repr(C)]` structs via `Box`, expose a matching free function on the Rust side instead of letting C/Lua `free()` Rust-allocated memory.

## License

MIT — see [LICENSE](LICENSE).
