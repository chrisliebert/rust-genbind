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
    type_aliases: &'a HashMap<String, &'a Type>,
    const_exprs: &'a HashMap<String, &'a Expr>,
}

fn parse_attr_nested_metas(attr: &Attribute) -> Option<Punctuated<Meta, Token![,]>> {
    if let Meta::List(list) = &attr.meta {
        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .ok()
    } else {
        None
    }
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
    for attr in attrs {
        if attr.path().is_ident("repr") {
            if let Some(nested) = parse_attr_nested_metas(attr) {
                if nested
                    .iter()
                    .any(|meta| matches!(meta, Meta::Path(p) if p.is_ident("C")))
                {
                    return true;
                }
            }
        }
    }
    false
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

fn collect_items_from_file(
    file_path: &Path,
    is_entry: bool,
    visited: &mut HashSet<PathBuf>,
    out_items: &mut Vec<Item>,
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
    visited: &mut HashSet<PathBuf>,
    out_items: &mut Vec<Item>,
) -> Result<(), Error> {
    for item in items {
        if is_cfg_test(item_attrs(&item)) {
            continue;
        }

        match item {
            Item::Mod(item_mod) => {
                if let Some((_, inline_items)) = item_mod.content {
                    let child_dir = if let Some(rel) = extract_path_attr(&item_mod.attrs) {
                        current_file_dir.join(rel)
                    } else {
                        mod_search_dir.join(clean_ident(&item_mod.ident))
                    };
                    collect_items(
                        inline_items,
                        current_file_dir,
                        &child_dir,
                        visited,
                        out_items,
                    )?;
                } else if let Some(mod_file) =
                    resolve_external_mod_file(&item_mod, current_file_dir, mod_search_dir)
                {
                    collect_items_from_file(&mod_file, false, visited, out_items)?;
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
                out_items.push(item);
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

fn is_zst_field_type<'a>(
    ty: &'a Type,
    type_aliases: &'a HashMap<String, &'a Type>,
    const_exprs: &'a HashMap<String, &'a Expr>,
    depth: usize,
) -> bool {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return false;
    }
    match unwrap_type_wrappers(ty) {
        Type::Tuple(t) => t.elems.is_empty(),
        Type::Array(arr) => format_array_len(&arr.len, const_exprs, 0).as_deref() == Some("0"),
        Type::Path(tp) if tp.qself.is_none() => {
            if is_phantom_data_path(&tp.path) {
                return true;
            }
            if let Some(ident) = tp.path.get_ident() {
                if let Some(aliased) = type_aliases.get(&clean_ident(ident)) {
                    return is_zst_field_type(aliased, type_aliases, const_exprs, depth + 1);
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

fn is_nullable_ffi_inner<'a>(
    ty: &'a Type,
    type_aliases: &'a HashMap<String, &'a Type>,
    depth: usize,
) -> bool {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return false;
    }
    match unwrap_type_wrappers(ty) {
        Type::Ptr(_) | Type::Reference(_) | Type::FnPtr(_) => true,
        Type::Path(tp) if tp.qself.is_none() => {
            if is_pointer_wrapper_path(&tp.path) {
                return true;
            }
            if let Some(ident) = tp.path.get_ident() {
                if let Some(aliased) = type_aliases.get(&clean_ident(ident)) {
                    return is_nullable_ffi_inner(aliased, type_aliases, depth + 1);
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
                        if is_nullable_ffi_inner(inner, ctx.type_aliases, 0) {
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
                        if let Some(aliased) = ctx.type_aliases.get(&name) {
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

fn type_to_c(ty: &Type, ctx: &TypeContext<'_>, in_pointer: bool) -> String {
    let ty = resolve_type(ty, ctx);
    match ty {
        Type::Tuple(t) if t.elems.is_empty() => "void".to_string(),
        Type::Never(_) => "void".to_string(),
        Type::Ptr(ptr) => {
            let inner = type_to_c(&ptr.elem, ctx, true);
            let is_const = matches!(ptr.mutability, PointerMutability::Const(_));
            format_ptr_type(inner, is_const)
        }
        Type::Reference(reference) => {
            let inner = type_to_c(&reference.elem, ctx, true);
            let is_const = reference.mutability.is_none();
            format_ptr_type(inner, is_const)
        }
        Type::Path(tp) if tp.qself.is_none() => {
            if is_pointer_wrapper_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        return format!("{}*", type_to_c(inner, ctx, true));
                    }
                }
            }

            if let Some(last) = tp.path.segments.last() {
                let ident = clean_ident(&last.ident);
                if let Some(&kind) = ctx.known_types.get(&ident) {
                    if in_pointer && !ctx.defined_types.contains(&ident) {
                        if let Some(kw) = kind.c_keyword() {
                            return format!("{kw} {ident}");
                        }
                    }
                    return ident;
                }
            }

            if let Some(c_name) = map_known_scalar_type(&tp.path) {
                return c_name.to_string();
            }

            let raw = path_to_string(&tp.path);
            eprintln!("Could not find C equivalent for {raw}, using void*");
            "void*".to_string()
        }
        Type::FnPtr(fn_ptr) => format_fn_ptr(fn_ptr, None, ctx),
        _ => {
            eprintln!("Unsupported Rust type in FFI signature, using void*");
            "void*".to_string()
        }
    }
}

fn format_array_len(
    expr: &Expr,
    const_exprs: &HashMap<String, &Expr>,
    depth: usize,
) -> Option<String> {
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
            if let Some(const_expr) = const_exprs.get(&ident) {
                format_array_len(const_expr, const_exprs, depth + 1)
            } else {
                Some(ident)
            }
        }
        Expr::Paren(paren) => {
            format_array_len(&paren.expr, const_exprs, depth + 1).map(|inner| format!("({inner})"))
        }
        Expr::Group(group) => format_array_len(&group.expr, const_exprs, depth + 1),
        Expr::Unary(unary) => match unary.op {
            UnOp::Neg(_) => format_array_len(&unary.expr, const_exprs, depth + 1)
                .map(|inner| format!("-{inner}")),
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
            let left = format_array_len(&bin.left, const_exprs, depth + 1)?;
            let right = format_array_len(&bin.right, const_exprs, depth + 1)?;
            Some(format!("{left} {op} {right}"))
        }
        _ => None,
    }
}

fn format_fn_ptr_params(fn_ptr: &TypeFnPtr, ctx: &TypeContext<'_>) -> String {
    let mut parts: Vec<String> = fn_ptr
        .inputs
        .iter()
        .map(|arg| {
            let arg_name = arg.name.as_ref().map(|(id, _)| clean_ident(id));
            format_c_decl(&arg.ty, arg_name.as_deref(), ctx)
        })
        .collect();
    if fn_ptr.variadic.is_some() {
        parts.push("...".to_string());
    }
    parts.join(", ")
}

fn format_fn_ptr(fn_ptr: &TypeFnPtr, name: Option<&str>, ctx: &TypeContext<'_>) -> String {
    let ret = return_type_to_c(&fn_ptr.output, ctx);
    let params = format_fn_ptr_params(fn_ptr, ctx);
    let star_name = match name {
        Some(n) => format!("(*{n})"),
        None => "(*)".to_string(),
    };
    format!("{ret} {star_name}({params})")
}

fn format_c_decl(ty: &Type, name: Option<&str>, ctx: &TypeContext<'_>) -> String {
    let ty = resolve_type(ty, ctx);
    match ty {
        Type::Array(TypeArray { elem, len, .. }) => {
            let mut dims = Vec::new();
            let mut current_elem = elem.as_ref();
            let Some(first_dim) = format_array_len(len, ctx.const_exprs, 0) else {
                eprintln!("Unsupported array length expression in FFI signature, using void*");
                return match name {
                    Some(n) => format!("void* {n}"),
                    None => "void*".to_string(),
                };
            };
            dims.push(format!("[{first_dim}]"));
            loop {
                let resolved_elem = resolve_type(current_elem, ctx);
                let Type::Array(inner) = resolved_elem else {
                    current_elem = resolved_elem;
                    break;
                };
                let Some(dim) = format_array_len(&inner.len, ctx.const_exprs, 0) else {
                    eprintln!("Unsupported array length expression in FFI signature, using void*");
                    return match name {
                        Some(n) => format!("void* {n}"),
                        None => "void*".to_string(),
                    };
                };
                dims.push(format!("[{dim}]"));
                current_elem = inner.elem.as_ref();
            }
            let base = type_to_c(current_elem, ctx, false);
            let dims_str = dims.concat();
            match name {
                Some(n) => format!("{base} {n}{dims_str}"),
                None => format!("{base}{dims_str}"),
            }
        }
        Type::FnPtr(fn_ptr) => format_fn_ptr(fn_ptr, name, ctx),
        _ => {
            let c_ty = type_to_c(ty, ctx, false);
            match name {
                Some(n) => format!("{c_ty} {n}"),
                None => c_ty,
            }
        }
    }
}

fn return_type_to_c(output: &ReturnType, ctx: &TypeContext<'_>) -> String {
    match output {
        ReturnType::Default => "void".to_string(),
        ReturnType::Type(_, ty) => type_to_c(ty, ctx, false),
    }
}

fn format_enum_discriminant(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(expr_lit) => match &expr_lit.lit {
            Lit::Int(i) => Some(i.to_string()),
            _ => None,
        },
        Expr::Unary(unary) if matches!(unary.op, UnOp::Neg(_)) => {
            format_enum_discriminant(&unary.expr).map(|v| format!("-{v}"))
        }
        _ => None,
    }
}

#[derive(Default)]
struct TypeDeps {
    value: Vec<String>,
    pointer: Vec<String>,
}

fn collect_type_deps<'a>(
    ty: &'a Type,
    known_types: &'a HashMap<String, ReprCKind>,
    type_aliases: &'a HashMap<String, &'a Type>,
    in_pointer: bool,
    deps: &mut TypeDeps,
    depth: usize,
) {
    if depth >= MAX_TYPE_ALIAS_DEPTH {
        return;
    }
    match unwrap_type_wrappers(ty) {
        Type::Array(arr) => collect_type_deps(
            &arr.elem,
            known_types,
            type_aliases,
            in_pointer,
            deps,
            depth + 1,
        ),
        Type::Ptr(ptr) => {
            collect_type_deps(&ptr.elem, known_types, type_aliases, true, deps, depth + 1)
        }
        Type::Reference(r) => {
            collect_type_deps(&r.elem, known_types, type_aliases, true, deps, depth + 1)
        }
        Type::FnPtr(fn_ptr) => {
            for arg in &fn_ptr.inputs {
                collect_type_deps(&arg.ty, known_types, type_aliases, true, deps, depth + 1);
            }
            if let ReturnType::Type(_, ret_ty) = &fn_ptr.output {
                collect_type_deps(ret_ty, known_types, type_aliases, true, deps, depth + 1);
            }
        }
        Type::Path(tp) if tp.qself.is_none() => {
            if is_option_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        if is_nullable_ffi_inner(inner, type_aliases, 0) {
                            collect_type_deps(
                                inner,
                                known_types,
                                type_aliases,
                                true,
                                deps,
                                depth + 1,
                            );
                            return;
                        }
                    }
                }
            }
            if is_pointer_wrapper_path(&tp.path) {
                if let Some(last) = tp.path.segments.last() {
                    if let Some(inner) = single_generic_type_arg(&last.arguments) {
                        collect_type_deps(inner, known_types, type_aliases, true, deps, depth + 1);
                        return;
                    }
                }
            }
            if let Some(last) = tp.path.segments.last() {
                let ident = clean_ident(&last.ident);
                if known_types.contains_key(&ident) {
                    if in_pointer {
                        deps.pointer.push(ident);
                    } else {
                        deps.value.push(ident);
                    }
                    return;
                }
                if tp.path.get_ident().is_some() {
                    if let Some(aliased) = type_aliases.get(&ident) {
                        collect_type_deps(
                            aliased,
                            known_types,
                            type_aliases,
                            in_pointer,
                            deps,
                            depth + 1,
                        );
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

impl ReprCItem<'_> {
    fn name(&self) -> String {
        match self {
            ReprCItem::Enum(it) => clean_ident(&it.ident),
            ReprCItem::Struct(it) => clean_ident(&it.ident),
            ReprCItem::Union(it) => clean_ident(&it.ident),
        }
    }

    fn deps<'a>(
        &self,
        known_types: &HashMap<String, ReprCKind>,
        type_aliases: &'a HashMap<String, &'a Type>,
        const_exprs: &'a HashMap<String, &'a Expr>,
    ) -> TypeDeps {
        let mut deps = TypeDeps::default();
        match self {
            ReprCItem::Enum(_) => {}
            ReprCItem::Struct(it) => {
                if let Fields::Named(fields) = &it.fields {
                    for field in &fields.named {
                        if !is_zst_field_type(&field.ty, type_aliases, const_exprs, 0) {
                            collect_type_deps(
                                &field.ty,
                                known_types,
                                type_aliases,
                                false,
                                &mut deps,
                                0,
                            );
                        }
                    }
                }
            }
            ReprCItem::Union(it) => {
                for field in &it.fields.named {
                    if !is_zst_field_type(&field.ty, type_aliases, const_exprs, 0) {
                        collect_type_deps(
                            &field.ty,
                            known_types,
                            type_aliases,
                            false,
                            &mut deps,
                            0,
                        );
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
    items: Vec<ReprCItem<'a>>,
    known_types: &HashMap<String, ReprCKind>,
    type_aliases: &'a HashMap<String, &'a Type>,
    const_exprs: &'a HashMap<String, &'a Expr>,
) -> Vec<ReprCItem<'a>> {
    let n = items.len();
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        name_to_idx.entry(item.name()).or_insert(idx);
    }

    let mut hard_in_degree = vec![0usize; n];
    let mut hard_dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut soft_deps: Vec<HashSet<usize>> = vec![HashSet::new(); n];

    for (idx, item) in items.iter().enumerate() {
        let deps = item.deps(known_types, type_aliases, const_exprs);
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

    let mut slots: Vec<Option<ReprCItem<'a>>> = items.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .collect()
}

fn format_enum_declaration(item: &ItemEnum) -> Option<String> {
    if !item.generics.params.is_empty() {
        eprintln!(
            "Skipping generic #[repr(C)] enum `{}`: C does not support generics",
            item.ident
        );
        return None;
    }

    let typename = clean_ident(&item.ident);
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
        let mut pushed = false;
        if let Some((_, expr)) = &variant.discriminant {
            if let Some(val) = format_enum_discriminant(expr) {
                variants.push(format!("{v_name} = {val}"));
                pushed = true;
            }
        }
        if !pushed {
            variants.push(v_name);
        }
    }

    Some(format!(
        "typedef enum {typename} {{ {} }} {typename};",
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
    match &item.fields {
        Fields::Unit => Some(format!("typedef struct {typename} {typename};")),
        Fields::Unnamed(fields) => {
            let has_non_zst = fields
                .unnamed
                .iter()
                .any(|f| !is_zst_field_type(&f.ty, ctx.type_aliases, ctx.const_exprs, 0));
            if has_non_zst {
                eprintln!(
                    "Skipping #[repr(C)] tuple struct `{typename}`: C structs require named fields"
                );
                None
            } else {
                Some(format!("typedef struct {typename} {typename};"))
            }
        }
        Fields::Named(fields) => {
            let non_zst_fields: Vec<_> = fields
                .named
                .iter()
                .filter(|f| !is_zst_field_type(&f.ty, ctx.type_aliases, ctx.const_exprs, 0))
                .collect();

            if non_zst_fields.is_empty() {
                return Some(format!("typedef struct {typename} {typename};"));
            }

            let mut decl = format!("typedef struct {typename} {{ ");
            for field in non_zst_fields {
                if let Some(ident) = &field.ident {
                    let field_name = clean_ident(ident);
                    let field_decl = format_c_decl(&field.ty, Some(&field_name), ctx);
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
    let non_zst_fields: Vec<_> = item
        .fields
        .named
        .iter()
        .filter(|f| !is_zst_field_type(&f.ty, ctx.type_aliases, ctx.const_exprs, 0))
        .collect();
    if non_zst_fields.is_empty() {
        eprintln!("Skipping empty #[repr(C)] union `{typename}`: C unions require members");
        return None;
    }

    let mut decl = format!("typedef union {typename} {{ ");
    for field in non_zst_fields {
        if let Some(ident) = &field.ident {
            let field_name = clean_ident(ident);
            let field_decl = format_c_decl(&field.ty, Some(&field_name), ctx);
            decl.push_str(&field_decl);
            decl.push_str("; ");
        }
    }
    decl.push_str(&format!("}} {typename};"));
    Some(decl)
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
            let param_name = match pat_type.pat.as_ref() {
                Pat::Ident(pat_ident) => clean_ident(&pat_ident.ident),
                _ => format!("arg{idx}"),
            };
            params.push(format_c_decl(&pat_type.ty, Some(&param_name), ctx));
        }
    }

    if item.sig.variadic.is_some() {
        params.push("...".to_string());
    }

    let params_str = params.join(", ");

    if let ReturnType::Type(_, ret_ty) = &item.sig.output {
        if let Type::FnPtr(fn_ptr) = resolve_type(ret_ty, ctx) {
            let inner_ret = return_type_to_c(&fn_ptr.output, ctx);
            let cb_params = format_fn_ptr_params(fn_ptr, ctx);
            return Some(format!(
                "extern {inner_ret} (*{fn_name}({params_str}))({cb_params});"
            ));
        }
    }

    let ret_c = return_type_to_c(&item.sig.output, ctx);
    Some(format!("extern {ret_c} {fn_name}({params_str});"))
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
    collect_items_from_file(input_src, true, &mut visited, &mut all_items)?;

    let mut known_types = HashMap::new();
    let mut type_aliases = HashMap::new();
    let mut const_exprs = HashMap::new();
    let mut repr_c_items = Vec::new();
    let mut no_mangle_fns = Vec::new();

    for item in &all_items {
        match item {
            Item::Enum(it) if has_repr_c_attr(&it.attrs) => {
                known_types.insert(clean_ident(&it.ident), ReprCKind::Enum);
                repr_c_items.push(ReprCItem::Enum(it));
            }
            Item::Struct(it) if has_repr_c_attr(&it.attrs) => {
                known_types.insert(clean_ident(&it.ident), ReprCKind::Struct);
                repr_c_items.push(ReprCItem::Struct(it));
            }
            Item::Union(it) if has_repr_c_attr(&it.attrs) => {
                known_types.insert(clean_ident(&it.ident), ReprCKind::Union);
                repr_c_items.push(ReprCItem::Union(it));
            }
            Item::Type(it) if it.generics.params.is_empty() => {
                type_aliases.insert(clean_ident(&it.ident), it.ty.as_ref());
            }
            Item::Const(it) if it.generics.params.is_empty() => {
                const_exprs.insert(clean_ident(&it.ident), it.expr.as_ref());
            }
            Item::Fn(it) if has_no_mangle_attr(&it.attrs) => {
                no_mangle_fns.push(it);
            }
            _ => {}
        }
    }

    let mut defined_types = HashSet::new();
    let mut c_declarations = Vec::new();

    for repr_item in order_repr_c_items(repr_c_items, &known_types, &type_aliases, &const_exprs) {
        let item_name = repr_item.name();
        let ctx = TypeContext {
            known_types: &known_types,
            defined_types: &defined_types,
            type_aliases: &type_aliases,
            const_exprs: &const_exprs,
        };
        let decl = match repr_item {
            ReprCItem::Enum(it) => format_enum_declaration(it),
            ReprCItem::Struct(it) => format_struct_declaration(it, &ctx),
            ReprCItem::Union(it) => format_union_declaration(it, &ctx),
        };
        if let Some(d) = decl {
            defined_types.insert(item_name);
            c_declarations.push(d);
        }
    }

    let ctx = TypeContext {
        known_types: &known_types,
        defined_types: &defined_types,
        type_aliases: &type_aliases,
        const_exprs: &const_exprs,
    };
    for fn_item in no_mangle_fns {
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
            .position(|d| d.starts_with("typedef struct LaterStruct"))
            .expect("LaterStruct declaration missing");
        let fn_idx = decls
            .iter()
            .position(|d| d.contains("take_later_struct"))
            .expect("take_later_struct declaration missing");
        assert!(struct_idx < fn_idx);

        assert!(decls.contains(&String::from("typedef struct OpaqueHandle OpaqueHandle;")));
        assert!(decls.contains(&String::from("typedef struct UnitOpaque UnitOpaque;")));
        assert!(decls.contains(&String::from(
            "typedef struct LaterStruct { int tag; unsigned char bytes[16]; unsigned char alias_buf[8]; unsigned char expr_buf[2 * 4]; int matrix[2][4]; int (*callback)(int code, const char* msg); } LaterStruct;"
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
        std::fs::write(
            dir.path().join("lib.rs"),
            r#"
mod sub;

#[path = "custom/platform.rs"]
mod custom_mod;

mod inline_mod {
    #[unsafe(no_mangle)]
    pub extern "C" fn from_inline(r#type: i32) -> i32 { r#type }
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

        let out_header = dir.path().join("out.h");
        try_write_c_header(&dir.path().join("lib.rs"), &out_header).unwrap();
        let written = std::fs::read_to_string(&out_header).unwrap();

        assert!(written.contains("extern int from_sub();"));
        assert!(written.contains("extern unsigned int from_leaf();"));
        assert!(written.contains("extern int from_inline(int type);"));
        assert!(written.contains("extern bool from_custom_path();"));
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
"#,
        )
        .unwrap();

        let decls = try_get_c_declarations(&entry).unwrap();
        assert!(
            decls.is_empty(),
            "Expected no C declarations, got {decls:?}"
        );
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
pub type OptPtrAlias = Option<PtrAlias>;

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
"#,
        )
        .unwrap();

        let decls = try_get_c_declarations(&entry).unwrap();
        assert!(decls.contains(&String::from(
            "typedef struct PackedPair { unsigned char a; unsigned int b; } PackedPair;"
        )));
        assert!(decls.contains(&String::from(
            "typedef struct Item { unsigned char buf[16]; short big[1024]; } Item;"
        )));
        assert!(decls.contains(&String::from(
            "typedef enum Flags { None = 0, Read = 0x01, Err = -5 } Flags;"
        )));
        assert!(decls.contains(&String::from(
            "extern PackedPair* kept_under_cfg_not_test(Item* owned, Item* alloc_owned, Item* opt_nn, Item* opt_mut_ref, Item* alias_arg, Item* const* const_to_mut, const Item** mut_to_const);"
        )));
        assert!(
            !decls
                .iter()
                .any(|d| d.contains("excluded_under_cfg_all_test"))
        );
    }
}
