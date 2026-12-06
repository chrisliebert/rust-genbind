// Copyright (C) 2017 Chris Liebert

//! Generate C header declarations from Rust `#[no_mangle]` / `#[unsafe(no_mangle)]`
//! functions and `#[repr(C)]` types.
//!
//! `genbind` parses Rust source files (including inline and external `mod`
//! declarations) with `syn` and emits plain C declarations without `#include`
//! or `#ifndef` lines, so the output works in C, SWIG, and LuaJIT's
//! `ffi.cdef`.
//!
//! From `build.rs`:
//!
//! ```no_run
//! use std::path::Path;
//!
//! fn main() {
//!     println!("cargo:rerun-if-changed=src/lib.rs");
//!     genbind::write_c_header(Path::new("src/lib.rs"), Path::new("bindings.h"));
//! }
//! ```
//!
//! Or directly in memory:
//!
//! ```
//! use std::fs;
//!
//! let dir = std::env::temp_dir().join("genbind_doctest_overview");
//! fs::create_dir_all(&dir).unwrap();
//! let src = dir.join("lib.rs");
//! fs::write(
//!     &src,
//!     r#"
//!     #[repr(C)]
//!     pub struct Point { pub x: i32, pub y: i32 }
//!
//!     #[unsafe(no_mangle)]
//!     pub extern "C" fn add_points(a: Point, b: Point) -> Point {
//!         Point { x: a.x + b.x, y: a.y + b.y }
//!     }
//!     "#,
//! )
//! .unwrap();
//!
//! let decls = genbind::try_get_c_declarations(&src).unwrap();
//! assert_eq!(
//!     decls,
//!     vec![
//!         "typedef struct Point { int x; int y; } Point;",
//!         "extern Point add_points(Point a, Point b);",
//!     ]
//! );
//!
//! let _ = fs::remove_dir_all(&dir);
//! ```
//!
//! If your C code isn't using C23 and your API uses `bool` or `usize`/`isize`,
//! include `<stdbool.h>` and `<stddef.h>` before the generated header.

#![warn(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use syn::punctuated::Punctuated;
use syn::{
    Attribute, BinOp, Expr, Fields, FnArg, GenericArgument, Ident, Item, ItemEnum, ItemFn, ItemMod,
    ItemStruct, ItemUnion, Lit, Meta, Pat, PathArguments, PointerMutability, ReturnType, Token,
    Type, TypeArray, TypeFnPtr, UnOp,
};

const MAX_TYPE_ALIAS_DEPTH: usize = 32;

/// Errors returned while reading, parsing, or writing C declarations.
#[derive(Debug)]
pub enum Error {
    /// Reading a source file or writing a header file failed.
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Failed to parse Rust source with `syn`.
    Parse {
        /// Source file path.
        path: PathBuf,
        /// Syntax error from `syn`.
        source: syn::Error,
    },
    /// Couldn't find the file for a `mod <name>;` declaration.
    MissingModule {
        /// Module name.
        module: String,
        /// Directory searched for `<module>.rs` or `<module>/mod.rs`.
        search_dir: PathBuf,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { path, source } => {
                write!(f, "I/O error for {}: {source}", path.display())
            }
            Error::Parse { path, source } => {
                write!(f, "Unable to parse {}: {source}", path.display())
            }
            Error::MissingModule { module, search_dir } => write!(
                f,
                "Unable to find module file for `mod {module};` in {}",
                search_dir.display()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Parse { source, .. } => Some(source),
            Error::MissingModule { .. } => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReprCKind {
    Struct,
    Union,
    Enum,
}

impl ReprCKind {
    fn c_keyword(self) -> Option<&'static str> {
        match self {
            ReprCKind::Struct => Some("struct"),
            ReprCKind::Union => Some("union"),
            ReprCKind::Enum => None,
        }
    }
}

struct TypeContext<'a> {
    known_types: &'a HashMap<String, ReprCKind>,
    defined_types: &'a HashSet<String>,
    type_aliases: &'a HashMap<String, HashMap<String, &'a Type>>,
    const_exprs: &'a HashMap<String, HashMap<String, &'a Expr>>,
    module: &'a str,
    /// Name of the `#[repr(C)]` type currently being formatted, if any.
    current_name: Option<&'a str>,
}

impl<'a> TypeContext<'a> {
    fn lookup_alias(&self, name: &str) -> Option<&'a Type> {
        self.type_aliases.get(self.module)?.get(name).copied()
    }

    fn lookup_const(&self, name: &str) -> Option<&'a Expr> {
        self.const_exprs.get(self.module)?.get(name).copied()
    }
}

#[derive(Default, Clone)]
struct ReprInfo {
    packed: Option<u32>,
    align: Option<u32>,
    int_ty: Option<String>,
}

impl ReprInfo {
    /// Compiler attributes that preserve packing/alignment, or `None` if the
    /// layout cannot be represented in portable generated C.
    fn attribute(&self) -> Option<String> {
        if self.int_ty.is_some() {
            return None;
        }
        let mut parts = Vec::new();
        match self.packed {
            Some(1) => parts.push("packed".to_string()),
            Some(_) => return None,
            None => {}
        }
        if let Some(n) = self.align {
            parts.push(format!("aligned({n})"));
        }
        if parts.is_empty() {
            Some(String::new())
        } else {
            Some(format!("__attribute__(({}))", parts.join(", ")))
        }
    }
}

struct CollectedItem {
    module: String,
    item: Item,
}

fn parse_attr_nested_metas(attr: &Attribute) -> Option<Punctuated<Meta, Token![,]>> {
    if let Meta::List(list) = &attr.meta {
        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .ok()
    } else {
        None
    }
}

fn parse_repr_int_list(list: &syn::MetaList) -> Option<u32> {
    list.parse_args::<syn::LitInt>().ok()?.base10_parse().ok()
}

fn is_integer_repr_name(name: &str) -> bool {
    matches!(
        name,
        "u8" | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "c_char"
            | "c_schar"
            | "c_uchar"
            | "c_short"
            | "c_ushort"
            | "c_int"
            | "c_uint"
            | "c_long"
            | "c_ulong"
            | "c_longlong"
            | "c_ulonglong"
    )
}

