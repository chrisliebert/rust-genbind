use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("genbind_integ_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn host_triple() -> String {
    let output = Command::new("rustc")
        .arg("-vV")
        .output()
        .expect("rustc -vV failed");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("host: ").map(str::trim))
        .expect("Could not determine rustc host triple")
        .to_string()
}

#[test]
fn cli_flags_and_error_handling() {
    let bin = env!("CARGO_BIN_EXE_genbind");

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("genbind"));

    let short_help = Command::new(bin).arg("-h").output().unwrap();
    assert!(short_help.status.success());

    let version = Command::new(bin).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));

    let short_version = Command::new(bin).arg("-V").output().unwrap();
    assert!(short_version.status.success());
    assert!(String::from_utf8_lossy(&short_version.stdout).contains(env!("CARGO_PKG_VERSION")));

    let no_args = Command::new(bin).output().unwrap();
    assert!(!no_args.status.success());
    assert!(String::from_utf8_lossy(&no_args.stderr).contains("Usage:"));

    let extra_args = Command::new(bin)
        .args(["a.rs", "b.h", "c"])
        .output()
        .unwrap();
    assert!(!extra_args.status.success());
    assert!(String::from_utf8_lossy(&extra_args.stderr).contains("Usage:"));

    let dir = TempDir::new("cli_err");
    let missing = dir.path().join("missing.rs");
    let out = dir.path().join("out.h");
    let missing_res = Command::new(bin).arg(&missing).arg(&out).output().unwrap();
    assert!(!missing_res.status.success());
    let missing_err = String::from_utf8_lossy(&missing_res.stderr);
    assert!(missing_err.contains("Error:"));
    assert!(!out.exists());

    let bad_rs = dir.path().join("bad.rs");
    fs::write(&bad_rs, "pub fn broken(").unwrap();
    let bad_res = Command::new(bin).arg(&bad_rs).arg(&out).output().unwrap();
    assert!(!bad_res.status.success());
    assert!(String::from_utf8_lossy(&bad_res.stderr).contains("Error:"));
}

#[test]
fn cli_generates_valid_compilable_c_header() {
    let bin = env!("CARGO_BIN_EXE_genbind");
    let dir = TempDir::new("c_compile");

    let rust_src = dir.path().join("lib.rs");
    let header_path = dir.path().join("generated.h");
    let c_src = dir.path().join("check.c");

    fs::write(
        &rust_src,
        r#"
use core::ffi::{c_char, c_int, c_void};
use core::marker::PhantomData;
use core::ptr::NonNull;

pub const BUF_LEN: usize = 16;

pub type Callback = Option<extern "C" fn(code: i32, ctx: *mut c_void) -> i32>;
pub type IdList = [u32; 4];

#[repr(C)]
pub struct Holder {
    pub child: *mut ChildWithParent,
}

#[repr(C)]
pub struct ChildWithParent {
    pub parent: Holder,
    pub code: i32,
}

#[repr(C)]
pub struct OpaqueCtx {
    _private: [u8; 0],
    _marker: PhantomData<*mut u8>,
}

#[repr(C)]
pub struct Node {
    pub value: c_int,
    pub next: *mut Node,
}

#[repr(C)]
pub struct CycleA {
    pub b: *mut CycleB,
}

#[repr(C)]
pub struct CycleB {
    pub a: *mut CycleA,
}

#[repr(C)]
pub enum Mode {
    Idle = 0,
    Active = 1,
    Error = -1,
}

#[repr(C)]
pub union Payload {
    pub as_int: i64,
    pub as_float: f64,
}

#[repr(C)]
pub struct Config {
    pub mode: Mode,
    pub payload: Payload,
    pub ids: IdList,
    pub fixed_buf: [u8; BUF_LEN],
    pub matrix: [[u8; 3]; 2],
    pub callback: Callback,
    pub ctx: *mut OpaqueCtx,
    pub head: *mut Node,
    pub _phantom: PhantomData<u8>,
}

#[unsafe(no_mangle)]
pub extern "C" fn init_config(
    cfg: *mut Config,
    len: usize,
    diff: isize,
    handle: NonNull<OpaqueCtx>,
    argv: *const *const c_char,
) -> Option<Box<Node>> {
    let _ = (cfg, len, diff, handle, argv);
    None
}

#[unsafe(no_mangle)]
pub extern "C" fn get_callback() -> Option<extern "C" fn(i32, *mut c_void) -> i32> {
    None
}

#[unsafe(no_mangle)]
pub extern "C" fn log_message(fmt: *const c_char, ...) {
    let _ = fmt;
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn unwindable_op(x: i32) -> i32 {
    x + 1
}

#[unsafe(no_mangle)]
pub extern "C" fn halt_never() -> ! {
    loop {}
}

#[cfg(any(test))]
mod excluded_tests {
    #[unsafe(no_mangle)]
    pub extern "C" fn hidden_in_any_test() {}
}
"#,
    )
    .unwrap();

    let cli_out = Command::new(bin)
        .arg(&rust_src)
        .arg(&header_path)
        .output()
        .unwrap();
    assert!(
        cli_out.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(header_path.exists());

    // Compile a C translation unit that exercises all generated declarations.
    fs::write(
        &c_src,
        r#"
#include <stdbool.h>
#include <stddef.h>
#include "generated.h"

int verify_types(Config* cfg, OpaqueCtx* ctx, const char* const* argv) {
    Node node;
    node.value = 42;
    node.next = &node;

    CycleA a;
    CycleB b;
    a.b = &b;
    b.a = &a;

    Holder h;
    ChildWithParent child;
    h.child = &child;
    child.parent = h;
    child.code = unwindable_op(7);

    cfg->mode = Active;
    cfg->payload.as_int = 123;
    cfg->ids[0] = 1u;
    cfg->fixed_buf[15] = 1u;
    cfg->matrix[1][2] = 255u;
    cfg->ctx = ctx;
    cfg->head = &node;

    if (cfg->callback != NULL) {
        return cfg->callback(cfg->mode, NULL);
    }

    Node* created = init_config(cfg, (size_t)4, (ptrdiff_t)-1, ctx, argv);
    int (*cb)(int, void*) = get_callback();
    (void)created;
    (void)cb;
    log_message("ok %d", node.value);
    return 0;
}
"#,
    )
    .unwrap();

    let host = host_triple();
    let cc_out_dir = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out_dir).unwrap();

    let mut build = cc::Build::new();
    build
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out_dir)
        .warnings_into_errors(true);

    build
        .try_compile("generated_c_check")
        .expect("Generated C header failed strict C compiler check");

    let generated = fs::read_to_string(&header_path).unwrap();
    assert!(!generated.contains("hidden_in_any_test"));
    assert!(generated.contains("unsigned char fixed_buf[16];"));
    assert!(generated.contains("extern void halt_never(void);"));
}

