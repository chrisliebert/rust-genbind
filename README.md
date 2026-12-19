# genbind

Generate C header declarations from Rust `#[repr(C)]` types and `#[no_mangle]` functions.

## When to use it

`genbind` walks syntax with `syn`. It does not run `rustc` or expand macros, and it does not need a compiled crate. That makes it a good fit when your FFI is handwritten `#[repr(C)]` types and `#[no_mangle]` `extern "C"` functions, and you want either a self-contained C/C++ header or raw declarations for LuaJIT or Python's `cffi`.

## Install

Rust 1.85 or later (2024 edition).

```sh
cargo install genbind
```

Or as a build dependency:

```toml
[lib]
crate-type = ["cdylib", "staticlib", "rlib"]

[build-dependencies]
genbind = "0.2"
```

## Quick start

Given `lib.rs`:

```rust,ignore
#[repr(C)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[unsafe(no_mangle)]
pub extern "C" fn add_points(a: Point, b: Point) -> Point {
    Point { x: a.x + b.x, y: a.y + b.y }
}
```

```sh
genbind lib.rs bindings.h
```

writes `bindings.h`:

```c
#ifndef GENBIND_BINDINGS_H
#define GENBIND_BINDINGS_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct Point { int x; int y; } Point;
extern Point add_points(Point a, Point b);

#ifdef __cplusplus
}
#endif

#endif /* GENBIND_BINDINGS_H */
```

`--raw` writes only the two declaration lines (no guard, `#include`s, or `extern "C"` wrapper).

## Command line

```text
Usage: genbind [--raw | [--guard <NAME> | --pragma-once] [--include-std]] [--exported-only] [--features <LIST>] [--cfg <SPEC>] <input_source>.rs <output_header>.h
       genbind [--help | --version]

Options:
  --raw              Emit only the declarations: no include guard, no #include
                     lines, no extern "C" wrapper (for LuaJIT ffi.cdef / cffi)
  --guard <NAME>     Use a custom #ifndef/#define include guard macro name
  --pragma-once      Use #pragma once instead of an #ifndef include guard
  --include-std      Always include <stdbool.h>, <stddef.h>, and <stdint.h>
  --exported-only    Only emit types transitively referenced by exported functions
  --features <LIST>  Comma-separated Cargo features enabled for #[cfg(feature = ...)]
                     (repeatable; unset features default to false)
  --cfg <SPEC>       Enable a #[cfg(...)] flag: NAME or NAME=VALUE (repeatable)
  -h, --help         Print this help
  -V, --version      Print the version
```

Flags may appear in any position (`genbind --raw lib.rs out.h` and `genbind lib.rs out.h --raw` are the same). `--help` prints the crate name, version, and description on stdout and the usage text above on stderr. `--version` prints `genbind 0.2.2` on stdout.

| Exit code | When |
| --- | --- |
| 0 | Success, `--help`, or `--version` |
| 1 | Bad arguments, unknown flag, read/parse/write error, or output would overwrite a source file |

If the output path is the input file or any module file that was parsed (including through a symlink, or a hard link on Unix), `genbind` exits 1, prints `Error: Refusing to write …; choose a different output path`, and writes nothing.

On success it prints `Reading source from …` and `Wrote …` to stdout. Warnings (for example a skipped Rust-ABI function) go to stderr, but the exit code is still 0.

## Library API

`write_c_header` and `try_write_c_header` write a default (guarded) header. `write_c_header_with_options` and `try_write_c_header_with_options` take a `HeaderOptions` (`.raw(true)`, `.guard("MY_HEADER_H")`, `.pragma_once(true)`, `.include_std(true)`, `.exported_only(true)`, `.features(["sqlite"])`, `.cfgs(["target_os=linux"])`). `try_get_c_declarations` / `get_c_declarations` and `try_get_c_declarations_with_options` return the declaration lines without writing a file. `try_get_c_declarations_with_deps`, `try_get_c_declarations_with_options_and_deps`, and `try_write_c_header_with_deps` also return the sorted canonical paths of every parsed source file (including traversed `mod` files) for `cargo:rerun-if-changed=...`. The `write_*` functions panic on error; the `try_*` functions return `Result`.