fn parse_repr_c_info(attrs: &[Attribute]) -> Option<ReprInfo> {
    let mut found_c = false;
    let mut info = ReprInfo::default();
    for attr in attrs {
        if !attr.path().is_ident("repr") {
            continue;
        }
        let Some(nested) = parse_attr_nested_metas(attr) else {
            continue;
        };
        for meta in nested {
            match meta {
                Meta::Path(p) if p.is_ident("C") => found_c = true,
                Meta::Path(p) if p.is_ident("packed") => info.packed = Some(1),
                Meta::List(list) if list.path.is_ident("align") => {
                    info.align = parse_repr_int_list(&list);
                }
                Meta::List(list) if list.path.is_ident("packed") => {
                    info.packed = Some(parse_repr_int_list(&list).unwrap_or(1));
                }
                Meta::Path(p) => {
                    let name = path_to_string(&p);
                    let ident = name.rsplit("::").next().unwrap_or(&name);
                    if is_integer_repr_name(ident) {
                        info.int_ty = Some(ident.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    found_c.then_some(info)
}

fn has_no_mangle_attr(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        if attr.path().is_ident("no_mangle") {
            return true;
        }
        // Rust 2024 edition requires `#[unsafe(no_mangle)]`.
        if attr.path().is_ident("unsafe") {
            if let Some(nested) = parse_attr_nested_metas(attr) {
                if nested
                    .iter()
                    .any(|meta| matches!(meta, Meta::Path(p) if p.is_ident("no_mangle")))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn has_repr_c_attr(attrs: &[Attribute]) -> bool {
    parse_repr_c_info(attrs).is_some()
}

fn meta_is_cfg_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(p) => p.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => {
            if let Ok(nested) =
                list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            {
                nested.iter().any(meta_is_cfg_test)
            } else {
                false
            }
        }
        Meta::List(list) if list.path.is_ident("any") => {
            if let Ok(nested) =
                list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            {
                !nested.is_empty() && nested.iter().all(meta_is_cfg_test)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        if attr.path().is_ident("cfg") {
            if let Some(nested) = parse_attr_nested_metas(attr) {
                if nested.len() == 1 && nested.first().is_some_and(meta_is_cfg_test) {
                    return true;
                }
            }
        }
    }
    false
}

fn has_any_cfg_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("cfg"))
}

fn extract_path_attr(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if attr.path().is_ident("path") {
            if let Meta::NameValue(nv) = &attr.meta {
                if let Expr::Lit(expr_lit) = &nv.value {
                    if let Lit::Str(lit_str) = &expr_lit.lit {
                        return Some(lit_str.value());
                    }
                }
            }
        }
    }
    None
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(it) => &it.attrs,
        Item::Enum(it) => &it.attrs,
        Item::ExternCrate(it) => &it.attrs,
        Item::Fn(it) => &it.attrs,
        Item::ForeignMod(it) => &it.attrs,
        Item::Impl(it) => &it.attrs,
        Item::Macro(it) => &it.attrs,
        Item::Mod(it) => &it.attrs,
        Item::Static(it) => &it.attrs,
        Item::Struct(it) => &it.attrs,
        Item::Trait(it) => &it.attrs,
        Item::TraitAlias(it) => &it.attrs,
        Item::Type(it) => &it.attrs,
        Item::Union(it) => &it.attrs,
        Item::Use(it) => &it.attrs,
        _ => &[],
    }
}

fn child_module_path(parent: &str, ident: &Ident) -> String {
    let name = clean_ident(ident);
    if parent.is_empty() {
        name
    } else {
        format!("{parent}::{name}")
    }
}

fn collect_items_from_file(
    file_path: &Path,
    is_entry: bool,
    module: &str,
    visited: &mut HashSet<PathBuf>,
    out_items: &mut Vec<CollectedItem>,
) -> Result<(), Error> {
    let canonical = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }

    let source = fs::read_to_string(file_path).map_err(|source| Error::Io {
        path: file_path.to_path_buf(),
        source,
    })?;
    let parsed = syn::parse_file(&source).map_err(|source| Error::Parse {
        path: file_path.to_path_buf(),
        source,
    })?;

    let parent_dir = file_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = file_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mod_search_dir = if is_entry || matches!(file_name, "mod.rs" | "lib.rs" | "main.rs") {
        parent_dir.to_path_buf()
    } else {
        let stem = file_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        parent_dir.join(stem)
    };

    collect_items(
        parsed.items,
        parent_dir,
        &mod_search_dir,
        module,
        visited,
        out_items,
    )
}

fn resolve_external_mod_file(
    item_mod: &ItemMod,
    current_file_dir: &Path,
    mod_search_dir: &Path,
) -> Option<PathBuf> {
    if let Some(rel_path) = extract_path_attr(&item_mod.attrs) {
        let candidate = current_file_dir.join(rel_path);
        return candidate.exists().then_some(candidate);
    }

    let mod_name = clean_ident(&item_mod.ident);
    let direct = mod_search_dir.join(format!("{mod_name}.rs"));
    if direct.exists() {
        return Some(direct);
    }

    let nested = mod_search_dir.join(&mod_name).join("mod.rs");
    if nested.exists() {
        return Some(nested);
    }

    None
}

fn collect_items(
    items: Vec<Item>,
    current_file_dir: &Path,
    mod_search_dir: &Path,
    module: &str,
    visited: &mut HashSet<PathBuf>,
    out_items: &mut Vec<CollectedItem>,
) -> Result<(), Error> {
    for item in items {
        if is_cfg_test(item_attrs(&item)) {
            continue;
        }

        match item {
            Item::Mod(item_mod) => {
                let child_module = child_module_path(module, &item_mod.ident);
                if let Some((_, inline_items)) = item_mod.content {
                    let child_dir = if let Some(rel) = extract_path_attr(&item_mod.attrs) {
                        current_file_dir.join(rel)
                    } else {
                        mod_search_dir.join(clean_ident(&item_mod.ident))
                    };
                    // Path attributes inside an inline module are resolved
                    // relative to that module's directory, not the parent file.
                    collect_items(
                        inline_items,
                        &child_dir,
                        &child_dir,
                        &child_module,
                        visited,
                        out_items,
                    )?;
                } else if let Some(mod_file) =
                    resolve_external_mod_file(&item_mod, current_file_dir, mod_search_dir)
                {
                    collect_items_from_file(&mod_file, false, &child_module, visited, out_items)?;
                } else if !has_any_cfg_attr(&item_mod.attrs) {
                    return Err(Error::MissingModule {
                        module: clean_ident(&item_mod.ident),
                        search_dir: mod_search_dir.to_path_buf(),
                    });
                }
            }
            Item::Fn(_)
            | Item::Struct(_)
            | Item::Enum(_)
            | Item::Union(_)
            | Item::Type(_)
            | Item::Const(_) => {
                out_items.push(CollectedItem {
                    module: module.to_string(),
                    item,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn clean_ident(ident: &Ident) -> String {
    let raw = ident.to_string();
    raw.trim_start_matches("r#").to_string()
}

fn path_to_string(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

fn unwrap_type_wrappers(mut ty: &Type) -> &Type {
    loop {
        match ty {
            Type::Paren(p) => ty = &p.elem,
            Type::Group(g) => ty = &g.elem,
            _ => return ty,
        }
    }
}

fn single_generic_type_arg(args: &PathArguments) -> Option<&Type> {
    if let PathArguments::AngleBracketed(bracketed) = args {
        for arg in &bracketed.args {
            if let GenericArgument::Type(inner) = arg {
                return Some(inner);
            }
        }
    }
    None
}

fn is_pointer_wrapper_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    match segs.as_slice() {
        [last] => last == "Box" || last == "NonNull",
        [a, b, last] => {
            (a == "std" || a == "alloc") && b == "boxed" && last == "Box"
                || (a == "std" || a == "core") && b == "ptr" && last == "NonNull"
        }
        _ => false,
    }
}

fn is_phantom_data_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    matches!(
        segs.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["PhantomData"] | ["std" | "core", "marker", "PhantomData"]
    )
}

fn primitive_align(path: &syn::Path) -> Option<usize> {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    let (last, prefix) = segs.split_last()?;
    if !is_primitive_or_ffi_prefix(prefix) {
        return None;
    }
    let ptr_align = std::mem::align_of::<*const ()>();
    let long_align = if cfg!(all(windows, target_pointer_width = "64")) {
        4
    } else {
        std::mem::align_of::<std::os::raw::c_long>()
    };
    Some(match last.as_str() {
        "bool" | "c_char" | "char" | "c_schar" | "c_uchar" | "i8" | "u8" | "int8_t" | "uint8_t" => {
            1
        }
        "c_short" | "short" | "c_ushort" | "i16" | "u16" | "int16_t" | "uint16_t" => 2,
        "c_int" | "int" | "c_uint" | "i32" | "u32" | "f32" | "c_float" | "float" | "int32_t"
        | "uint32_t" => 4,
        "c_longlong" | "c_ulonglong" | "i64" | "u64" | "f64" | "c_double" | "double"
        | "int64_t" | "uint64_t" => 8,
        "c_long" | "long" | "c_ulong" => long_align,
        "usize" | "isize" | "size_t" | "ptrdiff_t" | "intptr_t" | "uintptr_t" | "c_void"
        | "void" => ptr_align,
        _ => return None,
    })
}

fn type_align(ty: &Type, ctx: &TypeContext<'_>, depth: usize) -> Option<usize> {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return None;
    }
    match unwrap_type_wrappers(ty) {
        Type::Tuple(t) if t.elems.is_empty() => Some(1),
        Type::Array(arr) => type_align(&arr.elem, ctx, depth + 1),
        Type::Ptr(_) | Type::Reference(_) | Type::FnPtr(_) => {
            Some(std::mem::align_of::<*const ()>())
        }
        Type::Path(tp) if tp.qself.is_none() => {
            if is_phantom_data_path(&tp.path) {
                return Some(1);
            }
            if is_pointer_wrapper_path(&tp.path) {
                return Some(std::mem::align_of::<*const ()>());
            }
            if let Some(ident) = tp.path.get_ident() {
                if let Some(aliased) = ctx.lookup_alias(&clean_ident(ident)) {
                    return type_align(aliased, ctx, depth + 1);
                }
            }
            primitive_align(&tp.path)
        }
        _ => None,
    }
}

fn is_zst_field_type(ty: &Type, ctx: &TypeContext<'_>, depth: usize) -> bool {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return false;
    }
    match unwrap_type_wrappers(ty) {
        Type::Tuple(t) => t.elems.is_empty(),
        Type::Array(arr) => {
            format_c_int_expr(&arr.len, ctx, 0).as_deref() == Some("0")
                && type_align(&arr.elem, ctx, depth + 1) == Some(1)
        }
        Type::Path(tp) if tp.qself.is_none() => {
            if is_phantom_data_path(&tp.path) {
                return true;
            }
            if let Some(ident) = tp.path.get_ident() {
                if let Some(aliased) = ctx.lookup_alias(&clean_ident(ident)) {
                    return is_zst_field_type(aliased, ctx, depth + 1);
                }
            }
            false
        }
        _ => false,
    }
}

fn is_option_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    matches!(
        segs.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["Option"] | ["std" | "core", "option", "Option"]
    )
}

fn is_nullable_ffi_inner(ty: &Type, ctx: &TypeContext<'_>, depth: usize) -> bool {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return false;
    }
    match unwrap_type_wrappers(ty) {
        // Raw pointers do not have the nullable-pointer optimization:
        // `Option<*mut T>` must distinguish `None` from `Some(null_mut())`.
        Type::Reference(_) | Type::FnPtr(_) => true,
        Type::Path(tp) if tp.qself.is_none() => {
            if is_pointer_wrapper_path(&tp.path) {
                return true;
            }
            if let Some(ident) = tp.path.get_ident() {
                if let Some(aliased) = ctx.lookup_alias(&clean_ident(ident)) {
                    return is_nullable_ffi_inner(aliased, ctx, depth + 1);
                }
            }
            false
        }
        _ => false,
    }
}

fn resolve_type<'a>(mut ty: &'a Type, ctx: &'a TypeContext<'a>) -> &'a Type {
    let mut visited = HashSet::new();
    for _ in 0..MAX_TYPE_ALIAS_DEPTH {
        ty = unwrap_type_wrappers(ty);
        if let Type::Path(tp) = ty {
            if tp.qself.is_none() && is_option_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        if is_nullable_ffi_inner(inner, ctx, 0) {
                            ty = inner;
                            continue;
                        }
                    }
                }
            }
            if tp.qself.is_none() {
                if let Some(ident) = tp.path.get_ident() {
                    let name = clean_ident(ident);
                    if !ctx.known_types.contains_key(&name) && visited.insert(name.clone()) {
                        if let Some(aliased) = ctx.lookup_alias(&name) {
                            ty = aliased;
                            continue;
                        }
                    }
                }
            }
        }
        return ty;
    }
    ty
}

fn is_primitive_or_ffi_prefix(prefix: &[String]) -> bool {
    matches!(
        prefix
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        [] | ["libc"]
            | ["std" | "core", "ffi"]
            | ["std" | "core", "os", "raw"]
            | ["std" | "core", "os", _, "raw"]
            | ["std" | "core", "primitive"]
    )
}