#[test]
fn example_library_header_is_valid_c() {
    let dir = TempDir::new("example_lib_c");
    let header_path = dir.path().join("example.h");
    let c_src = dir.path().join("check_example.c");

    // Packaged copy of examples/library/lib.rs. Cargo omits the example
    // crates (nested packages) from the crates.io tarball, so the test
    // cannot depend on that path after `cargo package`.
    let example_lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("example_library.rs");
    genbind::try_write_c_header(&example_lib, &header_path).unwrap();

    let header = fs::read_to_string(&header_path).unwrap();
    assert!(header.contains("typedef struct Counter { int value; } Counter;"));
    assert!(header.contains("typedef struct IntHistogram { int counts[4]; } IntHistogram;"));
    assert!(
        header.contains(
            "typedef union NumberValue { long long as_int; double as_float; } NumberValue;"
        )
    );
    assert!(header.contains("extern IntVector3* new_int_vector3(int x, int y, int z);"));
    assert!(header.contains("extern int apply_binary_op(int a, int b, int (*op)(int, int));"));

    fs::write(
        &c_src,
        r#"
#include <stdbool.h>
#include <stddef.h>
#include "example.h"

static int sample_op(int a, int b) { return a + b; }

int check_example_api(Counter* c, const IntVector3* v, const IntHistogram* h) {
    MyChoice choice = OPTION2;
    NumberValue nv = number_from_int(7);
    (void)nv;
    counter_add(c, 1);
    return add_ints(v->x, sum_histogram(h)) + apply_binary_op(1, 2, sample_op) + (is_option2(&choice) ? 1 : 0);
}
"#,
    )
    .unwrap();

    let host = host_triple();
    let cc_out_dir = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out_dir).unwrap();

    cc::Build::new()
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out_dir)
        .warnings_into_errors(true)
        .try_compile("example_lib_c_check")
        .expect("Generated example.h failed strict C compiler check");
}

/// Defines the fixture types natively in this test crate *and* captures the
/// same tokens as source text for genbind, so the C layout can be checked
/// against the real Rust layout.
macro_rules! layout_fixture {
    ($($item:item)*) => {
        #[allow(dead_code, improper_ctypes_definitions, clippy::all)]
        mod fixture {
            $($item)*
        }
        const FIXTURE_SRC: &str = stringify!($($item)*);
    };
}

