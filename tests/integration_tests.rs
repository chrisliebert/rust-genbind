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
    assert!(generated.contains("extern void halt_never();"));
}

#[test]
fn example_library_header_is_valid_c() {
    let dir = TempDir::new("example_lib_c");
    let header_path = dir.path().join("example.h");
    let c_src = dir.path().join("check_example.c");

    let example_lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("library")
        .join("lib.rs");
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