fn map_known_scalar_type(path: &syn::Path) -> Option<&'static str> {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    let (last, prefix) = segs.split_last()?;
    if !is_primitive_or_ffi_prefix(prefix) {
        return None;
    }

    let mapped = match last.as_str() {
        // Standard C FFI types (`libc`, `std::ffi`, `core::ffi`, `std::os::raw`)
        "c_void" | "void" => "void",
        "c_char" | "char" => "char",
        "c_schar" => "char",
        "c_uchar" => "unsigned char",
        "c_short" | "short" => "short",
        "c_ushort" => "unsigned short",
        "c_int" | "int" => "int",
        "c_uint" => "unsigned int",
        "c_long" | "long" => "long",
        "c_ulong" => "unsigned long",
        "c_longlong" => "long long",
        "c_ulonglong" => "unsigned long long",
        "c_float" | "float" => "float",
        "c_double" | "double" => "double",

        // Fixed-width & standard C typedefs (`libc`, `std::ffi`, etc.)
        "int8_t" => "char",
        "int16_t" => "short",
        "int32_t" => "int",
        "int64_t" => "long",
        "uint8_t" => "unsigned char",
        "uint16_t" => "unsigned short",
        "uint32_t" => "unsigned int",
        "uint64_t" => "unsigned long",
        "size_t" => "size_t",
        "ptrdiff_t" => "ptrdiff_t",
        "intptr_t" => "intptr_t",
        "uintptr_t" => "uintptr_t",

        // Native Rust primitive types
        "bool" => "bool",
        "f32" => "float",
        "f64" => "double",
        "i8" => "signed char",
        "u8" => "unsigned char",
        "i16" => "short",
        "u16" => "unsigned short",
        "i32" => "int",
        "u32" => "unsigned int",
        "i64" => "long long",
        "u64" => "unsigned long long",
        "isize" => "ptrdiff_t",
        "usize" => "size_t",
        _ => return None,
    };

    Some(mapped)
}

fn format_ptr_type(inner: String, is_const: bool) -> String {
    if !is_const {
        format!("{inner}*")
    } else if inner.ends_with('*') {
        format!("{inner} const*")
    } else if inner.starts_with("const ") {
        format!("{inner}*")
    } else {
        format!("const {inner}*")
    }
}

fn named_type_to_c(
    ident: &str,
    kind: ReprCKind,
    ctx: &TypeContext<'_>,
    in_pointer: bool,
    in_fn_ptr: bool,
) -> Option<String> {
    let defined = ctx.defined_types.contains(ident);
    if !defined {
        if in_pointer || in_fn_ptr {
            if let Some(kw) = kind.c_keyword() {
                return Some(format!("{kw} {ident}"));
            }
            if kind == ReprCKind::Enum {
                return Some(format!("enum {ident}"));
            }
        } else if ctx.current_name != Some(ident) {
            return None;
        }
    }
    Some(ident.to_string())
}

fn type_to_c(
    ty: &Type,
    ctx: &TypeContext<'_>,
    in_pointer: bool,
    in_fn_ptr: bool,
) -> Option<String> {
    let ty = resolve_type(ty, ctx);
    match ty {
        Type::Tuple(t) if t.elems.is_empty() => Some("void".to_string()),
        Type::Never(_) => Some("void".to_string()),
        Type::Ptr(ptr) => {
            let inner = type_to_c(&ptr.elem, ctx, true, in_fn_ptr)?;
            let is_const = matches!(ptr.mutability, PointerMutability::Const(_));
            Some(format_ptr_type(inner, is_const))
        }
        Type::Reference(reference) => {
            let inner = type_to_c(&reference.elem, ctx, true, in_fn_ptr)?;
            let is_const = reference.mutability.is_none();
            Some(format_ptr_type(inner, is_const))
        }
        Type::Path(tp) if tp.qself.is_none() => {
            if is_option_path(&tp.path) {
                eprintln!(
                    "Skipping unsupported Option type `{}`: raw-pointer Options are not a nullable ABI",
                    path_to_string(&tp.path)
                );
                return None;
            }
            if is_pointer_wrapper_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        return Some(format!("{}*", type_to_c(inner, ctx, true, in_fn_ptr)?));
                    }
                }
            }

            if let Some(last) = tp.path.segments.last() {
                let ident = clean_ident(&last.ident);
                if let Some(&kind) = ctx.known_types.get(&ident) {
                    return named_type_to_c(&ident, kind, ctx, in_pointer, in_fn_ptr);
                }
            }

            if let Some(c_name) = map_known_scalar_type(&tp.path) {
                return Some(c_name.to_string());
            }

            let raw = path_to_string(&tp.path);
            eprintln!("Could not find C equivalent for {raw}, using void*");
            Some("void*".to_string())
        }
        Type::FnPtr(fn_ptr) => format_fn_ptr(fn_ptr, None, ctx),
        _ => {
            eprintln!("Unsupported Rust type in FFI signature, using void*");
            Some("void*".to_string())
        }
    }
}

fn is_simple_c_int_token(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

fn format_c_int_expr(expr: &Expr, ctx: &TypeContext<'_>, depth: usize) -> Option<String> {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return None;
    }
    match expr {
        Expr::Lit(expr_lit) => match &expr_lit.lit {
            Lit::Int(int_lit) => Some(int_lit.base10_digits().to_string()),
            _ => None,
        },
        Expr::Path(expr_path) if expr_path.qself.is_none() => {
            let ident = expr_path.path.get_ident().map(clean_ident)?;
            if let Some(const_expr) = ctx.lookup_const(&ident) {
                let expanded = format_c_int_expr(const_expr, ctx, depth + 1)?;
                if is_simple_c_int_token(&expanded) {
                    Some(expanded)
                } else {
                    Some(format!("({expanded})"))
                }
            } else {
                Some(ident)
            }
        }
        Expr::Paren(paren) => {
            format_c_int_expr(&paren.expr, ctx, depth + 1).map(|inner| format!("({inner})"))
        }
        Expr::Group(group) => format_c_int_expr(&group.expr, ctx, depth + 1),
        Expr::Unary(unary) => match unary.op {
            UnOp::Neg(_) => format_c_int_expr(&unary.expr, ctx, depth + 1).map(|inner| {
                if is_simple_c_int_token(&inner) {
                    format!("-{inner}")
                } else {
                    format!("-({inner})")
                }
            }),
            _ => None,
        },
        Expr::Binary(bin) => {
            let op = match bin.op {
                BinOp::Add(_) => "+",
                BinOp::Sub(_) => "-",
                BinOp::Mul(_) => "*",
                BinOp::Div(_) => "/",
                BinOp::Rem(_) => "%",
                BinOp::Shl(_) => "<<",
                BinOp::Shr(_) => ">>",
                _ => return None,
            };
            let left = format_c_int_expr(&bin.left, ctx, depth + 1)?;
            let right = format_c_int_expr(&bin.right, ctx, depth + 1)?;
            Some(format!("{left} {op} {right}"))
        }
        _ => None,
    }
}

fn is_postfix_type(ty: &Type, ctx: &TypeContext<'_>) -> bool {
    // Only arrays need extra parentheses around a pointer declarator
    // (`int (*p)[4]`). Function-pointer formatting already wraps `(*name)`.
    matches!(resolve_type(ty, ctx), Type::Array(_))
}

fn wrap_pointer_declarator(
    name: Option<&str>,
    pointee_is_const: bool,
    needs_parens: bool,
) -> String {
    let n = name.unwrap_or("");
    let star = if pointee_is_const { "const *" } else { "*" };
    if needs_parens {
        if n.is_empty() {
            format!("({star})")
        } else {
            format!("({star}{n})")
        }
    } else if n.is_empty() {
        star.to_string()
    } else {
        format!("{star} {n}")
    }
}

fn format_fn_ptr_params(fn_ptr: &TypeFnPtr, ctx: &TypeContext<'_>) -> Option<String> {
    let mut parts = Vec::new();
    for arg in &fn_ptr.inputs {
        let arg_name = arg.name.as_ref().map(|(id, _)| clean_ident(id));
        parts.push(format_c_decl(&arg.ty, arg_name.as_deref(), ctx, true)?);
    }
    if fn_ptr.variadic.is_some() {
        parts.push("...".to_string());
    }
    Some(parts.join(", "))
}

fn format_fn_ptr(fn_ptr: &TypeFnPtr, name: Option<&str>, ctx: &TypeContext<'_>) -> Option<String> {
    let ret = return_type_to_c(&fn_ptr.output, ctx, true)?;
    let params = format_fn_ptr_params(fn_ptr, ctx)?;
    let star_name = match name {
        Some(n) => {
            let n = if let Some(idx) = n.find('(') {
                format!(
                    "{}{}",
                    n[..idx].split_whitespace().collect::<Vec<_>>().join(""),
                    &n[idx..]
                )
            } else {
                n.split_whitespace().collect::<Vec<_>>().join("")
            };
            format!("(*{n})")
        }
        None => "(*)".to_string(),
    };
    Some(format!("{ret} {star_name}({params})"))
}

fn is_c_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {
            chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
        }
        _ => false,
    }
}

fn format_c_decl(
    ty: &Type,
    name: Option<&str>,
    ctx: &TypeContext<'_>,
    in_fn_ptr: bool,
) -> Option<String> {
    format_c_decl_resolved(resolve_type(ty, ctx), name, ctx, in_fn_ptr)
}