layout_fixture! {
    pub struct Engine { v: Vec<u8> }
    #[repr(C)] pub struct ZlaMid { pub a: u8, pub z: [u32; 0], pub b: u8 }
    #[repr(C)] pub struct ZlaWide { pub a: u8, pub z: [u64; 0], pub b: u8, pub c: [u8; 3] }
    #[repr(C)] pub struct ZlaTail { pub a: u8, pub b: u16, pub z: [u64; 0] }
    #[repr(C)] pub struct ZlaInner { pub a: u8, pub z: [[u32; 0]; 4], pub b: u8 }
    #[repr(C)] pub struct ZlaElem { pub x: u16, pub z: [ZlaMid; 0], pub y: u8 }
    #[repr(C, packed)] pub struct ZlaPacked { pub a: u8, pub z: [u64; 0], pub b: u8 }
    #[repr(C, align(16))] pub struct ZlaAligned { pub a: u8, pub z: [u32; 0], pub b: u8 }
    #[repr(C)] #[derive(Clone, Copy)] pub union ZlaUnion { pub a: u8, pub z: [u64; 0] }
    #[repr(C)] pub struct Glyph { pub c: char, pub w: u8, pub cs: [char; 2] }
    #[repr(C)] pub struct Pair(pub i32, pub i32);
    #[repr(C)] pub struct Wrap { pub p: Pair, pub z: i32 }
    #[repr(C)] pub struct Holder {
        pub e: *mut Engine,
        pub f: *const std::fs::File,
        pub w: *const Wrap,
        pub cb: Option<extern "C" fn()>,
        pub tail: u8,
    }
    #[unsafe(no_mangle)] pub extern "C" fn rgfix_engine_new() -> Box<Engine> { Box::new(Engine { v: Vec::new() }) }
    #[unsafe(no_mangle)] pub unsafe extern "C" fn rgfix_engine_free(e: *mut Engine) { drop(unsafe { Box::from_raw(e) }); }
    #[unsafe(no_mangle)] pub extern "C" fn rgfix_next_char(c: char) -> char { c }
    #[unsafe(no_mangle)] pub unsafe extern "C" fn rgfix_wrap_z(w: *const Wrap) -> i32 { unsafe { (*w).z } }
    #[unsafe(no_mangle)] pub extern "C" fn rgfix_nothing() {}
    #[unsafe(no_mangle)] pub fn rgfix_rust_abi(x: f32) -> f32 { x }
}

#[test]
fn regression_fixes_match_rust_layout_in_strict_c() {
    use fixture::*;
    use std::mem::{align_of, offset_of, size_of};

    let dir = TempDir::new("regression_layout");
    let src = dir.path().join("lib.rs");
    let header_path = dir.path().join("fixture.h");
    fs::write(&src, FIXTURE_SRC).unwrap();
    genbind::try_write_c_header(&src, &header_path).unwrap();
    let header = fs::read_to_string(&header_path).unwrap();

    assert!(!header.contains("[0]"), "{header}");
    assert!(!header.contains("void**"), "{header}");
    assert!(!header.contains("()"), "{header}");
    assert!(!header.contains("rgfix_rust_abi"), "{header}");
    assert!(header.contains("typedef struct Engine Engine;"), "{header}");
    assert!(header.contains("typedef struct Wrap Wrap;"), "{header}");
    assert!(
        header.contains("extern Engine* rgfix_engine_new(void);"),
        "{header}"
    );
    assert!(
        header.contains("extern uint32_t rgfix_next_char(uint32_t c);"),
        "{header}"
    );
    assert!(
        header.contains("extern int rgfix_wrap_z(const Wrap* w);"),
        "{header}"
    );

    // C99 has no _Static_assert; a negative array size fails the build instead.
    let mut checks = String::new();
    let mut check = |name: String, c_expr: String, rust_value: usize| {
        checks.push_str(&format!(
            "typedef char check_{name}[({c_expr}) == {rust_value} ? 1 : -1];\n"
        ));
    };
    macro_rules! layout {
        ($ty:ident { $($field:ident),* }) => {
            check(
                format!("{}_size", stringify!($ty)),
                format!("sizeof({})", stringify!($ty)),
                size_of::<$ty>(),
            );
            check(
                format!("{}_align", stringify!($ty)),
                format!("offsetof(struct {{ char c; {} t; }}, t)", stringify!($ty)),
                align_of::<$ty>(),
            );
            $(
                check(
                    format!("{}_{}", stringify!($ty), stringify!($field)),
                    format!("offsetof({}, {})", stringify!($ty), stringify!($field)),
                    offset_of!($ty, $field),
                );
            )*
        };
    }
    layout!(ZlaMid { a, b });
    layout!(ZlaWide { a, b, c });
    layout!(ZlaTail { a, b });
    layout!(ZlaInner { a, b });
    layout!(ZlaElem { x, y });
    layout!(ZlaPacked { a, b });
    layout!(ZlaAligned { a, b });
    layout!(ZlaUnion { a });
    layout!(Glyph { c, w, cs });
    layout!(Holder { e, f, w, cb, tail });

    let c_src = dir.path().join("check_layout.c");
    fs::write(
        &c_src,
        format!(
            "#include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n#include \"fixture.h\"\n\n{checks}\n\
             int use_api(void) {{\n    Engine* e = rgfix_engine_new();\n    rgfix_engine_free(e);\n    rgfix_nothing();\n    return (int)rgfix_next_char((uint32_t)65);\n}}\n"
        ),
    )
    .unwrap();

    let host = host_triple();
    let cc_out_dir = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out_dir).unwrap();
    let mut build = cc::Build::new();
    build
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out_dir)
        .warnings_into_errors(true);
    if build.get_compiler().is_like_msvc() {
        // The generated header uses GCC/Clang `__attribute__` for layout.
        return;
    }
    build
        .flag("-std=c99")
        .flag("-pedantic")
        .flag("-Wall")
        .flag("-Wextra")
        .flag_if_supported("-Wstrict-prototypes");
    build
        .try_compile("regression_layout_check")
        .unwrap_or_else(|e| panic!("layout check failed: {e}\n{header}\n{checks}"));
}