```rust
use std::fs;
use genbind::HeaderOptions;

let dir = std::env::temp_dir().join("genbind_readme_api");
fs::create_dir_all(&dir).unwrap();
let src = dir.join("lib.rs");
let header = dir.join("bindings.h");
fs::write(
    &src,
    r#"
    #[repr(C)]
    pub struct Point { pub x: i32, pub y: i32 }

    #[unsafe(no_mangle)]
    pub extern "C" fn add_points(a: Point, b: Point) -> Point {
        Point { x: a.x + b.x, y: a.y + b.y }
    }
    "#,
)
.unwrap();

genbind::write_c_header(&src, &header); // default: guard + extern "C"
genbind::write_c_header_with_options(&src, &header, &HeaderOptions::new().raw(true));
assert_eq!(
    fs::read_to_string(&header).unwrap(),
    "typedef struct Point { int x; int y; } Point;\nextern Point add_points(Point a, Point b);\n",
);

let _ = fs::remove_dir_all(&dir);
```

From `build.rs`:

```rust,no_run
use std::path::Path;

fn main() {
    let deps = genbind::try_write_c_header_with_deps(
        Path::new("src/lib.rs"),
        Path::new("bindings.h"),
        &genbind::HeaderOptions::new(),
    )
    .expect("genbind failed");
    for dep in deps {
        println!("cargo:rerun-if-changed={}", dep.display());
    }
}
```

The include guard is `GENBIND_` plus the output file name in uppercase, with every character that is not an ASCII letter or digit replaced by `_` (`my-lib.h` → `GENBIND_MY_LIB_H`). Default headers also `#include` `<stdbool.h>`, `<stddef.h>`, or `<stdint.h>` only when a declaration uses `bool`, `size_t`/`ptrdiff_t`, or a `<stdint.h>` type such as `uint32_t`.

## Type mapping

`c_*` types are recognized from `core::ffi`, `std::ffi`, `std::os::raw`, `libc`, or as bare names.

| Rust | C |
| --- | --- |
| `()` / `!` | `void` |
| `bool` | `bool` |
| `char` | `uint32_t` (a Rust `char` is a 32-bit Unicode scalar value) |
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
| `*const T` / `&T` | `const T*` (`T* const*` for a pointer to a pointer) |
| `*mut T` / `&mut T` / `Box<T>` / `NonNull<T>` | `T*` |
| `Option<Box<T>>` / `Option<NonNull<T>>` / `Option<&T>` | `T*` / `const T*` |
| `[T; N]` | `T name[N]` |
| `extern "C" fn(A) -> R` (or `Option<...>`) | `R (*name)(A)` |
| `extern "C" fn()` / no parameters | `R (*name)(void)` / `R f(void)` |
| pointer to an unknown type | `void*` |

`#[repr(C)]` structs, unions, and C-style enums (including integer discriminants) become `typedef` declarations. Fixed-width enums (`#[repr(u8)]`…`#[repr(i64)]`, `#[repr(usize)]`/`#[repr(isize)]`, and `#[repr(C, <int>)]`) emit a matching `typedef` plus an unnamed `enum` of constants. `#[repr(C, packed)]` and `#[repr(C, align(N))]` use GCC/Clang `__attribute__((packed))` / `aligned(N)`.

Zero-length arrays (`[T; 0]`) are dropped. If `T` has alignment greater than 1, that alignment is applied to the next field (or the whole type) with `__attribute__((aligned(...)))`. For primitives and pointers the alignment comes from a helper such as `typedef struct genbind_align_unsigned_long_long { unsigned long long x; } …` plus `__alignof__(…)`, so it matches Rust on every target, including i686 where `u64`/`f64` are 4-byte aligned.

A pointer to a crate type that is not `#[repr(C)]` becomes an opaque `typedef struct Engine Engine;` plus `Engine*`. A `#[repr(C)]` type that cannot be emitted (generic, tuple struct, enum with fields, or a field that cannot be emitted) is declared opaque the same way, with a warning.

## What is exported

A function is emitted when it has `#[no_mangle]`, `#[unsafe(no_mangle)]`, `#[export_name = "…"]`, or `#[unsafe(export_name = "…")]` and a C-callable ABI: `extern "C"`, `extern "system"`, their `-unwind` variants, or a bare `extern fn` (which defaults to `"C"`). `unsafe` and variadic `...` arguments are allowed. The `pub` keyword is not required.

A `#[no_mangle]` or `#[export_name]` function without a C ABI uses the Rust ABI and is skipped with a warning on stderr. Exported names that are not valid C identifiers are also skipped with a warning. Associated functions in `impl` blocks and `#[no_mangle]` statics are not emitted.

## Modules and `use`

Parsing starts at the file you pass in and follows inline `mod foo { … }` blocks, external `mod foo;` files, and `#[path = "…"]`. Items under `#[cfg(test)]` are ignored.