fn format_c_decl_resolved(
    ty: &Type,
    name: Option<&str>,
    ctx: &TypeContext<'_>,
    in_fn_ptr: bool,
) -> Option<String> {
    match ty {
        Type::Array(TypeArray { elem, len, .. }) => {
            let mut dims = Vec::new();
            let mut current_elem = elem.as_ref();
            let Some(first_dim) = format_c_int_expr(len, ctx, 0) else {
                eprintln!("Unsupported array length expression in FFI signature, using void*");
                return Some(match name {
                    Some(n) => format!("void* {n}"),
                    None => "void*".to_string(),
                });
            };
            dims.push(format!("[{first_dim}]"));
            loop {
                let resolved_elem = resolve_type(current_elem, ctx);
                let Type::Array(inner) = resolved_elem else {
                    current_elem = resolved_elem;
                    break;
                };
                let Some(dim) = format_c_int_expr(&inner.len, ctx, 0) else {
                    eprintln!("Unsupported array length expression in FFI signature, using void*");
                    return Some(match name {
                        Some(n) => format!("void* {n}"),
                        None => "void*".to_string(),
                    });
                };
                dims.push(format!("[{dim}]"));
                current_elem = inner.elem.as_ref();
            }
            let dims_str = dims.concat();
            let decl = match name {
                Some(n) => format!("{n}{dims_str}"),
                None => dims_str,
            };
            format_c_decl(current_elem, Some(&decl), ctx, in_fn_ptr)
        }
        Type::FnPtr(fn_ptr) => format_fn_ptr(fn_ptr, name, ctx),
        Type::Ptr(ptr) => {
            let is_const = matches!(ptr.mutability, PointerMutability::Const(_));
            let wrapped = wrap_pointer_declarator(name, is_const, is_postfix_type(&ptr.elem, ctx));
            format_c_decl(&ptr.elem, Some(&wrapped), ctx, in_fn_ptr)
        }
        Type::Reference(reference) => {
            let is_const = reference.mutability.is_none();
            let wrapped =
                wrap_pointer_declarator(name, is_const, is_postfix_type(&reference.elem, ctx));
            format_c_decl(&reference.elem, Some(&wrapped), ctx, in_fn_ptr)
        }
        Type::Path(tp) if tp.qself.is_none() && is_pointer_wrapper_path(&tp.path) => {
            let last = tp.path.segments.last()?;
            let inner = single_generic_type_arg(&last.arguments)?;
            let wrapped = wrap_pointer_declarator(name, false, is_postfix_type(inner, ctx));
            format_c_decl(inner, Some(&wrapped), ctx, in_fn_ptr)
        }
        _ => {
            let peeled_pointer = name.is_some_and(|n| {
                let n = n.trim();
                n.starts_with('*')
                    || n.starts_with("const *")
                    || n.starts_with("(*")
                    || n.starts_with("(const")
            });
            let c_ty = type_to_c(ty, ctx, peeled_pointer, in_fn_ptr)?;
            let raw = match name {
                Some(n) if !n.is_empty() => format!("{c_ty} {n}"),
                Some(_) | None => c_ty,
            };
            Some(shift_pointer_stars(raw))
        }
    }
}

/// Rewrite `T *name` / `T const *name` into the existing `T* name` / `const T* name` style
/// when the declarator is a plain identifier (not a function or array declarator).
fn split_trailing_name(decl: &str) -> Option<(&str, &str)> {
    let decl = decl.trim();
    if decl.ends_with(')') {
        let mut depth = 0i32;
        let bytes = decl.as_bytes();
        let mut open = None;
        for (i, &b) in bytes.iter().enumerate().rev() {
            match b {
                b')' => depth += 1,
                b'(' => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let open = open?;
        let prefix = &decl[..open];
        let ident_start = prefix
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map(|j| j + 1)
            .unwrap_or(0);
        if ident_start < prefix.len() && is_c_ident(&prefix[ident_start..]) {
            return Some((decl[..ident_start].trim(), &decl[ident_start..]));
        }
        return None;
    }
    let ident_start = decl
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map(|j| j + 1)
        .unwrap_or(0);
    if ident_start < decl.len() && is_c_ident(&decl[ident_start..]) {
        Some((decl[..ident_start].trim(), &decl[ident_start..]))
    } else {
        None
    }
}

fn rewrite_const_pointer_to_array(decl: String) -> String {
    // `*const [T; N]` should be `const T (*name)[N]`, not `T (const *name)[N]`.
    const MARKER: &str = "(const *";
    if let Some(idx) = decl.find(MARKER) {
        let base = decl[..idx].trim();
        let rest = decl[idx + MARKER.len()..].trim_start();
        if base.starts_with("const ") {
            format!("{base} (*{rest}")
        } else {
            format!("const {base} (*{rest}")
        }
    } else {
        decl
    }
}

fn shift_pointer_stars(decl: String) -> String {
    let decl = rewrite_const_pointer_to_array(decl);
    // Leave function-pointer and pointer-to-array declarators (`(*p)`, `(*p)[4]`) alone.
    if decl.contains("(*") || decl.contains("(const") {
        return decl;
    }
    let Some((ty, name)) = split_trailing_name(&decl) else {
        return decl;
    };
    let name_ident = name.split('(').next().unwrap_or(name);
    if name_ident.contains('*') {
        return decl;
    }
    let type_tokens: Vec<&str> = ty.split_whitespace().collect();
    if type_tokens.is_empty() {
        return decl;
    }
    let mut parts: Vec<String> = type_tokens.iter().map(|s| s.to_string()).collect();
    let mut flat = Vec::new();
    for part in &parts {
        let mut s = part.as_str();
        let mut prefix = String::new();
        while let Some(stripped) = s.strip_suffix('*') {
            prefix.insert(0, '*');
            s = stripped;
        }
        if !s.is_empty() {
            flat.push(s.to_string());
        }
        for _ in prefix.chars() {
            flat.push("*".to_string());
        }
    }
    parts = flat;

    // Rewrite east-const on a simple base type (`Item const **`) to west-const
    // (`const Item**`), matching the existing header style.
    if let Some(const_idx) = parts.iter().position(|p| p == "const") {
        let base = &parts[..const_idx];
        let after = &parts[const_idx + 1..];
        if const_idx > 0
            && after.first().is_some_and(|p| p == "*")
            && base.iter().all(|p| p != "*" && p != "const")
        {
            let mut rebuilt = vec!["const".to_string()];
            rebuilt.extend(base.iter().cloned());
            rebuilt.extend(after.iter().cloned());
            parts = rebuilt;
        }
    }

    let mut type_str = String::new();
    for (i, part) in parts.iter().enumerate() {
        if part == "*" {
            type_str.push('*');
        } else if part == "const" {
            if !type_str.is_empty() && !type_str.ends_with('*') && !type_str.ends_with(' ') {
                type_str.push(' ');
            }
            if type_str.ends_with('*') {
                type_str.push(' ');
            }
            type_str.push_str("const");
            if i + 1 < parts.len() && parts[i + 1] != "*" {
                type_str.push(' ');
            }
        } else {
            if !type_str.is_empty() && !type_str.ends_with(' ') {
                type_str.push(' ');
            }
            type_str.push_str(part);
        }
    }
    format!("{type_str} {name}")
}

fn return_type_to_c(output: &ReturnType, ctx: &TypeContext<'_>, in_fn_ptr: bool) -> Option<String> {
    match output {
        ReturnType::Default => Some("void".to_string()),
        ReturnType::Type(_, ty) => type_to_c(ty, ctx, false, in_fn_ptr),
    }
}

#[derive(Default)]
struct TypeDeps {
    value: Vec<String>,
    pointer: Vec<String>,
}

fn collect_type_deps(
    ty: &Type,
    ctx: &TypeContext<'_>,
    in_pointer: bool,
    deps: &mut TypeDeps,
    depth: usize,
) {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return;
    }
    match unwrap_type_wrappers(ty) {
        Type::Array(arr) => collect_type_deps(&arr.elem, ctx, in_pointer, deps, depth + 1),
        Type::Ptr(ptr) => collect_type_deps(&ptr.elem, ctx, true, deps, depth + 1),
        Type::Reference(r) => collect_type_deps(&r.elem, ctx, true, deps, depth + 1),
        Type::FnPtr(fn_ptr) => {
            for arg in &fn_ptr.inputs {
                collect_type_deps(&arg.ty, ctx, true, deps, depth + 1);
            }
            if let ReturnType::Type(_, ret_ty) = &fn_ptr.output {
                collect_type_deps(ret_ty, ctx, true, deps, depth + 1);
            }
        }
        Type::Path(tp) if tp.qself.is_none() => {
            if is_option_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        if is_nullable_ffi_inner(inner, ctx, 0) {
                            collect_type_deps(inner, ctx, true, deps, depth + 1);
                            return;
                        }
                    }
                }
            }
            if is_pointer_wrapper_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        collect_type_deps(inner, ctx, true, deps, depth + 1);
                        return;
                    }
                }
            }
            if let Some(last) = tp.path.segments.last() {
                let ident = clean_ident(&last.ident);
                if ctx.known_types.contains_key(&ident) {
                    if in_pointer {
                        deps.pointer.push(ident);
                    } else {
                        deps.value.push(ident);
                    }
                    return;
                }
                if tp.path.get_ident().is_some() {
                    if let Some(aliased) = ctx.lookup_alias(&ident) {
                        collect_type_deps(aliased, ctx, in_pointer, deps, depth + 1);
                    }
                }
            }
        }
        _ => {}
    }
}

enum ReprCItem<'a> {
    Enum(&'a ItemEnum),
    Struct(&'a ItemStruct),
    Union(&'a ItemUnion),
}

struct ScopedReprCItem<'a> {
    module: String,
    item: ReprCItem<'a>,
}

impl ReprCItem<'_> {
    fn name(&self) -> String {
        match self {
            ReprCItem::Enum(it) => clean_ident(&it.ident),
            ReprCItem::Struct(it) => clean_ident(&it.ident),
            ReprCItem::Union(it) => clean_ident(&it.ident),
        }
    }

    fn deps(&self, ctx: &TypeContext<'_>) -> TypeDeps {
        let mut deps = TypeDeps::default();
        match self {
            ReprCItem::Enum(_) => {}
            ReprCItem::Struct(it) => {
                if let Fields::Named(fields) = &it.fields {
                    for field in &fields.named {
                        if !is_zst_field_type(&field.ty, ctx, 0) {
                            collect_type_deps(&field.ty, ctx, false, &mut deps, 0);
                        }
                    }
                }
            }
            ReprCItem::Union(it) => {
                for field in &it.fields.named {
                    if !is_zst_field_type(&field.ty, ctx, 0) {
                        collect_type_deps(&field.ty, ctx, false, &mut deps, 0);
                    }
                }
            }
        }
        deps
    }
}