#[test]
fn cli_raw_flag_and_same_file_refusal() {
    let bin = env!("CARGO_BIN_EXE_genbind");
    let dir = TempDir::new("cli_raw");
    let src = dir.path().join("lib.rs");
    let text = "#[unsafe(no_mangle)] pub extern \"C\" fn f(x: bool) {}\n";
    fs::write(&src, text).unwrap();

    let raw = dir.path().join("raw.h");
    let res = Command::new(bin)
        .arg("--raw")
        .arg(&src)
        .arg(&raw)
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(
        fs::read_to_string(&raw).unwrap(),
        "extern void f(bool x);\n"
    );
    let res = Command::new(bin)
        .arg(&src)
        .arg(&raw)
        .arg("--raw")
        .output()
        .unwrap();
    assert!(res.status.success());

    let guarded = dir.path().join("guarded.h");
    let res = Command::new(bin).arg(&src).arg(&guarded).output().unwrap();
    assert!(res.status.success());
    let header = fs::read_to_string(&guarded).unwrap();
    assert!(
        header.starts_with("#ifndef GENBIND_GUARDED_H\n"),
        "{header}"
    );
    assert!(header.contains("#include <stdbool.h>\n"), "{header}");
    assert!(header.contains("extern \"C\" {"), "{header}");

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stderr).contains("--raw"));
    let unknown = Command::new(bin)
        .arg("--bogus")
        .arg(&src)
        .arg(&raw)
        .output()
        .unwrap();
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown option --bogus"));

    for flags in [&[][..], &["--raw"][..]] {
        let res = Command::new(bin)
            .args(flags)
            .arg(&src)
            .arg(&src)
            .output()
            .unwrap();
        assert!(!res.status.success());
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("Refusing to write"),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(fs::read_to_string(&src).unwrap(), text);
    }
}