Non-generic `type` aliases and integer `const` values are resolved when used as `[T; N]` lengths or enum discriminants, including through `use`, `crate::`, `super::`, and `self::`. A local definition beats an explicit import, which beats a glob import.

## Using the header

**C.** Include the default header; it is self-contained (it pulls in `<stdbool.h>`, `<stddef.h>`, or `<stdint.h>` only when needed). A GCC/Clang-compatible compiler is required if the header uses `__attribute__` (`packed`, `align`, or zero-length-array alignment).

```c
#include "bindings.h"
```

With `--raw`, include those standard headers yourself when you use `bool`, `size_t`/`ptrdiff_t`, or `uint32_t` (pre-C23).

**C++.** Include the default header; the `extern "C"` wrapper is already there. You can include it twice (the include guard allows it). Do not use C++ keywords as Rust parameter or field names (`this`, `class`, …): they are copied into the header as-is.

**LuaJIT.** Generate with `--raw` (`ffi.cdef` cannot parse preprocessor lines). Pass `ffi.load` the full library file name (`target/debug/libfoo.so`, `.dylib`, or `foo.dll`); a bare `target/debug/foo` is not enough. See [examples/library/example_luajitffi.lua](https://github.com/chrisliebert/rust-genbind/blob/master/examples/library/example_luajitffi.lua). If you return a heap-allocated value via `Box`, export a matching free function; do not `free()` Rust allocations from Lua.

```lua
local ffi = require("ffi")
ffi.cdef(io.open("bindings.h"):read("*a"))
local lib = ffi.load("target/debug/libexamplelib.so")
```

**Python cffi.** Also use `--raw`. cffi cannot parse `__attribute__` or preprocessor directives, so skip or strip those typedefs (for example `packed` / `aligned` types) before `ffi.cdef`.

**SWIG.** It can read the default header's include guard and `extern "C"` block, but it fails on `__attribute__` lines. Use `--raw` and strip those lines, or avoid `packed` / `align` / zero-length arrays if you need SWIG as-is.

## Examples

The example crates live in the [GitHub repository](https://github.com/chrisliebert/rust-genbind/tree/master/examples) (Cargo does not include them in the crates.io package):

- [examples/library](https://github.com/chrisliebert/rust-genbind/tree/master/examples/library) — a small `cdylib`/`staticlib` with a LuaJIT script (`cargo build` / `cargo test`, or `luajit example_luajitffi.lua`)
- [examples/cmake_C_example](https://github.com/chrisliebert/rust-genbind/tree/master/examples/cmake_C_example) — a CMake C project that links the library (`cargo test` in that directory)

## Known limitations

See also [BACKLOG.md](https://github.com/chrisliebert/rust-genbind/blob/master/BACKLOG.md) for the remaining work on these items.

`genbind` only walks syntax, so the following are out of scope or only partially handled:

- `#[cfg(…)]` platform predicates are not translated to C preprocessor directives. `#[cfg(test)]` items are skipped, `#[cfg(feature = "…")]` is evaluated strictly (unset features are `false`, pass `--features` / `HeaderOptions::features` to enable), and `--cfg` / `HeaderOptions::cfgs` can pin custom or platform flags; unspecified non-feature flags remain kept.
- Macros are not expanded, so macro-generated items do not appear.
- Types from external crates, and unrecognized types (including `u128`), cannot be laid out by value: a `#[repr(C)]` struct or union with an unknown by-value field is emitted as an opaque forward declaration with a warning instead of substituting `void*`. A pointer to an unrecognized type is `void*`, never `void**`.
- `impl` methods and `#[no_mangle]` statics are not emitted.
- `#[repr(transparent)]`, generics, enums with fields, and non-opaque tuple structs are skipped (with a warning when a `#[repr(C)]` type cannot be emitted).
- Two enums that share a variant name produce a C redefinition error.
- Identifiers that are C or C++ keywords are not renamed.
- `libc::int16_t`, `int32_t`, `uint8_t`, `uint16_t`, and `uint32_t` still map to `short`/`int`/`unsigned char`/`unsigned short`/`unsigned int` rather than `<stdint.h>` typedefs (`int8_t` maps to `signed char`, `int64_t` to `long long`, and `uint64_t` to `unsigned long long`).
- `__attribute__` requires a GCC/Clang-compatible C compiler. MSVC will not compile those headers. LuaJIT, cffi, and SWIG need `--raw`, and cffi/SWIG also need `__attribute__` lines stripped.

## License

MIT. See [LICENSE](https://github.com/chrisliebert/rust-genbind/blob/master/LICENSE).