/// Orders `#[repr(C)]` items so hard value dependencies always precede their
/// dependents, while preferring to place pointer targets (and enums) earlier
/// whenever doing so does not conflict with value dependencies.
fn order_repr_c_items<'a>(
    items: Vec<ScopedReprCItem<'a>>,
    known_types: &HashMap<String, ReprCKind>,
    type_aliases: &'a HashMap<String, HashMap<String, &'a Type>>,
    const_exprs: &'a HashMap<String, HashMap<String, &'a Expr>>,
) -> Vec<ScopedReprCItem<'a>> {
    let n = items.len();
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        name_to_idx.entry(item.item.name()).or_insert(idx);
    }

    let defined_types = HashSet::new();
    let mut hard_in_degree = vec![0usize; n];
    let mut hard_dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut soft_deps: Vec<HashSet<usize>> = vec![HashSet::new(); n];

    for (idx, item) in items.iter().enumerate() {
        let ctx = TypeContext {
            known_types,
            defined_types: &defined_types,
            type_aliases,
            const_exprs,
            module: &item.module,
            current_name: None,
        };
        let deps = item.item.deps(&ctx);
        let mut seen_hard = HashSet::new();
        for dep in deps.value {
            if let Some(&dep_idx) = name_to_idx.get(&dep) {
                if dep_idx != idx && seen_hard.insert(dep_idx) {
                    hard_in_degree[idx] += 1;
                    hard_dependents[dep_idx].push(idx);
                }
            }
        }
        for dep in deps.pointer {
            if let Some(&dep_idx) = name_to_idx.get(&dep) {
                if dep_idx != idx {
                    soft_deps[idx].insert(dep_idx);
                }
            }
        }
    }

    let mut emitted = vec![false; n];
    let mut order = Vec::with_capacity(n);

    while order.len() < n {
        let mut chosen = None;

        // First prefer an item with all hard and soft pointer dependencies satisfied.
        for idx in 0..n {
            if !emitted[idx]
                && hard_in_degree[idx] == 0
                && soft_deps[idx].iter().all(|&d| emitted[d])
            {
                chosen = Some(idx);
                break;
            }
        }

        // Next pick any item with all hard value dependencies satisfied.
        if chosen.is_none() {
            for idx in 0..n {
                if !emitted[idx] && hard_in_degree[idx] == 0 {
                    chosen = Some(idx);
                    break;
                }
            }
        }

        // Fallback in case of an unresolvable value cycle.
        if chosen.is_none() {
            chosen = (0..n).find(|&idx| !emitted[idx]);
        }

        let Some(idx) = chosen else {
            break;
        };

        emitted[idx] = true;
        order.push(idx);
        for &dependent in &hard_dependents[idx] {
            hard_in_degree[dependent] = hard_in_degree[dependent].saturating_sub(1);
        }
    }

    let mut slots: Vec<Option<ScopedReprCItem<'a>>> = items.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .collect()
}

fn format_layout_prefix(kind: &str, typename: &str, attrs: &[Attribute]) -> Option<String> {
    let info = parse_repr_c_info(attrs).unwrap_or_default();
    match info.attribute() {
        Some(attr) if attr.is_empty() => Some(format!("{kind} {typename}")),
        Some(attr) => Some(format!("{kind} {attr} {typename}")),
        None => {
            eprintln!(
                "Skipping #[repr(C)] {kind} `{typename}`: packed(N) or an explicit integer representation cannot be emitted as a compatible C layout"
            );
            None
        }
    }
}

fn format_enum_declaration(item: &ItemEnum, ctx: &TypeContext<'_>) -> Option<String> {
    if !item.generics.params.is_empty() {
        eprintln!(
            "Skipping generic #[repr(C)] enum `{}`: C does not support generics",
            item.ident
        );
        return None;
    }

    let typename = clean_ident(&item.ident);
    let prefix = format_layout_prefix("enum", &typename, &item.attrs)?;
    if item.variants.is_empty() {
        eprintln!("Skipping uninhabited #[repr(C)] enum `{typename}`: C enums cannot be empty");
        return None;
    }

    let mut variants = Vec::new();
    for variant in &item.variants {
        if !matches!(variant.fields, Fields::Unit) {
            eprintln!(
                "Skipping #[repr(C)] enum `{typename}`: variant `{}` carries fields",
                variant.ident
            );
            return None;
        }
        let v_name = clean_ident(&variant.ident);
        if let Some((_, expr)) = &variant.discriminant {
            let Some(val) = format_c_int_expr(expr, ctx, 0) else {
                eprintln!(
                    "Skipping #[repr(C)] enum `{typename}`: unsupported discriminant on `{v_name}`"
                );
                return None;
            };
            variants.push(format!("{v_name} = {val}"));
        } else {
            variants.push(v_name);
        }
    }

    Some(format!(
        "typedef {prefix} {{ {} }} {typename};",
        variants.join(", ")
    ))
}

fn format_struct_declaration(item: &ItemStruct, ctx: &TypeContext<'_>) -> Option<String> {
    if !item.generics.params.is_empty() {
        eprintln!(
            "Skipping generic #[repr(C)] struct `{}`: C does not support generics",
            item.ident
        );
        return None;
    }

    let typename = clean_ident(&item.ident);
    let prefix = format_layout_prefix("struct", &typename, &item.attrs)?;
    match &item.fields {
        Fields::Unit => Some(format!("typedef {prefix} {typename};")),
        Fields::Unnamed(fields) => {
            let has_non_zst = fields
                .unnamed
                .iter()
                .any(|f| !is_zst_field_type(&f.ty, ctx, 0));
            if has_non_zst {
                eprintln!(
                    "Skipping #[repr(C)] tuple struct `{typename}`: C structs require named fields"
                );
                None
            } else {
                Some(format!("typedef {prefix} {typename};"))
            }
        }
        Fields::Named(fields) => {
            let non_zst_fields: Vec<_> = fields
                .named
                .iter()
                .filter(|f| !is_zst_field_type(&f.ty, ctx, 0))
                .collect();

            if non_zst_fields.is_empty() {
                return Some(format!("typedef {prefix} {typename};"));
            }

            let mut decl = format!("typedef {prefix} {{ ");
            for field in non_zst_fields {
                if let Some(ident) = &field.ident {
                    let field_name = clean_ident(ident);
                    let field_decl = format_c_decl(&field.ty, Some(&field_name), ctx, false)?;
                    decl.push_str(&field_decl);
                    decl.push_str("; ");
                }
            }
            decl.push_str(&format!("}} {typename};"));
            Some(decl)
        }
    }
}

fn format_union_declaration(item: &ItemUnion, ctx: &TypeContext<'_>) -> Option<String> {
    if !item.generics.params.is_empty() {
        eprintln!(
            "Skipping generic #[repr(C)] union `{}`: C does not support generics",
            item.ident
        );
        return None;
    }

    let typename = clean_ident(&item.ident);
    let prefix = format_layout_prefix("union", &typename, &item.attrs)?;
    let non_zst_fields: Vec<_> = item
        .fields
        .named
        .iter()
        .filter(|f| !is_zst_field_type(&f.ty, ctx, 0))
        .collect();
    if non_zst_fields.is_empty() {
        eprintln!("Skipping empty #[repr(C)] union `{typename}`: C unions require members");
        return None;
    }

    let mut decl = format!("typedef {prefix} {{ ");
    for field in non_zst_fields {
        if let Some(ident) = &field.ident {
            let field_name = clean_ident(ident);
            let field_decl = format_c_decl(&field.ty, Some(&field_name), ctx, false)?;
            decl.push_str(&field_decl);
            decl.push_str("; ");
        }
    }
    decl.push_str(&format!("}} {typename};"));
    Some(decl)
}

fn is_array_type(ty: &Type, ctx: &TypeContext<'_>) -> bool {
    matches!(resolve_type(ty, ctx), Type::Array(_))
}

fn format_fn_declaration(item: &ItemFn, ctx: &TypeContext<'_>) -> Option<String> {
    if !item.sig.generics.params.is_empty() {
        eprintln!(
            "Skipping generic #[no_mangle] function `{}`: C does not support generics",
            item.sig.ident
        );
        return None;
    }

    let fn_name = clean_ident(&item.sig.ident);
    let mut params = Vec::new();
    for (idx, input) in item.sig.inputs.iter().enumerate() {
        if let FnArg::Typed(pat_type) = input {
            if is_array_type(&pat_type.ty, ctx) {
                eprintln!(
                    "Skipping #[no_mangle] function `{fn_name}`: array-valued parameters are not ABI-compatible with C"
                );
                return None;
            }
            let param_name = match pat_type.pat.as_ref() {
                Pat::Ident(pat_ident) => clean_ident(&pat_ident.ident),
                _ => format!("arg{idx}"),
            };
            let Some(param) = format_c_decl(&pat_type.ty, Some(&param_name), ctx, false) else {
                eprintln!(
                    "Skipping #[no_mangle] function `{fn_name}`: parameter `{param_name}` uses an unsupported or unemitted type"
                );
                return None;
            };
            params.push(param);
        }
    }

    if item.sig.variadic.is_some() {
        params.push("...".to_string());
    }

    let params_str = params.join(", ");
    let fn_declarator = format!("{fn_name}({params_str})");

    if let ReturnType::Type(_, ret_ty) = &item.sig.output {
        let Some(decl) = format_c_decl(ret_ty, Some(&fn_declarator), ctx, false) else {
            eprintln!(
                "Skipping #[no_mangle] function `{fn_name}`: return type is unsupported or was not emitted"
            );
            return None;
        };
        return Some(format!("extern {decl};"));
    }

    Some(format!("extern void {fn_declarator};"))
}