/// The default header must be includable twice and usable from C++ without a
/// manual `extern "C"`, and from strict C99 without any prior `#include`s.
#[test]
fn default_header_works_in_c99_and_cxx() {
    let dir = TempDir::new("cxx_header");
    let src = dir.path().join("lib.rs");
    fs::write(
        &src,
        "#[repr(C)] pub struct V { pub ok: bool, pub n: usize, pub c: char, pub z: [u64; 0], pub t: u8 }\n\
         #[unsafe(no_mangle)] pub extern \"C\" fn rgcxx_link_probe(v: *const V) -> i32 { 0 }\n",
    )
    .unwrap();
    let header_path = dir.path().join("api.h");
    genbind::try_write_c_header(&src, &header_path).unwrap();

    let host = host_triple();
    let c_src = dir.path().join("use.c");
    fs::write(
        &c_src,
        "#include \"api.h\"\n#include \"api.h\"\nint use_c(const V* v) { return rgcxx_link_probe(v) + (int)v->n; }\n",
    )
    .unwrap();
    let cc_out = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out).unwrap();
    let mut c_build = cc::Build::new();
    c_build
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out)
        .warnings_into_errors(true);
    if c_build.get_compiler().is_like_msvc() {
        return;
    }
    c_build
        .flag("-std=c99")
        .flag("-pedantic")
        .flag("-Wall")
        .try_compile("cxx_header_c_check")
        .expect("default header failed C99 check");

    // C++: define the declared function; with the extern "C" block it gets
    // an unmangled symbol.
    let cpp_src = dir.path().join("impl.cpp");
    fs::write(
        &cpp_src,
        "#include \"api.h\"\n#include \"api.h\"\nint rgcxx_link_probe(const V* v) { return v->ok ? 1 : 0; }\n",
    )
    .unwrap();
    let cpp_out = dir.path().join("cpp_out");
    fs::create_dir_all(&cpp_out).unwrap();
    let mut cpp_build = cc::Build::new();
    cpp_build
        .cpp(true)
        .file(&cpp_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cpp_out)
        .cargo_metadata(false)
        .warnings_into_errors(true);
    let objects = cpp_build
        .try_compile_intermediates()
        .unwrap_or_else(|e| panic!("default header failed C++ check: {e}"));
    let object = fs::read(&objects[0]).unwrap();
    let contains = |needle: &[u8]| object.windows(needle.len()).any(|w| w == needle);
    assert!(contains(b"rgcxx_link_probe"));
    assert!(!contains(b"_Z16rgcxx_link_probe"), "symbol was C++-mangled");
}

#[test]
fn example_library_fixture_matches_repo_example() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let example = root.join("examples/library/lib.rs");
    if !example.exists() {
        return; // omitted from the crates.io package
    }
    let fixture = root.join("tests/fixtures/example_library.rs");
    assert_eq!(
        fs::read_to_string(example).unwrap(),
        fs::read_to_string(fixture).unwrap(),
        "tests/fixtures/example_library.rs must match examples/library/lib.rs"
    );
}