/// Parses `input_src` and its submodules, returning C declarations for
/// `#[repr(C)]` types and `#[no_mangle]` / `#[unsafe(no_mangle)]` functions.
///
/// # Errors
///
/// Returns [`Error::Io`] if reading fails, [`Error::Parse`] on syntax errors,
/// or [`Error::MissingModule`] if a `mod <name>;` file can't be found.
///
/// # Example
///
/// ```
/// use std::fs;
///
/// let dir = std::env::temp_dir().join("genbind_doctest_try_get");
/// fs::create_dir_all(&dir).unwrap();
/// let src = dir.join("lib.rs");
/// fs::write(&src, "#[unsafe(no_mangle)] pub extern \"C\" fn ping() -> i32 { 1 }").unwrap();
///
/// let decls = genbind::try_get_c_declarations(&src).unwrap();
/// assert_eq!(decls, vec!["extern int ping();"]);
///
/// let _ = fs::remove_dir_all(&dir);
/// ```
pub fn try_get_c_declarations(input_src: &Path) -> Result<Vec<String>, Error> {
    let mut visited = HashSet::new();
    let mut all_items = Vec::new();
    collect_items_from_file(input_src, true, "", &mut visited, &mut all_items)?;

    let mut known_types = HashMap::new();
    let mut type_aliases: HashMap<String, HashMap<String, &Type>> = HashMap::new();
    let mut const_exprs: HashMap<String, HashMap<String, &Expr>> = HashMap::new();
    let mut repr_c_items = Vec::new();
    let mut no_mangle_fns: Vec<(&ItemFn, String)> = Vec::new();

    for collected in &all_items {
        match &collected.item {
            Item::Enum(it) if has_repr_c_attr(&it.attrs) => {
                known_types.insert(clean_ident(&it.ident), ReprCKind::Enum);
                repr_c_items.push(ScopedReprCItem {
                    module: collected.module.clone(),
                    item: ReprCItem::Enum(it),
                });
            }
            Item::Struct(it) if has_repr_c_attr(&it.attrs) => {
                known_types.insert(clean_ident(&it.ident), ReprCKind::Struct);
                repr_c_items.push(ScopedReprCItem {
                    module: collected.module.clone(),
                    item: ReprCItem::Struct(it),
                });
            }
            Item::Union(it) if has_repr_c_attr(&it.attrs) => {
                known_types.insert(clean_ident(&it.ident), ReprCKind::Union);
                repr_c_items.push(ScopedReprCItem {
                    module: collected.module.clone(),
                    item: ReprCItem::Union(it),
                });
            }
            Item::Type(it) if it.generics.params.is_empty() => {
                type_aliases
                    .entry(collected.module.clone())
                    .or_default()
                    .insert(clean_ident(&it.ident), it.ty.as_ref());
            }
            Item::Const(it) if it.generics.params.is_empty() => {
                const_exprs
                    .entry(collected.module.clone())
                    .or_default()
                    .insert(clean_ident(&it.ident), it.expr.as_ref());
            }
            Item::Fn(it) if has_no_mangle_attr(&it.attrs) => {
                no_mangle_fns.push((it, collected.module.clone()));
            }
            _ => {}
        }
    }

    let mut defined_types = HashSet::new();
    let mut c_declarations = Vec::new();

    for scoped in order_repr_c_items(repr_c_items, &known_types, &type_aliases, &const_exprs) {
        let item_name = scoped.item.name();
        let ctx = TypeContext {
            known_types: &known_types,
            defined_types: &defined_types,
            type_aliases: &type_aliases,
            const_exprs: &const_exprs,
            module: &scoped.module,
            current_name: Some(&item_name),
        };
        let decl = match scoped.item {
            ReprCItem::Enum(it) => format_enum_declaration(it, &ctx),
            ReprCItem::Struct(it) => format_struct_declaration(it, &ctx),
            ReprCItem::Union(it) => format_union_declaration(it, &ctx),
        };
        if let Some(d) = decl {
            defined_types.insert(item_name);
            c_declarations.push(d);
        }
    }

    for (fn_item, module) in no_mangle_fns {
        let ctx = TypeContext {
            known_types: &known_types,
            defined_types: &defined_types,
            type_aliases: &type_aliases,
            const_exprs: &const_exprs,
            module: &module,
            current_name: None,
        };
        if let Some(d) = format_fn_declaration(fn_item, &ctx) {
            c_declarations.push(d);
        }
    }

    Ok(c_declarations)
}

/// Convenience wrapper around [`try_get_c_declarations`] that panics on error.
///
/// # Panics
///
/// Panics if `input_src` does not exist or cannot be parsed.
pub fn get_c_declarations(input_src: &Path) -> Vec<String> {
    if !input_src.exists() {
        panic!("{} does not exist", input_src.display());
    }
    try_get_c_declarations(input_src).unwrap_or_else(|e| panic!("{e}"))
}