#[test]
fn cli_wrapper_flags_and_validation() {
    let bin = env!("CARGO_BIN_EXE_genbind");
    let dir = TempDir::new("cli_wrappers");
    let src = dir.path().join("lib.rs");
    fs::write(
        &src,
        "#[unsafe(no_mangle)] pub extern \"C\" fn ping(x: i32) {}\n",
    )
    .unwrap();

    // --help advertises all new flags.
    let help = Command::new(bin).arg("--help").output().unwrap();
    let help_err = String::from_utf8_lossy(&help.stderr);
    for flag in ["--guard", "--pragma-once", "--include-std"] {
        assert!(help_err.contains(flag), "missing {flag} in:\n{help_err}");
    }

    // --guard NAME and --include-std
    let guarded = dir.path().join("guarded.h");
    let res = Command::new(bin)
        .args(["--guard", "CUSTOM_API_H", "--include-std"])
        .arg(&src)
        .arg(&guarded)
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let content = fs::read_to_string(&guarded).unwrap();
    assert!(content.starts_with("#ifndef CUSTOM_API_H\n#define CUSTOM_API_H\n\n"));
    assert!(content.contains("#include <stdbool.h>\n"));
    assert!(content.contains("#include <stddef.h>\n"));
    assert!(content.contains("#include <stdint.h>\n"));
    assert!(content.ends_with("#endif /* CUSTOM_API_H */\n"));

    // --guard=NAME form
    let res = Command::new(bin)
        .arg("--guard=ALT_GUARD_H")
        .arg(&src)
        .arg(&guarded)
        .output()
        .unwrap();
    assert!(res.status.success());
    let content = fs::read_to_string(&guarded).unwrap();
    assert!(content.starts_with("#ifndef ALT_GUARD_H\n"));

    // Flags after positional arguments
    let res = Command::new(bin)
        .arg(&src)
        .arg(&guarded)
        .args(["--guard", "TAIL_GUARD_H"])
        .output()
        .unwrap();
    assert!(res.status.success());
    let content = fs::read_to_string(&guarded).unwrap();
    assert!(content.starts_with("#ifndef TAIL_GUARD_H\n"));

    // --pragma-once (alone and combined with --include-std after positionals)
    let pragma = dir.path().join("pragma.h");
    let res = Command::new(bin)
        .arg("--pragma-once")
        .arg(&src)
        .arg(&pragma)
        .output()
        .unwrap();
    assert!(res.status.success());
    let content = fs::read_to_string(&pragma).unwrap();
    assert!(content.starts_with("#pragma once\n\n"));
    assert!(!content.contains("#ifndef"));
    assert!(!content.contains("#include"));

    let res = Command::new(bin)
        .arg(&src)
        .arg(&pragma)
        .args(["--pragma-once", "--include-std"])
        .output()
        .unwrap();
    assert!(res.status.success());
    let content = fs::read_to_string(&pragma).unwrap();
    assert!(content.starts_with(
        "#pragma once\n\n#include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n"
    ));

    // Both wrapper styles must compile when included twice.
    let c_src = dir.path().join("double_include.c");
    fs::write(
        &c_src,
        "#include \"guarded.h\"\n#include \"guarded.h\"\n#include \"pragma.h\"\n#include \"pragma.h\"\nint use_ping(void) { ping(1); return 0; }\n",
    )
    .unwrap();
    let host = host_triple();
    let cc_out_dir = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out_dir).unwrap();
    cc::Build::new()
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out_dir)
        .warnings_into_errors(true)
        .try_compile("cli_wrapper_double_include")
        .expect("double-including --guard / --pragma-once headers failed");

    // --guard with no following argument hits missing-value error.
    let missing_guard_val = Command::new(bin)
        .arg(&src)
        .arg(&guarded)
        .arg("--guard")
        .output()
        .unwrap();
    assert!(!missing_guard_val.status.success());
    assert!(
        String::from_utf8_lossy(&missing_guard_val.stderr)
            .contains("--guard requires a macro name"),
        "{}",
        String::from_utf8_lossy(&missing_guard_val.stderr)
    );

    let res = Command::new(bin)
        .arg(&src)
        .arg(&pragma)
        .args(["--pragma-once", "--include-std"])
        .output()
        .unwrap();
    assert!(res.status.success());
    let content = fs::read_to_string(&pragma).unwrap();
    assert!(content.starts_with(
        "#pragma once\n\n#include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n"
    ));

    // Both wrapper styles must compile when included twice.
    let c_src = dir.path().join("double_include.c");
    fs::write(
        &c_src,
        "#include \"guarded.h\"\n#include \"guarded.h\"\n#include \"pragma.h\"\n#include \"pragma.h\"\nint use_ping(void) { ping(1); return 0; }\n",
    )
    .unwrap();
    let host = host_triple();
    let cc_out_dir = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out_dir).unwrap();
    cc::Build::new()
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out_dir)
        .warnings_into_errors(true)
        .try_compile("cli_wrapper_double_include")
        .expect("double-including --guard / --pragma-once headers failed");

    // --guard with no following argument hits missing-value error.
    let missing_guard_val = Command::new(bin)
        .arg(&src)
        .arg(&guarded)
        .arg("--guard")
        .output()
        .unwrap();
    assert!(!missing_guard_val.status.success());
    assert!(
        String::from_utf8_lossy(&missing_guard_val.stderr)
            .contains("--guard requires a macro name"),
        "{}",
        String::from_utf8_lossy(&missing_guard_val.stderr)
    );

    // Conflicting and invalid flags fail with exit code 1
    for bad_args in [
        vec!["--raw", "--pragma-once"],
        vec!["--raw", "--guard", "FOO_H"],
        vec!["--raw", "--include-std"],
        vec!["--guard", "FOO_H", "--pragma-once"],
        vec!["--guard", "123_BAD"],
        vec!["--guard=BAD-NAME"],
        vec!["--guard="],
    ] {
        let res = Command::new(bin)
            .args(&bad_args)
            .arg(&src)
            .arg(&guarded)
            .output()
            .unwrap();
        assert!(
            !res.status.success(),
            "expected failure for {bad_args:?}, got success"
        );
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("Error:"),
            "expected Error: for {bad_args:?}, got {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[test]
fn fixed_width_enums_and_llp64_types_compile_and_match_sizes() {
    let bin = env!("CARGO_BIN_EXE_genbind");
    let dir = TempDir::new("fixed_enums_llp64");
    let src = dir.path().join("lib.rs");
    let header_path = dir.path().join("api.h");
    let c_src = dir.path().join("check.c");

    fs::write(
        &src,
        r#"
#[repr(u8)] pub enum U8Tag { U8A = 0, U8B = 1 }
#[repr(i8)] pub enum I8Tag { I8Neg = -1, I8Pos = 1 }
#[repr(u16)] pub enum U16Tag { U16A = 0 }
#[repr(i16)] pub enum I16Tag { I16Neg = -10 }
#[repr(u32)] pub enum U32Tag { U32A = 0 }
#[repr(C, i32)] pub enum Status { Ok = 0, Fail = -1 }
#[repr(i64)] pub enum I64Tag { I64Neg = -1 }
#[repr(u64)] pub enum WideId { ZeroId = 0 }

#[repr(C)]
pub struct Packet {
    pub u8_tag: U8Tag,
    pub i8_tag: I8Tag,
    pub u16_tag: U16Tag,
    pub i16_tag: I16Tag,
    pub u32_tag: U32Tag,
    pub status: Status,
    pub i64_tag: I64Tag,
    pub id: WideId,
    pub a: libc::int8_t,
    pub b: libc::int64_t,
    pub c: libc::uint64_t,
}

#[unsafe(export_name = "packet_check")]
pub extern "C" fn internal_packet_check(p: *const Packet) -> Status {
    let _ = p;
    Status::Ok
}

#[unsafe(export_name = "skipped_rust_abi")]
pub fn rust_only_export() {}

#[unsafe(export_name = "bad-c-name")]
pub extern "C" fn bad_c_name_export() {}
"#,
    )
    .unwrap();

    let cli_out = Command::new(bin)
        .arg(&src)
        .arg(&header_path)
        .output()
        .unwrap();
    assert!(cli_out.status.success());
    let stderr = String::from_utf8_lossy(&cli_out.stderr);
    assert!(
        stderr.contains("Skipping #[export_name] function `rust_only_export`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Skipping #[export_name = \"bad-c-name\"] function `bad_c_name_export`"),
        "{stderr}"
    );

    let header = fs::read_to_string(&header_path).unwrap();
    assert!(header.contains("typedef uint8_t U8Tag;"), "{header}");
    assert!(header.contains("typedef int8_t I8Tag;"), "{header}");
    assert!(header.contains("typedef uint16_t U16Tag;"), "{header}");
    assert!(header.contains("typedef int16_t I16Tag;"), "{header}");
    assert!(header.contains("typedef uint32_t U32Tag;"), "{header}");
    assert!(header.contains("typedef int32_t Status;"), "{header}");
    assert!(header.contains("typedef int64_t I64Tag;"), "{header}");
    assert!(header.contains("typedef uint64_t WideId;"), "{header}");
    assert!(header.contains("signed char a;"), "{header}");
    assert!(header.contains("long long b;"), "{header}");
    assert!(header.contains("unsigned long long c;"), "{header}");
    assert!(
        header.contains("extern Status packet_check(const Packet* p);"),
        "{header}"
    );
    assert!(!header.contains("internal_packet_check"), "{header}");
    assert!(!header.contains("skipped_rust_abi"), "{header}");
    assert!(!header.contains("bad-c-name"), "{header}");

    fs::write(
        &c_src,
        r#"
#include "api.h"

typedef char check_u8[sizeof(U8Tag) == 1 ? 1 : -1];
typedef char check_i8[sizeof(I8Tag) == 1 ? 1 : -1];
typedef char check_u16[sizeof(U16Tag) == 2 ? 1 : -1];
typedef char check_i16[sizeof(I16Tag) == 2 ? 1 : -1];
typedef char check_u32[sizeof(U32Tag) == 4 ? 1 : -1];
typedef char check_status[sizeof(Status) == 4 ? 1 : -1];
typedef char check_i64[sizeof(I64Tag) == 8 ? 1 : -1];
typedef char check_wide[sizeof(WideId) == 8 ? 1 : -1];

typedef char check_a_size[sizeof(((Packet*)0)->a) == 1 ? 1 : -1];
typedef char check_a_signed[((signed char)-1) < 0 ? 1 : -1];
typedef char check_b_size[sizeof(((Packet*)0)->b) == 8 ? 1 : -1];
typedef char check_c_size[sizeof(((Packet*)0)->c) == 8 ? 1 : -1];

int check_packet(const Packet* p) {
    Status s = packet_check(p);
    return (s == Ok && p->u8_tag == U8B && p->i8_tag == I8Neg && p->id == ZeroId) ? 1 : 0;
}
"#,
    )
    .unwrap();

    let host = host_triple();
    let cc_out_dir = dir.path().join("cc_out");
    fs::create_dir_all(&cc_out_dir).unwrap();
    cc::Build::new()
        .file(&c_src)
        .include(dir.path())
        .target(&host)
        .host(&host)
        .opt_level(0)
        .out_dir(&cc_out_dir)
        .warnings_into_errors(true)
        .try_compile("fixed_enums_llp64_check")
        .expect("Generated api.h failed C compiler check");
}

#[test]
fn cli_features_cfg_exported_only_and_unknown_by_value() {
    let bin = env!("CARGO_BIN_EXE_genbind");
    let dir = TempDir::new("cli_features_exported");
    let src = dir.path().join("lib.rs");
    let out = dir.path().join("out.h");

    fs::write(
        &src,
        r#"
#[repr(C)]
pub struct InternalVertex {
    pub x: f32,
}

#[repr(C)]
pub struct Camera {
    pub pos: glam::Vec3,
    pub yaw: f64,
}

#[repr(C)]
#[cfg(feature = "sqlite")]
pub struct DBLoader {
    pub id: i32,
}

#[cfg(feature = "sqlite")]
#[unsafe(no_mangle)]
pub extern "C" fn create_db_loader(name: *const core::ffi::c_char) -> *mut DBLoader {
    let _ = name;
    core::ptr::null_mut()
}

#[cfg(not(feature = "sqlite"))]
#[unsafe(no_mangle)]
pub extern "C" fn create_db_loader(name: *const core::ffi::c_char) -> *mut core::ffi::c_void {
    let _ = name;
    core::ptr::null_mut()
}

#[cfg(all(feature = "sqlite", feature = "tls"))]
#[unsafe(no_mangle)]
pub extern "C" fn db_tls_init() {}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub extern "C" fn linux_hook() {}

#[unsafe(no_mangle)]
pub extern "C" fn camera_reset(cam: *mut Camera) {
    let _ = cam;
}
"#,
    )
    .unwrap();

    // --raw without --features: no duplicate create_db_loader, Camera is opaque.
    let res = Command::new(bin)
        .args(["--raw", "--exported-only"])
        .arg(&src)
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let raw_no_feat = fs::read_to_string(&out).unwrap();
    assert_eq!(
        raw_no_feat.matches("create_db_loader").count(),
        1,
        "{raw_no_feat}"
    );
    assert!(
        raw_no_feat.contains("extern void * create_db_loader(const char* name);")
            || raw_no_feat.contains("extern void* create_db_loader(const char* name);"),
        "{raw_no_feat}"
    );
    assert!(
        raw_no_feat.contains("typedef struct Camera Camera;"),
        "{raw_no_feat}"
    );
    assert!(!raw_no_feat.contains("void* pos"), "{raw_no_feat}");
    assert!(!raw_no_feat.contains("InternalVertex"), "{raw_no_feat}");
    assert!(!raw_no_feat.contains("DBLoader"), "{raw_no_feat}");
    assert!(!raw_no_feat.contains("db_tls_init"), "{raw_no_feat}");

    // With --features sqlite,tls and --cfg target_os=windows (repeatable --features too).
    let res = Command::new(bin)
        .args([
            "--raw",
            "--exported-only",
            "--features",
            "sqlite",
            "--features=tls",
            "--cfg",
            "target_os=windows",
        ])
        .arg(&src)
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let raw_sqlite = fs::read_to_string(&out).unwrap();
    assert_eq!(
        raw_sqlite.matches("create_db_loader").count(),
        1,
        "{raw_sqlite}"
    );
    assert!(
        raw_sqlite.contains("typedef struct DBLoader { int id; } DBLoader;"),
        "{raw_sqlite}"
    );
    assert!(
        raw_sqlite.contains("extern DBLoader * create_db_loader(const char* name);")
            || raw_sqlite.contains("extern DBLoader* create_db_loader(const char* name);"),
        "{raw_sqlite}"
    );
    assert!(raw_sqlite.contains("extern void db_tls_init(void);"));
    assert!(!raw_sqlite.contains("linux_hook"), "{raw_sqlite}");
    assert!(!raw_sqlite.contains("InternalVertex"), "{raw_sqlite}");

    // --help mentions the new flags and --cfg error handling rejects missing/empty specs.
    let help = Command::new(bin).arg("--help").output().unwrap();
    let help_err = String::from_utf8_lossy(&help.stderr);
    for flag in ["--exported-only", "--features", "--cfg"] {
        assert!(help_err.contains(flag), "missing {flag} in:\n{help_err}");
    }
    for bad in [
        vec!["--features"],
        vec!["--cfg"],
        vec!["--cfg="],
        vec!["--cfg", "   "],
    ] {
        let mut cmd = Command::new(bin);
        if bad.len() == 1 && (bad[0] == "--features" || bad[0] == "--cfg") {
            cmd.arg(&src).arg(&out).args(&bad);
        } else {
            cmd.args(&bad).arg(&src).arg(&out);
        }
        let res = cmd.output().unwrap();
        assert!(!res.status.success(), "expected failure for {bad:?}");
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("Error:"),
            "expected Error: for {bad:?}, got {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }

    // --version matches Cargo.toml (issue #11).
    let version = Command::new(bin).arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("genbind {}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(env!("CARGO_PKG_VERSION"), "0.2.2");
}