/// Generates C declarations from `input_path` and writes them to `output_path`.
///
/// # Errors
///
/// Returns [`Error`] if reading/parsing `input_path` fails or if writing to
/// `output_path` fails.
///
/// # Example
///
/// ```
/// use std::fs;
///
/// let dir = std::env::temp_dir().join("genbind_doctest_try_write");
/// fs::create_dir_all(&dir).unwrap();
/// let src = dir.join("lib.rs");
/// let header = dir.join("out.h");
/// fs::write(&src, "#[unsafe(no_mangle)] pub extern \"C\" fn hello() {}").unwrap();
///
/// genbind::try_write_c_header(&src, &header).unwrap();
/// let content = fs::read_to_string(&header).unwrap();
/// assert_eq!(content.trim(), "extern void hello();");
///
/// let _ = fs::remove_dir_all(&dir);
/// ```
pub fn try_write_c_header(input_path: &Path, output_path: &Path) -> Result<(), Error> {
    let declarations = try_get_c_declarations(input_path)?;
    let out_file = File::create(output_path).map_err(|source| Error::Io {
        path: output_path.to_path_buf(),
        source,
    })?;
    let mut writer = BufWriter::new(out_file);

    for c_declaration in declarations {
        writeln!(writer, "{c_declaration}").map_err(|source| Error::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
    }

    writer.flush().map_err(|source| Error::Io {
        path: output_path.to_path_buf(),
        source,
    })
}

/// Convenience wrapper around [`try_write_c_header`] that panics on error.
///
/// # Panics
///
/// Panics if `input_path` does not exist or reading/writing fails.
pub fn write_c_header(input_path: &Path, output_path: &Path) {
    if !input_path.exists() {
        panic!("{} does not exist", input_path.display());
    }
    try_write_c_header(input_path, output_path).unwrap_or_else(|e| panic!("{e}"));
}

#[cfg(test)]
mod tests {
    use crate::{Error, get_c_declarations, try_get_c_declarations, try_write_c_header};
    use std::path::{Path, PathBuf};

    // The test_module is declared here to ensure the contents of test_module.rs compile.
    // test.rs can not be included here since it declares test_module.
    mod test_module;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("genbind_unit_{}_{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn it_works() {
        // Since test.rs includes test_module.rs, both will be scanned.
        let declarations: Vec<String> = get_c_declarations(Path::new("src/tests/test.rs"));
        // Ensure code in top-level test.rs file is scanned.
        assert!(declarations.contains(&String::from("extern void simple();")));
        // Make sure only non-mangled functions are reported.
        assert!(!declarations.contains(&String::from("extern void mangled();")));

        // Make sure non repr(C) structures are not processed.
        assert!(!declarations.contains(&String::from(
            "typedef struct StructNoReprC { bool data1; int data2; } StructWithReprC;",
        )));
        assert!(!declarations.contains(&String::from(
            "typedef enum EnumNoReprC { OPTION1, OPTION2, OPTION3, OPTION4, OPTION5 } EnumWithReprC;"
        )));

        // Check structs and enums with #[repr(C)].
        assert!(declarations.contains(&String::from(
            "typedef struct StructWithReprC { bool data1; int data2; } StructWithReprC;",
        )));
        assert!(declarations.contains(&String::from(
            "typedef enum EnumWithReprC { OPTION1, OPTION2, OPTION3, OPTION4, OPTION5 } EnumWithReprC;"
        )));
        // Check nested structs with #[repr(C)].
        assert!(declarations.contains(&String::from(
            "typedef struct NestedWithReprC { double amount; StructWithReprC nested_struct; EnumWithReprC nested_enum; } NestedWithReprC;"
        )));
        // Struct with pointers to pointers.
        assert!(declarations.contains(&String::from(
            "typedef struct NestedWithPointerToType { const float* const_value_ptr; float* mut_value_ptr; StructWithReprC* nested_struct_ptr; EnumWithReprC* nested_enum_ptr; StructWithReprC** nested_struct_ptr_ptr; StructWithReprC*** nested_struct_ptr_ptr_ptr; } NestedWithPointerToType;"
        )));

        // Check function declarations.
        assert!(declarations.contains(&String::from("extern void with_unsafe_keyword();")));
        assert!(
            declarations.contains(&String::from("extern void with_int_parameter(int number);"))
        );
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_schar_t_parameter(char p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_float_t_parameter(float p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_double_t_parameter(double p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_char_t_parameter(char p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_short_t_parameter(short p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_int_t_parameter(int p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_long_t_parameter(long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_longlong_t_parameter(long long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_uchar_t_parameter(unsigned char p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_ushort_t_parameter(unsigned short p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_uint_t_parameter(unsigned int p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_ulong_t_parameter(unsigned long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcc_ulonglong_t_parameter(unsigned long long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint8_t_parameter(char p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint16_t_parameter(short p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint32_t_parameter(int p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint64_t_parameter(long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcuint8_t_parameter(unsigned char p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcuint16_t_parameter(unsigned short p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcuint32_t_parameter(unsigned int p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcuint64_t_parameter(unsigned long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_const_char_ptr(const char* c_str);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_two_parameters(int i, long l);",
        )));
        assert!(declarations.contains(&String::from("extern bool with_bool_return_type();")));
        assert!(declarations.contains(&String::from("extern int with_int_return_type();")));
        // repr(C) struct pointers as parameters.
        assert!(declarations.contains(&String::from(
            "extern void with_struct_ptr_parameter(StructWithReprC* struct_struct_ptr, StructWithReprC** nested_struct_ptr_ptr);"
        )));
        // Boxed struct pointer (allocated on heap by std::boxed::Box<T>).
        assert!(declarations.contains(&String::from(
            "extern StructWithReprC* new_struct_on_heap();",
        )));
    }

    #[test]
    fn modern_rust_2024_ffi_features() {
        let dir = TempDir::new("modern_2024");
        let entry = dir.path().join("lib.rs");
        std::fs::write(
            &entry,
            r#"
use core::ffi::{c_char, c_int, c_void};
use core::marker::PhantomData;
use core::ptr::NonNull;

pub type ByteBuf = [u8; 8];
pub type StatusCallback = Option<extern "C" fn(code: i32, msg: *const c_char) -> i32>;

#[unsafe(no_mangle)]
pub extern "C" fn take_later_struct(p: *mut LaterStruct, opt: Option<Box<LaterStruct>>) -> () {
    let _ = (p, opt);
}

#[repr(C)]
pub struct OpaqueHandle {
    _private: [u8; 0],
    _marker: PhantomData<*mut u8>,
}

#[repr(C)]
pub struct UnitOpaque;

#[repr(C, align(8))]
pub struct LaterStruct {
    pub tag: c_int,
    pub bytes: [u8; 16],
    pub alias_buf: ByteBuf,
    pub expr_buf: [u8; 2 * 4],
    pub matrix: [[i32; 4]; 2],
    pub callback: StatusCallback,
    pub _marker: PhantomData<*const c_void>,
}

#[repr(C)]
pub union ValueUnion {
    pub as_i64: i64,
    pub as_u64: u64,
    pub as_f64: f64,
}

#[repr(C)]
pub enum StatusCode {
    Ok = 0,
    Invalid = -1,
    Retry = 42,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn process_scalars(
    a: i8,
    b: u16,
    c: i32,
    d: u32,
    e: i64,
    f: u64,
    g: f32,
    h: f64,
    len: usize,
    diff: isize,
    ctx: *mut c_void,
    handle: NonNull<OpaqueHandle>,
    _: std::ffi::c_double,
) -> Option<&'static LaterStruct> {
    let _ = (a, b, c, d, e, f, g, h, len, diff, ctx, handle);
    None
}

#[unsafe(no_mangle)]
pub extern "C" fn const_ptr_chain(p: *const *const std::ffi::c_char) {
    let _ = p;
}

#[unsafe(no_mangle)]
pub extern "C" fn return_callback(seed: i32) -> Option<extern "C" fn(i32) -> i32> {
    let _ = seed;
    None
}

#[unsafe(no_mangle)]
pub extern "C" fn variadic_log(fmt: *const c_char, ...) {
    let _ = fmt;
}

#[cfg(test)]
mod tests {
    #[unsafe(no_mangle)]
    pub extern "C" fn should_be_excluded() {}
}

#[cfg(all(test, target_os = "windows"))]
mod win_tests {
    #[unsafe(no_mangle)]
    pub extern "C" fn should_also_be_excluded() {}
}
"#,
        )
        .unwrap();

        let decls = get_c_declarations(&entry);

        // Types are emitted before functions, even when defined later in the source file.
        let struct_idx = decls
            .iter()
            .position(|d| d.contains("LaterStruct {") && d.starts_with("typedef struct"))
            .expect("LaterStruct declaration missing");
        let fn_idx = decls
            .iter()
            .position(|d| d.contains("take_later_struct"))
            .expect("take_later_struct declaration missing");
        assert!(struct_idx < fn_idx);

        assert!(decls.contains(&String::from("typedef struct OpaqueHandle OpaqueHandle;")));
        assert!(decls.contains(&String::from("typedef struct UnitOpaque UnitOpaque;")));
        assert!(decls.contains(&String::from(
            "typedef struct __attribute__((aligned(8))) LaterStruct { int tag; unsigned char bytes[16]; unsigned char alias_buf[8]; unsigned char expr_buf[2 * 4]; int matrix[2][4]; int (*callback)(int code, const char* msg); } LaterStruct;"
        )));
        assert!(decls.contains(&String::from(
            "typedef union ValueUnion { long long as_i64; unsigned long long as_u64; double as_f64; } ValueUnion;"
        )));
        assert!(decls.contains(&String::from(
            "typedef enum StatusCode { Ok = 0, Invalid = -1, Retry = 42 } StatusCode;"
        )));
        assert!(decls.contains(&String::from(
            "extern void take_later_struct(LaterStruct* p, LaterStruct* opt);"
        )));
        assert!(decls.contains(&String::from(
            "extern const LaterStruct* process_scalars(signed char a, unsigned short b, int c, unsigned int d, long long e, unsigned long long f, float g, double h, size_t len, ptrdiff_t diff, void* ctx, OpaqueHandle* handle, double arg12);"
        )));
        assert!(decls.contains(&String::from(
            "extern void const_ptr_chain(const char* const* p);"
        )));
        assert!(decls.contains(&String::from(
            "extern int (*return_callback(int seed))(int);"
        )));
        assert!(decls.contains(&String::from(
            "extern void variadic_log(const char* fmt, ...);"
        )));
        assert!(!decls.iter().any(|d| d.contains("should_be_excluded")));
        assert!(!decls.iter().any(|d| d.contains("should_also_be_excluded")));
    }

    #[test]
    fn self_and_mutually_recursive_structs_and_forward_pointers() {
        let dir = TempDir::new("cycles");
        let entry = dir.path().join("lib.rs");
        std::fs::write(
            &entry,
            r#"
#[repr(C)]
pub struct Node {
    pub value: i32,
    pub next: *mut Node,
}

#[repr(C)]
pub struct OuterFirst {
    pub ptr: *mut InnerLater,
    pub enum_ptr: *const ColorLater,
}

#[repr(C)]
pub struct InnerLater {
    pub x: f64,
}

#[repr(C)]
pub enum ColorLater {
    Red,
    Blue,
}

#[repr(C)]
pub struct CycleA {
    pub b: *mut CycleB,
}

#[repr(C)]
pub struct CycleB {
    pub a: *mut CycleA,
}
"#,
        )
        .unwrap();

        let decls = get_c_declarations(&entry);
        assert!(decls.contains(&String::from(
            "typedef struct Node { int value; struct Node* next; } Node;"
        )));
        // Soft pointer ordering puts InnerLater and ColorLater before OuterFirst.
        let inner_idx = decls
            .iter()
            .position(|d| d.starts_with("typedef struct InnerLater"))
            .unwrap();
        let color_idx = decls
            .iter()
            .position(|d| d.starts_with("typedef enum ColorLater"))
            .unwrap();
        let outer_idx = decls
            .iter()
            .position(|d| d.starts_with("typedef struct OuterFirst"))
            .unwrap();
        assert!(inner_idx < outer_idx);
        assert!(color_idx < outer_idx);
        assert!(decls.contains(&String::from(
            "typedef struct OuterFirst { InnerLater* ptr; const ColorLater* enum_ptr; } OuterFirst;"
        )));
        assert!(decls.contains(&String::from(
            "typedef struct CycleA { struct CycleB* b; } CycleA;"
        )));
        assert!(decls.contains(&String::from(
            "typedef struct CycleB { CycleA* a; } CycleB;"
        )));
    }

    #[test]
    fn nested_modules_path_attr_and_raw_idents() {
        let dir = TempDir::new("nested_mods");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("custom")).unwrap();
        std::fs::create_dir_all(dir.path().join("inline_mod")).unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            r#"
mod sub;

#[path = "custom/platform.rs"]
mod custom_mod;

mod inline_mod {
    #[unsafe(no_mangle)]
    pub extern "C" fn from_inline(r#type: i32) -> i32 { r#type }

    #[path = "leaf.rs"]
    mod leaf;
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("sub.rs"),
            r#"
mod leaf;

#[no_mangle]
pub extern "C" fn from_sub() -> i32 { 1 }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("sub").join("leaf.rs"),
            r#"
#[unsafe(no_mangle)]
pub extern "C" fn from_leaf() -> u32 { 2 }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("custom").join("platform.rs"),
            r#"
#[unsafe(no_mangle)]
pub extern "C" fn from_custom_path() -> bool { true }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("inline_mod").join("leaf.rs"),
            r#"
#[unsafe(no_mangle)]
pub extern "C" fn from_inline_path() -> u8 { 3 }
"#,
        )
        .unwrap();

        let out_header = dir.path().join("out.h");
        try_write_c_header(&dir.path().join("lib.rs"), &out_header).unwrap();
        let written = std::fs::read_to_string(&out_header).unwrap();

        assert!(written.contains("extern int from_sub();"));
        assert!(written.contains("extern unsigned int from_leaf();"));
        assert!(written.contains("extern int from_inline(int type);"));
        assert!(written.contains("extern bool from_custom_path();"));
        assert!(written.contains("extern unsigned char from_inline_path();"));
    }

    #[test]
    fn skips_unsupported_and_non_ffi_items_gracefully() {
        let dir = TempDir::new("unsupported_items");
        let entry = dir.path().join("lib.rs");
        std::fs::write(
            &entry,
            r#"
#[repr(transparent)]
pub struct TransparentOnly(i32);

#[repr(C)]
pub struct GenericStruct<T> { pub v: T }

#[repr(C)]
pub struct TupleStruct(pub i32, pub i32);

#[repr(C)]
pub enum TaggedEnum {
    A(i32),
    B,
}

#[repr(C)]
pub enum EmptyEnum {}

#[repr(C)]
pub union EmptyUnion {
    _marker: core::marker::PhantomData<i32>,
}

#[unsafe(no_mangle)]
pub fn generic_fn<T>(x: T) -> T { x }

#[unsafe(no_mangle)]
pub extern "C" fn consume_tuple(p: TupleStruct) { let _ = p; }

#[unsafe(no_mangle)]
pub extern "C" fn consume_tuple_ptr(p: *mut TupleStruct) { let _ = p; }
"#,
        )
        .unwrap();

        let decls = try_get_c_declarations(&entry).unwrap();
        assert!(
            !decls.iter().any(|d| d.contains("TupleStruct {")
                || d.contains("TransparentOnly")
                || d.contains("GenericStruct")
                || d.contains("TaggedEnum")
                || d.contains("EmptyEnum")
                || d.contains("EmptyUnion")
                || d.contains("generic_fn")
                || d.contains("consume_tuple(")),
            "Unexpected declarations: {decls:?}"
        );
        assert!(decls.contains(&String::from(
            "extern void consume_tuple_ptr(struct TupleStruct* p);"
        )));
    }

    #[test]
    fn error_variants_work() {
        use std::error::Error as _;

        let dir = TempDir::new("errors");

        let missing = dir.path().join("does_not_exist.rs");
        let io_err = try_get_c_declarations(&missing).unwrap_err();
        assert!(matches!(io_err, Error::Io { .. }));
        assert!(io_err.source().is_some());
        assert!(io_err.to_string().contains("I/O error"));

        let invalid = dir.path().join("bad.rs");
        std::fs::write(&invalid, "fn broken( { }").unwrap();
        let parse_err = try_get_c_declarations(&invalid).unwrap_err();
        assert!(matches!(parse_err, Error::Parse { .. }));
        assert!(parse_err.source().is_some());
        assert!(parse_err.to_string().contains("Unable to parse"));

        let missing_mod = dir.path().join("lib.rs");
        std::fs::write(&missing_mod, "mod nonexistent_submodule;").unwrap();
        let mod_err = try_get_c_declarations(&missing_mod).unwrap_err();
        assert!(matches!(mod_err, Error::MissingModule { .. }));
        assert!(mod_err.source().is_none());
        assert!(mod_err.to_string().contains("nonexistent_submodule"));

        let valid = dir.path().join("ok.rs");
        std::fs::write(&valid, "#[unsafe(no_mangle)] pub extern \"C\" fn ok() {}").unwrap();
        let bad_dest = dir.path().join("no_such_dir").join("out.h");
        let write_err = try_write_c_header(&valid, &bad_dest).unwrap_err();
        assert!(matches!(write_err, Error::Io { .. }));
    }

    #[test]
    fn mod_rs_resolution_and_cycle_guards() {
        let dir = TempDir::new("mod_rs_cycles");
        std::fs::create_dir_all(dir.path().join("pkg")).unwrap();

        std::fs::write(
            dir.path().join("lib.rs"),
            r#"
mod pkg;

#[path = "shared.rs"]
mod shared_a;

#[path = "shared.rs"]
mod shared_b;

#[cfg(target_os = "nonexistent")]
mod missing_platform_mod;

pub type AliasA = AliasB;
pub type AliasB = AliasA;

pub const CONST_X: usize = CONST_Y;
pub const CONST_Y: usize = CONST_X;

#[repr(C)]
pub struct CyclicFallbacks {
    pub bad_alias: AliasA,
    pub bad_arr: [u8; CONST_X],
}
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("pkg").join("mod.rs"),
            r#"
mod sub;

#[unsafe(no_mangle)]
pub extern "C" fn from_pkg_mod_rs() -> i32 { 10 }
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("pkg").join("sub.rs"),
            r#"
#[unsafe(no_mangle)]
pub extern "C" fn from_pkg_sub() -> i32 { 20 }
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("shared.rs"),
            r#"
#[unsafe(no_mangle)]
pub extern "C" fn shared_once() {}
"#,
        )
        .unwrap();

        let decls = try_get_c_declarations(&dir.path().join("lib.rs")).unwrap();
        assert!(decls.contains(&String::from("extern int from_pkg_mod_rs();")));
        assert!(decls.contains(&String::from("extern int from_pkg_sub();")));
        assert_eq!(
            decls
                .iter()
                .filter(|d| d.as_str() == "extern void shared_once();")
                .count(),
            1
        );
        assert!(decls.contains(&String::from(
            "typedef struct CyclicFallbacks { void* bad_alias; void* bad_arr; } CyclicFallbacks;"
        )));
    }

    #[test]
    fn attributes_literals_and_pointer_variants() {
        let dir = TempDir::new("attr_ptr_variants");
        let entry = dir.path().join("lib.rs");
        std::fs::write(
            &entry,
            r#"
use core::ptr::NonNull;

pub type PtrAlias = *mut Item;
pub type OptPtrAlias = Option<NonNull<Item>>;
pub type OptRawPtrAlias = Option<*mut Item>;

#[repr(C, packed)]
pub struct PackedPair {
    pub a: u8,
    pub b: u32,
}

#[repr(C, align(16))]
pub struct Item {
    pub buf: [u8; 0x10],
    pub big: [i16; 1_024usize],
}

#[repr(C)]
pub enum Flags {
    None = 0,
    Read = 0x01,
    Err = -5,
}

#[cfg(not(test))]
#[unsafe(no_mangle)]
pub extern "C" fn kept_under_cfg_not_test(
    owned: Box<Item>,
    alloc_owned: alloc::boxed::Box<Item>,
    opt_nn: Option<NonNull<Item>>,
    opt_mut_ref: Option<&mut Item>,
    alias_arg: OptPtrAlias,
    const_to_mut: *const *mut Item,
    mut_to_const: *mut *const Item,
) -> *mut PackedPair {
    let _ = (
        owned,
        alloc_owned,
        opt_nn,
        opt_mut_ref,
        alias_arg,
        const_to_mut,
        mut_to_const,
    );
    core::ptr::null_mut()
}

#[cfg(all(target_os = "linux", test))]
#[unsafe(no_mangle)]
pub extern "C" fn excluded_under_cfg_all_test() {}

#[unsafe(no_mangle)]
pub extern "C" fn takes_option_raw_pointer(p: OptRawPtrAlias) {
    let _ = p;
}
"#,
        )
        .unwrap();

        let decls = try_get_c_declarations(&entry).unwrap();
        assert!(decls.contains(&String::from(
            "typedef struct __attribute__((packed)) PackedPair { unsigned char a; unsigned int b; } PackedPair;"
        )));
        assert!(decls.contains(&String::from(
            "typedef struct __attribute__((aligned(16))) Item { unsigned char buf[16]; short big[1024]; } Item;"
        )));
        assert!(decls.contains(&String::from(
            "typedef enum Flags { None = 0, Read = 1, Err = -5 } Flags;"
        )));
        assert!(decls.contains(&String::from(
            "extern PackedPair* kept_under_cfg_not_test(Item* owned, Item* alloc_owned, Item* opt_nn, Item* opt_mut_ref, Item* alias_arg, Item* const* const_to_mut, const Item** mut_to_const);"
        )));
        assert!(
            !decls
                .iter()
                .any(|d| d.contains("excluded_under_cfg_all_test"))
        );
        assert!(!decls.iter().any(|d| d.contains("takes_option_raw_pointer")));
    }

    #[test]
    fn copilot_review_layout_and_scope_fixes() {
        let dir = TempDir::new("copilot_fixes");
        std::fs::create_dir_all(dir.path().join("a")).unwrap();
        std::fs::create_dir_all(dir.path().join("b")).unwrap();

        std::fs::write(
            dir.path().join("lib.rs"),
            r#"
mod a;
mod b;

pub const N: usize = 1 + 2;

#[repr(C)]
pub struct ExprArray {
    pub data: [u8; N * 2],
}

#[repr(C)]
pub struct AlignPad {
    pub a: u8,
    pub padding: [u64; 0],
    pub b: u8,
}

#[repr(C)]
pub enum ShiftFlags {
    A = 1 << 3,
    B,
}

#[repr(C)]
pub enum BadDisc {
    A = {
        let x = 1;
        x
    },
    B,
}

#[repr(C)]
pub struct Node {
    pub cb: extern "C" fn(Node),
}

#[repr(C)]
pub struct Callbacks {
    pub table: [extern "C" fn(i32) -> i32; 2],
    pub ptr: *mut extern "C" fn(i32) -> i32,
}

#[unsafe(no_mangle)]
pub extern "C" fn takes_array(arg: [u8; 4]) {}

#[unsafe(no_mangle)]
pub extern "C" fn takes_array_ok(arg: *const [u8; 4]) {}
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("a.rs"),
            r#"
pub const N: usize = 4;

#[repr(C)]
pub struct ABuf {
    pub data: [u8; N],
}
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("b.rs"),
            r#"
pub const N: usize = 8;

#[repr(C)]
pub struct BBuf {
    pub data: [u8; N],
}
"#,
        )
        .unwrap();

        let decls = try_get_c_declarations(&dir.path().join("lib.rs")).unwrap();
        assert!(
            decls.contains(&String::from(
                "typedef struct ExprArray { unsigned char data[(1 + 2) * 2]; } ExprArray;"
            )),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "typedef struct AlignPad { unsigned char a; unsigned long long padding[0]; unsigned char b; } AlignPad;"
            )),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "typedef enum ShiftFlags { A = 1 << 3, B } ShiftFlags;"
            )),
            "{decls:?}"
        );
        assert!(!decls.iter().any(|d| d.contains("BadDisc")), "{decls:?}");
        assert!(
            decls.contains(&String::from(
                "typedef struct Node { void (*cb)(struct Node); } Node;"
            )),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "typedef struct Callbacks { int (*table[2])(int); int (**ptr)(int); } Callbacks;"
            )),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "typedef struct ABuf { unsigned char data[4]; } ABuf;"
            )),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "typedef struct BBuf { unsigned char data[8]; } BBuf;"
            )),
            "{decls:?}"
        );
        assert!(
            !decls.iter().any(|d| d.contains("takes_array(")),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "extern void takes_array_ok(const unsigned char (*arg)[4]);"
            )),
            "{decls:?}"
        );
    }
}
