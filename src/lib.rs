// Copyright (C) 2017 Chris Liebert

#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use syn::punctuated::Punctuated;
use syn::visit_mut::VisitMut;
use syn::{
    Attribute, BinOp, Expr, Fields, FnArg, GenericArgument, Ident, Item, ItemEnum, ItemFn, ItemMod,
    ItemStruct, ItemUnion, Lit, Meta, Pat, PathArguments, PathSegment, PointerMutability,
    ReturnType, Token, Type, TypeArray, TypeFnPtr, UnOp, UseTree,
};

const MAX_TYPE_ALIAS_DEPTH: usize = 32;
const MAX_USE_RESOLUTION_DEPTH: usize = 16;
/// Recursion guard for [`Resolver::lookup`]; cycles are cut by a visited set,
/// so this only bounds stack depth for very long re-export chains.
const MAX_LOOKUP_DEPTH: usize = 512;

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
    /// The output path is the input file or one of its parsed module files;
    /// writing the header would destroy the Rust source, so nothing is written.
    OutputIsSource {
        /// Requested output path.
        output: PathBuf,
        /// Rust source file the output path refers to.
        source_file: PathBuf,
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
            Error::OutputIsSource {
                output,
                source_file,
            } => write!(
                f,
                "Refusing to write {}: it is the Rust source file {}; choose a different output path",
                output.display(),
                source_file.display()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Parse { source, .. } => Some(source),
            Error::MissingModule { .. } | Error::OutputIsSource { .. } => None,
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
    /// Skipped `#[repr(C)]` types emitted as opaque forward declarations.
    opaque_types: &'a HashSet<String>,
    /// Crate-defined types without `#[repr(C)]`; usable only behind a pointer.
    local_types: &'a HashSet<String>,
    /// Local types referenced behind a pointer (need a forward declaration).
    used_local_opaque: &'a RefCell<Vec<String>>,
    /// Alignment helper structs needed by zero-length arrays, as
    /// `(name, typedef)` in first-use order (see [`zero_len_array_align`]).
    align_helpers: &'a RefCell<Vec<(String, String)>>,
    /// When `true` (formatting `#[repr(C)]` struct/union fields), unknown or
    /// unsupported by-value types return `None` instead of substituting `void*`.
    strict_by_value: bool,
    /// Records every named type referenced while formatting the current item.
    referenced_types: Option<&'a RefCell<HashSet<String>>>,
    /// Records every alignment helper referenced while formatting the current item.
    referenced_align_helpers: Option<&'a RefCell<HashSet<String>>>,
}

/// Candidate `(module, name)` keys for a path. Paths are normalized to
/// `crate::module::Name` by [`PathRewriter`] before lookup; a bare identifier
/// that could not be resolved is tried in the current module, then the crate root.
fn scoped_keys(path: &syn::Path, module: &str) -> Vec<(String, String)> {
    if path.leading_colon.is_some() || path.segments.iter().any(|s| !s.arguments.is_none()) {
        return Vec::new();
    }
    let segs: Vec<String> = path
        .segments
        .iter()
        .map(|s| clean_ident(&s.ident))
        .collect();
    match segs.as_slice() {
        [name] if module.is_empty() => vec![(String::new(), name.clone())],
        [name] => vec![
            (module.to_string(), name.clone()),
            (String::new(), name.clone()),
        ],
        [first, middle @ .., name] if first == "crate" => vec![(middle.join("::"), name.clone())],
        _ => Vec::new(),
    }
}

impl<'a> TypeContext<'a> {
    fn lookup_alias_path(&self, path: &syn::Path) -> Option<&'a Type> {
        scoped_keys(path, self.module)
            .into_iter()
            .find_map(|(m, n)| self.type_aliases.get(&m)?.get(&n).copied())
    }

    fn lookup_const_path(&self, path: &syn::Path) -> Option<&'a Expr> {
        scoped_keys(path, self.module)
            .into_iter()
            .find_map(|(m, n)| self.const_exprs.get(&m)?.get(&n).copied())
    }
}

#[derive(Default, Clone)]
struct ReprInfo {
    has_c: bool,
    packed: Option<u32>,
    align: Option<u32>,
    int_ty: Option<String>,
}

impl ReprInfo {
    /// Compiler attributes that preserve packing/alignment, or `None` if the
    /// layout cannot be represented in portable generated C.
    fn attribute(&self, extra_align: &[AlignReq]) -> Option<String> {
        if self.int_ty.is_some() {
            return None;
        }
        let mut parts = Vec::new();
        match self.packed {
            Some(1) => parts.push("packed".to_string()),
            Some(_) => return None,
            None => {}
        }
        let mut reqs: Vec<AlignReq> = self
            .align
            .map(|n| AlignReq::Bytes(n as usize))
            .into_iter()
            .collect();
        reqs.extend_from_slice(extra_align);
        if !reqs.is_empty() {
            parts.push(align_attr_args(&reqs));
        }
        if parts.is_empty() {
            Some(String::new())
        } else {
            Some(format!("__attribute__(({}))", parts.join(", ")))
        }
    }
}

/// An alignment requirement imposed by a zero-length array field.
#[derive(Clone)]
enum AlignReq {
    Bytes(usize),
    /// Alignment of a named C type whose alignment genbind can't compute.
    AlignOf(String),
}

/// A single `aligned(...)` whose argument is the largest requirement.
///
/// GCC, Clang, and LuaJIT disagree on which of several `aligned` attributes
/// wins (it isn't always the largest), so requirements are folded into one
/// constant expression, e.g. `aligned(16 > __alignof__(T) ? 16 : __alignof__(T))`.
fn align_attr_args(reqs: &[AlignReq]) -> String {
    let max_bytes = reqs
        .iter()
        .filter_map(|r| match r {
            AlignReq::Bytes(n) => Some(*n),
            AlignReq::AlignOf(_) => None,
        })
        .max();
    let mut terms: Vec<String> = max_bytes.map(|n| n.to_string()).into_iter().collect();
    for r in reqs {
        if let AlignReq::AlignOf(ty) = r {
            let term = format!("__alignof__({ty})");
            if !terms.contains(&term) {
                terms.push(term);
            }
        }
    }
    let mut expr = terms.first().cloned().unwrap_or_else(|| "1".to_string());
    for term in terms.iter().skip(1) {
        expr = format!("({expr} > {term} ? {expr} : {term})");
    }
    if expr.starts_with('(') && expr.ends_with(')') {
        expr = expr[1..expr.len() - 1].to_string();
    }
    format!("aligned({expr})")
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

fn repr_int_to_c_type(int_ty: &str) -> Option<&'static str> {
    Some(match int_ty {
        "u8" => "uint8_t",
        "i8" => "int8_t",
        "u16" => "uint16_t",
        "i16" => "int16_t",
        "u32" => "uint32_t",
        "i32" => "int32_t",
        "u64" => "uint64_t",
        "i64" => "int64_t",
        "usize" => "size_t",
        "isize" => "ptrdiff_t",
        "c_char" => "char",
        "c_schar" => "signed char",
        "c_uchar" => "unsigned char",
        "c_short" => "short",
        "c_ushort" => "unsigned short",
        "c_int" => "int",
        "c_uint" => "unsigned int",
        "c_long" => "long",
        "c_ulong" => "unsigned long",
        "c_longlong" => "long long",
        "c_ulonglong" => "unsigned long long",
        _ => return None,
    })
}

fn parse_repr_info(attrs: &[Attribute]) -> ReprInfo {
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
                Meta::Path(p) if p.is_ident("C") => info.has_c = true,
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
    info
}

fn parse_repr_c_info(attrs: &[Attribute]) -> Option<ReprInfo> {
    let info = parse_repr_info(attrs);
    info.has_c.then_some(info)
}

fn has_repr_c_or_int_attr(attrs: &[Attribute]) -> bool {
    let info = parse_repr_info(attrs);
    info.has_c || info.int_ty.is_some()
}

fn meta_export_name(meta: &Meta) -> Option<String> {
    if let Meta::NameValue(nv) = meta {
        if nv.path.is_ident("export_name") {
            if let Expr::Lit(expr_lit) = &nv.value {
                if let Lit::Str(lit_str) = &expr_lit.lit {
                    return Some(lit_str.value());
                }
            }
        }
    }
    None
}

fn extract_export_name_attr(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if let Some(name) = meta_export_name(&attr.meta) {
            return Some(name);
        }
        // Rust 2024 edition requires `#[unsafe(export_name = "...")]`.
        if attr.path().is_ident("unsafe") {
            if let Some(nested) = parse_attr_nested_metas(attr) {
                for meta in &nested {
                    if let Some(name) = meta_export_name(meta) {
                        return Some(name);
                    }
                }
            }
        }
    }
    None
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

/// Returns `true` if the function uses an ABI that C can call: `extern "C"`,
/// `extern "system"` (and their `-unwind` variants), or a bare `extern fn`,
/// which defaults to `"C"`.
fn has_c_compatible_abi(item: &ItemFn) -> bool {
    match &item.sig.abi {
        None => false,
        Some(abi) => match &abi.name {
            None => true,
            Some(name) => matches!(
                name.value().as_str(),
                "C" | "system" | "C-unwind" | "system-unwind"
            ),
        },
    }
}

fn has_repr_c_attr(attrs: &[Attribute]) -> bool {
    parse_repr_c_info(attrs).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TriBool {
    True,
    False,
    Unknown,
}

impl TriBool {
    fn not(self) -> Self {
        match self {
            TriBool::True => TriBool::False,
            TriBool::False => TriBool::True,
            TriBool::Unknown => TriBool::Unknown,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (TriBool::False, _) | (_, TriBool::False) => TriBool::False,
            (TriBool::True, TriBool::True) => TriBool::True,
            _ => TriBool::Unknown,
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (TriBool::True, _) | (_, TriBool::True) => TriBool::True,
            (TriBool::False, TriBool::False) => TriBool::False,
            _ => TriBool::Unknown,
        }
    }
}

#[derive(Default)]
struct CfgEnv {
    features: HashSet<String>,
    cfgs: HashMap<String, Vec<Option<String>>>,
}

fn parse_cfg_spec(spec: &str) -> Option<(String, Option<String>)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if let Some((key, val)) = spec.split_once('=') {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let val = val.trim();
        let val = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val);
        Some((key.to_string(), Some(val.to_string())))
    } else {
        Some((spec.to_string(), None))
    }
}

impl CfgEnv {
    fn from_options(options: &HeaderOptions) -> Self {
        let mut env = Self::default();
        for feature in &options.features {
            let trimmed = feature.trim();
            if !trimmed.is_empty() {
                env.features.insert(trimmed.to_string());
            }
        }
        for spec in &options.cfgs {
            if let Some((key, val)) = parse_cfg_spec(spec) {
                if key == "feature" {
                    if let Some(feat) = val {
                        let feat = feat.trim();
                        if !feat.is_empty() {
                            env.features.insert(feat.to_string());
                        }
                    }
                } else {
                    env.cfgs.entry(key).or_default().push(val);
                }
            }
        }
        env
    }

    fn eval_meta(&self, meta: &Meta) -> TriBool {
        match meta {
            Meta::Path(p) => {
                let Some(ident) = p.get_ident() else {
                    return TriBool::Unknown;
                };
                let key = clean_ident(ident);
                if let Some(vals) = self.cfgs.get(&key) {
                    if vals.iter().any(Option::is_none) {
                        TriBool::True
                    } else {
                        TriBool::False
                    }
                } else if key == "test" {
                    TriBool::False
                } else {
                    TriBool::Unknown
                }
            }
            Meta::NameValue(nv) => {
                let Some(ident) = nv.path.get_ident() else {
                    return TriBool::Unknown;
                };
                let Expr::Lit(expr_lit) = &nv.value else {
                    return TriBool::Unknown;
                };
                let Lit::Str(lit_str) = &expr_lit.lit else {
                    return TriBool::Unknown;
                };
                let key = clean_ident(ident);
                let val = lit_str.value();
                if key == "feature" {
                    if self.features.contains(&val) {
                        TriBool::True
                    } else {
                        TriBool::False
                    }
                } else if let Some(vals) = self.cfgs.get(&key) {
                    if vals.iter().any(|v| v.as_deref() == Some(val.as_str())) {
                        TriBool::True
                    } else {
                        TriBool::False
                    }
                } else {
                    TriBool::Unknown
                }
            }
            Meta::List(list) if list.path.is_ident("all") => {
                let Ok(nested) =
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                else {
                    return TriBool::Unknown;
                };
                let mut acc = TriBool::True;
                for m in &nested {
                    acc = acc.and(self.eval_meta(m));
                }
                acc
            }
            Meta::List(list) if list.path.is_ident("any") => {
                let Ok(nested) =
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                else {
                    return TriBool::Unknown;
                };
                let mut acc = TriBool::False;
                for m in &nested {
                    acc = acc.or(self.eval_meta(m));
                }
                acc
            }
            Meta::List(list) if list.path.is_ident("not") => {
                let Ok(nested) =
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                else {
                    return TriBool::Unknown;
                };
                if nested.len() == 1 {
                    self.eval_meta(&nested[0]).not()
                } else {
                    TriBool::Unknown
                }
            }
            _ => TriBool::Unknown,
        }
    }

    fn is_disabled(&self, attrs: &[Attribute]) -> bool {
        for attr in attrs {
            if attr.path().is_ident("cfg") {
                if let Some(nested) = parse_attr_nested_metas(attr) {
                    if nested.len() == 1
                        && nested
                            .first()
                            .is_some_and(|m| self.eval_meta(m) == TriBool::False)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }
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
    cfg_env: &CfgEnv,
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
        cfg_env,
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
    cfg_env: &CfgEnv,
    visited: &mut HashSet<PathBuf>,
    out_items: &mut Vec<CollectedItem>,
) -> Result<(), Error> {
    for item in items {
        if cfg_env.is_disabled(item_attrs(&item)) {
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
                        cfg_env,
                        visited,
                        out_items,
                    )?;
                } else if let Some(mod_file) =
                    resolve_external_mod_file(&item_mod, current_file_dir, mod_search_dir)
                {
                    collect_items_from_file(
                        &mod_file,
                        false,
                        &child_module,
                        cfg_env,
                        visited,
                        out_items,
                    )?;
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
            | Item::Const(_)
            | Item::Use(_) => {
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
        "bool" | "c_char" | "c_schar" | "c_uchar" | "i8" | "u8" | "int8_t" | "uint8_t" => 1,
        "char" => 4,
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
            if let Some(aliased) = ctx.lookup_alias_path(&tp.path) {
                return type_align(aliased, ctx, depth + 1);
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
        // Zero-length arrays occupy no storage; any alignment they impose is
        // applied to the following field (see `zero_len_array_align`).
        Type::Array(_) => zero_sized_array_elem(ty, ctx).is_some(),
        Type::Path(tp) if tp.qself.is_none() => {
            if is_phantom_data_path(&tp.path) {
                return true;
            }
            if let Some(aliased) = ctx.lookup_alias_path(&tp.path) {
                return is_zst_field_type(aliased, ctx, depth + 1);
            }
            false
        }
        _ => false,
    }
}

enum ZeroLenAlign {
    /// Element alignment is 1 byte; the field can simply be dropped.
    None,
    Req(AlignReq),
    /// The element type can't be emitted, so its alignment is unknown.
    Unsupported,
}

/// For a zero-length array field `[T; 0]`, the alignment it imposes on the
/// following field. Returns `None` if `ty` is not a zero-length array.
fn zero_len_array_align(ty: &Type, ctx: &TypeContext<'_>) -> Option<ZeroLenAlign> {
    let elem = zero_sized_array_elem(ty, ctx)?;
    Some(match type_align(elem, ctx, 0) {
        Some(1) => ZeroLenAlign::None,
        // Scalars and pointers: never bake a host-specific number (u64/f64
        // are 4-aligned on i686 Linux but 8-aligned elsewhere). Rust uses the
        // target C ABI's *member* alignment, which is what `__alignof__` of a
        // struct wrapping the type yields on every target; plain
        // `__alignof__(long long)` returns the *preferred* alignment (8 on
        // i686), and `_Alignof` is neither C99 nor C++.
        Some(_) => match type_to_c(elem, ctx, false, false) {
            Some(c) => ZeroLenAlign::Req(AlignReq::AlignOf(align_helper(&c, ctx))),
            None => ZeroLenAlign::Unsupported,
        },
        None => match type_to_c(elem, ctx, false, false) {
            Some(c) => ZeroLenAlign::Req(AlignReq::AlignOf(c)),
            None => ZeroLenAlign::Unsupported,
        },
    })
}

/// Name of a helper struct `typedef struct genbind_align_T { T x; } genbind_align_T;`
/// used as `__alignof__(genbind_align_T)`; registers its typedef on first use.
/// All data and function pointers share one helper since they have the same
/// alignment on every supported target.
fn align_helper(c_type: &str, ctx: &TypeContext<'_>) -> String {
    let is_pointer = c_type.trim_end().ends_with('*') || c_type.contains("(*");
    let (suffix, field) = if is_pointer {
        ("ptr".to_string(), "void* x".to_string())
    } else {
        let mut suffix = String::new();
        for ch in c_type.trim().chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                suffix.push(ch);
            } else if !suffix.ends_with('_') {
                suffix.push('_');
            }
        }
        (suffix.trim_matches('_').to_string(), format!("{c_type} x"))
    };
    let name = format!("genbind_align_{suffix}");
    if let Some(used) = ctx.referenced_align_helpers {
        used.borrow_mut().insert(name.clone());
    }
    let mut helpers = ctx.align_helpers.borrow_mut();
    if !helpers.iter().any(|(n, _)| n == &name) {
        helpers.push((
            name.clone(),
            format!("typedef struct {name} {{ {field}; }} {name};"),
        ));
    }
    name
}

/// For an array type with any zero-length dimension (`[T; 0]`, `[[T; 0]; 4]`),
/// returns its innermost element type.
fn zero_sized_array_elem<'a>(ty: &'a Type, ctx: &'a TypeContext<'a>) -> Option<&'a Type> {
    let mut current = resolve_type(ty, ctx);
    let mut has_zero_dim = false;
    let mut depth = 0;
    while let Type::Array(arr) = current {
        if depth >= MAX_TYPE_ALIAS_DEPTH {
            return None;
        }
        if format_c_int_expr(&arr.len, ctx, 0).as_deref() == Some("0") {
            has_zero_dim = true;
        }
        current = resolve_type(&arr.elem, ctx);
        depth += 1;
    }
    (depth > 0 && has_zero_dim).then_some(current)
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
            if let Some(aliased) = ctx.lookup_alias_path(&tp.path) {
                return is_nullable_ffi_inner(aliased, ctx, depth + 1);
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
                let is_known_type = tp
                    .path
                    .get_ident()
                    .is_some_and(|ident| ctx.known_types.contains_key(&clean_ident(ident)));
                if !is_known_type && visited.insert(path_to_string(&tp.path)) {
                    if let Some(aliased) = ctx.lookup_alias_path(&tp.path) {
                        ty = aliased;
                        continue;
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
        "c_char" => "char",
        // Rust `char` is a 32-bit Unicode scalar value, not a C `char`.
        "char" => "uint32_t",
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
        "int8_t" => "signed char",
        "int16_t" => "short",
        "int32_t" => "int",
        "int64_t" => "long long",
        "uint8_t" => "unsigned char",
        "uint16_t" => "unsigned short",
        "uint32_t" => "unsigned int",
        "uint64_t" => "unsigned long long",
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
    let result = if !defined {
        if in_pointer || in_fn_ptr {
            if ctx.opaque_types.contains(ident) {
                ident.to_string()
            } else if let Some(kw) = kind.c_keyword() {
                format!("{kw} {ident}")
            } else if kind == ReprCKind::Enum {
                format!("enum {ident}")
            } else {
                ident.to_string()
            }
        } else if ctx.current_name != Some(ident) {
            return None;
        } else {
            ident.to_string()
        }
    } else {
        ident.to_string()
    };
    if let Some(refs) = ctx.referenced_types {
        refs.borrow_mut().insert(ident.to_string());
    }
    Some(result)
}

fn local_opaque_ident(path: &syn::Path, ctx: &TypeContext<'_>) -> Option<String> {
    let first = clean_ident(&path.segments.first()?.ident);
    let local_path =
        path.segments.len() == 1 || matches!(first.as_str(), "crate" | "self" | "super");
    if path.leading_colon.is_some() || !local_path {
        return None;
    }
    let name = clean_ident(&path.segments.last()?.ident);
    ctx.local_types.contains(&name).then_some(name)
}

/// A crate-defined type without `#[repr(C)]` behind a pointer becomes an
/// opaque C struct (`typedef struct Engine Engine;` + `Engine*`).
fn local_opaque_name(path: &syn::Path, ctx: &TypeContext<'_>) -> Option<String> {
    let name = local_opaque_ident(path, ctx)?;
    if let Some(refs) = ctx.referenced_types {
        refs.borrow_mut().insert(name.clone());
    }
    let mut used = ctx.used_local_opaque.borrow_mut();
    if !used.contains(&name) {
        used.push(name.clone());
    }
    Some(name)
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

            // Paths are normalized to `crate::...`; show root items by their plain name.
            let full = path_to_string(&tp.path);
            let raw = full.strip_prefix("crate::").unwrap_or(&full);
            if in_pointer {
                if let Some(name) = local_opaque_name(&tp.path, ctx) {
                    return Some(name);
                }
                // The pointer itself is the `*`; never emit `void**` for `*mut Unknown`.
                eprintln!("Could not find C equivalent for {raw} behind a pointer, using void*");
                return Some("void".to_string());
            }
            if ctx.strict_by_value && !in_fn_ptr {
                eprintln!(
                    "Unknown or external by-value type `{raw}`; cannot emit a layout-compatible C definition"
                );
                return None;
            }
            eprintln!("Could not find C equivalent for {raw}, using void*");
            Some("void*".to_string())
        }
        Type::FnPtr(fn_ptr) => format_fn_ptr(fn_ptr, None, ctx),
        _ if in_pointer => {
            eprintln!("Unsupported Rust pointee type in FFI signature, using void*");
            Some("void".to_string())
        }
        _ if ctx.strict_by_value && !in_fn_ptr => {
            eprintln!(
                "Unsupported Rust by-value type in FFI layout; cannot emit a layout-compatible C definition"
            );
            None
        }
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
            if let Some(const_expr) = ctx.lookup_const_path(&expr_path.path) {
                let expanded = format_c_int_expr(const_expr, ctx, depth + 1)?;
                if is_simple_c_int_token(&expanded) {
                    Some(expanded)
                } else {
                    Some(format!("({expanded})"))
                }
            } else {
                // An unresolved bare identifier is passed through (it may be a
                // C macro); unresolved qualified paths are unsupported.
                expr_path.path.get_ident().map(clean_ident)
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
    if parts.is_empty() {
        // `()` means "unspecified arguments" before C23; `(void)` is a prototype.
        return Some("void".to_string());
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

fn is_ident_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Accepts ASCII and Unicode identifiers (GCC >= 10 and Clang accept UTF-8
/// identifiers in C), so non-ASCII Rust names are passed through unchanged.
fn is_c_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_alphabetic() => chars.all(is_ident_char),
        _ => false,
    }
}

/// Byte index just past the last non-identifier character of `s`, or 0.
/// Always lands on a UTF-8 char boundary.
fn trailing_ident_start(s: &str) -> usize {
    s.char_indices()
        .rev()
        .find(|&(_, c)| !is_ident_char(c))
        .map(|(j, c)| j + c.len_utf8())
        .unwrap_or(0)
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
                if ctx.strict_by_value && !in_fn_ptr {
                    eprintln!(
                        "Unsupported array length expression in FFI layout; cannot emit a layout-compatible C definition"
                    );
                    return None;
                }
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
                    if ctx.strict_by_value && !in_fn_ptr {
                        eprintln!(
                            "Unsupported array length expression in FFI layout; cannot emit a layout-compatible C definition"
                        );
                        return None;
                    }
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
        let ident_start = trailing_ident_start(prefix);
        if ident_start < prefix.len() && is_c_ident(&prefix[ident_start..]) {
            return Some((decl[..ident_start].trim(), &decl[ident_start..]));
        }
        return None;
    }
    let ident_start = trailing_ident_start(decl);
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
                if let Some(aliased) = ctx.lookup_alias_path(&tp.path) {
                    collect_type_deps(aliased, ctx, in_pointer, deps, depth + 1);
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
                        if !is_zst_field_type(&field.ty, ctx, 0)
                            || zero_len_array_align(&field.ty, ctx).is_some()
                        {
                            collect_type_deps(&field.ty, ctx, false, &mut deps, 0);
                        }
                    }
                }
            }
            ReprCItem::Union(it) => {
                for field in &it.fields.named {
                    if !is_zst_field_type(&field.ty, ctx, 0)
                        || zero_len_array_align(&field.ty, ctx).is_some()
                    {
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
    let no_types = HashSet::new();
    let no_used = RefCell::new(Vec::new());
    let no_helpers = RefCell::new(Vec::new());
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
            opaque_types: &no_types,
            local_types: &no_types,
            used_local_opaque: &no_used,
            align_helpers: &no_helpers,
            strict_by_value: false,
            referenced_types: None,
            referenced_align_helpers: None,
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

fn format_layout_prefix(
    kind: &str,
    typename: &str,
    attrs: &[Attribute],
    extra_align: &[AlignReq],
) -> Option<String> {
    let info = parse_repr_c_info(attrs).unwrap_or_default();
    match info.attribute(extra_align) {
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

fn format_enum_declaration(item: &ItemEnum, ctx: &TypeContext<'_>) -> Option<Vec<String>> {
    if !item.generics.params.is_empty() {
        eprintln!(
            "Skipping generic enum `{}`: C does not support generics",
            item.ident
        );
        return None;
    }

    let typename = clean_ident(&item.ident);
    let info = parse_repr_info(&item.attrs);
    if item.variants.is_empty() {
        eprintln!("Skipping uninhabited enum `{typename}`: C enums cannot be empty");
        return None;
    }

    let mut variants = Vec::new();
    for variant in &item.variants {
        if !matches!(variant.fields, Fields::Unit) {
            eprintln!(
                "Skipping enum `{typename}`: variant `{}` carries fields",
                variant.ident
            );
            return None;
        }
        let v_name = clean_ident(&variant.ident);
        if let Some((_, expr)) = &variant.discriminant {
            let Some(val) = format_c_int_expr(expr, ctx, 0) else {
                eprintln!("Skipping enum `{typename}`: unsupported discriminant on `{v_name}`");
                return None;
            };
            variants.push(format!("{v_name} = {val}"));
        } else {
            variants.push(v_name);
        }
    }

    if let Some(int_ty) = &info.int_ty {
        if info.packed.is_some() || info.align.is_some() {
            eprintln!(
                "Skipping enum `{typename}`: packed/align modifiers are not supported on fixed-width enums"
            );
            return None;
        }
        let Some(c_int_ty) = repr_int_to_c_type(int_ty) else {
            eprintln!(
                "Skipping enum `{typename}`: #[repr({int_ty})] cannot be emitted as a compatible C integer type"
            );
            return None;
        };
        return Some(vec![
            format!("typedef {c_int_ty} {typename};"),
            format!("enum {{ {} }};", variants.join(", ")),
        ]);
    }

    let prefix = format_layout_prefix("enum", &typename, &item.attrs, &[])?;
    Some(vec![format!(
        "typedef {prefix} {{ {} }} {typename};",
        variants.join(", ")
    )])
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
    let prefix = format_layout_prefix("struct", &typename, &item.attrs, &[])?;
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
            let packed = parse_repr_c_info(&item.attrs).is_some_and(|i| i.packed.is_some());
            let (body, trailing_align) =
                format_fields(&fields.named, &typename, "struct", packed, true, ctx)?;
            if body.is_empty() {
                return Some(format!("typedef {prefix} {typename};"));
            }
            let prefix = if trailing_align.is_empty() {
                prefix
            } else {
                format_layout_prefix("struct", &typename, &item.attrs, &trailing_align)?
            };
            Some(format!("typedef {prefix} {{ {body}}} {typename};"))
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
    let prefix = format_layout_prefix("union", &typename, &item.attrs, &[])?;
    let packed = parse_repr_c_info(&item.attrs).is_some_and(|i| i.packed.is_some());
    // In a union every member starts at offset 0, so a zero-length array only
    // raises the union's alignment.
    let (body, align) = format_fields(&item.fields.named, &typename, "union", packed, false, ctx)?;
    if body.is_empty() {
        eprintln!("Skipping empty #[repr(C)] union `{typename}`: C unions require members");
        return None;
    }
    let prefix = if align.is_empty() {
        prefix
    } else {
        format_layout_prefix("union", &typename, &item.attrs, &align)?
    };
    Some(format!("typedef {prefix} {{ {body}}} {typename};"))
}

/// Formats named fields as `type name; ...`. Zero-length arrays are dropped;
/// for structs (`sequential`), the alignment they impose is attached to the next
/// field as `__attribute__((aligned(N)))`. Alignment still pending after the last
/// field (or every requirement, for unions) is returned for the type itself.
/// Returns `None`, with a warning, if a field can't be emitted.
fn format_fields(
    fields: &Punctuated<syn::Field, Token![,]>,
    typename: &str,
    kind: &str,
    packed: bool,
    sequential: bool,
    ctx: &TypeContext<'_>,
) -> Option<(String, Vec<AlignReq>)> {
    let field_ctx = TypeContext {
        known_types: ctx.known_types,
        defined_types: ctx.defined_types,
        type_aliases: ctx.type_aliases,
        const_exprs: ctx.const_exprs,
        module: ctx.module,
        current_name: ctx.current_name,
        opaque_types: ctx.opaque_types,
        local_types: ctx.local_types,
        used_local_opaque: ctx.used_local_opaque,
        align_helpers: ctx.align_helpers,
        strict_by_value: true,
        referenced_types: ctx.referenced_types,
        referenced_align_helpers: ctx.referenced_align_helpers,
    };
    let mut body = String::new();
    let mut pending: Vec<AlignReq> = Vec::new();
    for field in fields {
        let field_name = field.ident.as_ref().map(clean_ident).unwrap_or_default();
        if let Some(zla) = zero_len_array_align(&field.ty, &field_ctx) {
            // `repr(packed)` caps every field's alignment at 1.
            match zla {
                _ if packed => {}
                ZeroLenAlign::None => {}
                ZeroLenAlign::Req(req) => pending.push(req),
                ZeroLenAlign::Unsupported => {
                    eprintln!(
                        "Skipping #[repr(C)] {kind} `{typename}`: zero-length array field `{field_name}` has an element type that was not emitted"
                    );
                    return None;
                }
            }
            continue;
        }
        if is_zst_field_type(&field.ty, &field_ctx, 0) {
            continue;
        }
        let Some(mut field_decl) = format_c_decl(&field.ty, Some(&field_name), &field_ctx, false)
        else {
            eprintln!(
                "Skipping #[repr(C)] {kind} `{typename}`: field `{field_name}` uses an unsupported or unemitted type"
            );
            return None;
        };
        if sequential && !pending.is_empty() {
            field_decl.push_str(&format!(" __attribute__(({}))", align_attr_args(&pending)));
            pending.clear();
        }
        body.push_str(&field_decl);
        body.push_str("; ");
    }
    Some((body, pending))
}

fn is_array_type(ty: &Type, ctx: &TypeContext<'_>) -> bool {
    matches!(resolve_type(ty, ctx), Type::Array(_))
}

fn format_fn_declaration(item: &ItemFn, fn_name: &str, ctx: &TypeContext<'_>) -> Option<String> {
    if !item.sig.generics.params.is_empty() {
        eprintln!("Skipping generic exported function `{fn_name}`: C does not support generics");
        return None;
    }

    let mut params = Vec::new();
    for (idx, input) in item.sig.inputs.iter().enumerate() {
        if let FnArg::Typed(pat_type) = input {
            if is_array_type(&pat_type.ty, ctx) {
                eprintln!(
                    "Skipping exported function `{fn_name}`: array-valued parameters are not ABI-compatible with C"
                );
                return None;
            }
            let param_name = match pat_type.pat.as_ref() {
                Pat::Ident(pat_ident) => clean_ident(&pat_ident.ident),
                _ => format!("arg{idx}"),
            };
            let Some(param) = format_c_decl(&pat_type.ty, Some(&param_name), ctx, false) else {
                eprintln!(
                    "Skipping exported function `{fn_name}`: parameter `{param_name}` uses an unsupported or unemitted type"
                );
                return None;
            };
            params.push(param);
        }
    }

    if item.sig.variadic.is_some() {
        params.push("...".to_string());
    }

    let params_str = if params.is_empty() {
        "void".to_string()
    } else {
        params.join(", ")
    };
    let fn_declarator = format!("{fn_name}({params_str})");

    if let ReturnType::Type(_, ret_ty) = &item.sig.output {
        let Some(decl) = format_c_decl(ret_ty, Some(&fn_declarator), ctx, false) else {
            eprintln!(
                "Skipping exported function `{fn_name}`: return type is unsupported or was not emitted"
            );
            return None;
        };
        return Some(format!("extern {decl};"));
    }

    Some(format!("extern void {fn_declarator};"))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Namespace {
    /// Type aliases (`type X = ...;`).
    Type,
    /// Constants (`const X: T = ...;`).
    Value,
}

/// Names visible in one module, used to resolve `use` imports and
/// `super::`/`crate::`/`self::` paths to the module that defines an item.
#[derive(Default)]
struct ModuleScope {
    aliases: HashSet<String>,
    consts: HashSet<String>,
    /// Structs, enums, and unions; these shadow type aliases of the same name.
    other_types: HashSet<String>,
    /// `use a::b::Item as Local;` → `(Local, [a, b, Item])`.
    imports: Vec<(String, Vec<String>)>,
    /// `use a::b::*;` → `[a, b]`.
    globs: Vec<Vec<String>>,
}

struct Resolver {
    scopes: HashMap<String, ModuleScope>,
    modules: HashSet<String>,
    /// Every alias/const name defined anywhere plus every local name bound by
    /// an explicit `use`. A bare name outside this set (`u8`, `Vec`, a struct
    /// name, ...) can never resolve, so lookups for it return immediately.
    known_names: HashSet<String>,
    /// Memoized [`Resolver::resolve_path`] results.
    cache: RefCell<HashMap<PathKey, Option<(String, String)>>>,
}

type LookupKey = (String, String, Namespace);
/// `(module, path segments, namespace)` key for [`Resolver::resolve_path`].
type PathKey = (String, Vec<String>, Namespace);

fn parent_module(module: &str) -> Option<String> {
    if module.is_empty() {
        None
    } else {
        Some(
            module
                .rsplit_once("::")
                .map_or_else(String::new, |(p, _)| p.to_string()),
        )
    }
}

fn join_module(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}::{name}")
    }
}

fn flatten_use_tree(tree: &UseTree, prefix: &mut Vec<String>, scope: &mut ModuleScope) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(clean_ident(&p.ident));
            flatten_use_tree(&p.tree, prefix, scope);
            prefix.pop();
        }
        UseTree::Name(n) => {
            let name = clean_ident(&n.ident);
            if name == "self" {
                if let Some(last) = prefix.last() {
                    scope.imports.push((last.clone(), prefix.clone()));
                }
            } else {
                let mut target = prefix.clone();
                target.push(name.clone());
                scope.imports.push((name, target));
            }
        }
        UseTree::Rename(r) => {
            let local = clean_ident(&r.rename);
            if local == "_" {
                return;
            }
            let name = clean_ident(&r.ident);
            let mut target = prefix.clone();
            if name != "self" {
                target.push(name);
            }
            scope.imports.push((local, target));
        }
        UseTree::Glob(_) => scope.globs.push(prefix.clone()),
        UseTree::Group(g) => {
            for item in &g.items {
                flatten_use_tree(item, prefix, scope);
            }
        }
    }
}

impl Resolver {
    fn new(items: &[CollectedItem]) -> Self {
        let mut scopes: HashMap<String, ModuleScope> = HashMap::new();
        let mut modules = HashSet::new();
        modules.insert(String::new());
        for collected in items {
            let mut m = Some(collected.module.clone());
            while let Some(cur) = m {
                m = parent_module(&cur);
                modules.insert(cur);
            }
            let scope = scopes.entry(collected.module.clone()).or_default();
            match &collected.item {
                Item::Type(it) => {
                    scope.aliases.insert(clean_ident(&it.ident));
                }
                Item::Const(it) => {
                    scope.consts.insert(clean_ident(&it.ident));
                }
                Item::Struct(it) => {
                    scope.other_types.insert(clean_ident(&it.ident));
                }
                Item::Enum(it) => {
                    scope.other_types.insert(clean_ident(&it.ident));
                }
                Item::Union(it) => {
                    scope.other_types.insert(clean_ident(&it.ident));
                }
                // `use ::ext::...` always names an external crate.
                Item::Use(it) if it.leading_colon.is_none() => {
                    flatten_use_tree(&it.tree, &mut Vec::new(), scope);
                }
                _ => {}
            }
        }
        let mut known_names = HashSet::new();
        for scope in scopes.values() {
            known_names.extend(scope.aliases.iter().cloned());
            known_names.extend(scope.consts.iter().cloned());
            known_names.extend(scope.imports.iter().map(|(local, _)| local.clone()));
        }
        Self {
            scopes,
            modules,
            known_names,
            cache: RefCell::new(HashMap::new()),
        }
    }

    fn import_target(&self, module: &str, name: &str) -> Option<&Vec<String>> {
        self.scopes
            .get(module)?
            .imports
            .iter()
            .find(|(local, _)| local == name)
            .map(|(_, target)| target)
    }

    /// Resolves a module path (as written in `from`) to an absolute module path.
    fn resolve_module(&self, from: &str, segs: &[String], depth: usize) -> Option<String> {
        if depth > MAX_USE_RESOLUTION_DEPTH {
            return None;
        }
        let Some((first, rest)) = segs.split_first() else {
            return Some(from.to_string());
        };
        let mut cur = match first.as_str() {
            "crate" => String::new(),
            "self" => from.to_string(),
            "super" => parent_module(from)?,
            name => {
                let child = join_module(from, name);
                if self.modules.contains(&child) {
                    child
                } else if let Some(target) = self.import_target(from, name) {
                    self.resolve_module(from, target, depth + 1)?
                } else if self.modules.contains(name) {
                    name.to_string()
                } else {
                    return None;
                }
            }
        };
        for seg in rest {
            match seg.as_str() {
                "super" => cur = parent_module(&cur)?,
                "self" => {}
                name => {
                    let child = join_module(&cur, name);
                    if self.modules.contains(&child) {
                        cur = child;
                    } else {
                        let target = self.import_target(&cur, name)?;
                        cur = self.resolve_module(&cur, target, depth + 1)?;
                    }
                }
            }
        }
        Some(cur)
    }

    /// Finds the `(module, name)` that defines `name` as seen from `module`,
    /// following explicit (possibly renamed) and glob imports, including re-exports.
    ///
    /// Precedence matches Rust: a local definition beats an explicit `use`,
    /// which beats glob imports (searched in source order). Each
    /// `(module, name, namespace)` is explored at most once per query, so
    /// mutually glob-importing modules (`pub use m::*;` + `use super::*;`) stay
    /// linear instead of exploring every path through the glob graph.
    fn lookup(&self, module: &str, name: &str, ns: Namespace) -> Option<(String, String)> {
        if !self.known_names.contains(name) {
            return None;
        }
        let mut visited: HashSet<LookupKey> = HashSet::new();
        self.lookup_inner(module, name, ns, &mut visited, 0)
    }

    fn lookup_inner(
        &self,
        module: &str,
        name: &str,
        ns: Namespace,
        visited: &mut HashSet<LookupKey>,
        depth: usize,
    ) -> Option<(String, String)> {
        if depth > MAX_LOOKUP_DEPTH || !visited.insert((module.to_string(), name.to_string(), ns)) {
            return None;
        }
        let scope = self.scopes.get(module)?;
        let defs = match ns {
            Namespace::Type => &scope.aliases,
            Namespace::Value => &scope.consts,
        };
        if defs.contains(name) {
            return Some((module.to_string(), name.to_string()));
        }
        if ns == Namespace::Type && scope.other_types.contains(name) {
            return None;
        }
        for (local, target) in &scope.imports {
            if local != name {
                continue;
            }
            if let Some((last, prefix)) = target.split_last() {
                if let Some(m) = self.resolve_module(module, prefix, 0) {
                    if let Some(found) = self.lookup_inner(&m, last, ns, visited, depth + 1) {
                        return Some(found);
                    }
                }
            }
        }
        for glob in &scope.globs {
            if let Some(m) = self.resolve_module(module, glob, 0) {
                if m != module {
                    if let Some(found) = self.lookup_inner(&m, name, ns, visited, depth + 1) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    fn resolve_path(
        &self,
        module: &str,
        segs: &[String],
        ns: Namespace,
    ) -> Option<(String, String)> {
        let key = (module.to_string(), segs.to_vec(), ns);
        if let Some(hit) = self.cache.borrow().get(&key) {
            return hit.clone();
        }
        let result = self.resolve_path_uncached(module, segs, ns);
        self.cache.borrow_mut().insert(key, result.clone());
        result
    }

    fn resolve_path_uncached(
        &self,
        module: &str,
        segs: &[String],
        ns: Namespace,
    ) -> Option<(String, String)> {
        let (last, prefix) = segs.split_last()?;
        if prefix.is_empty() {
            if let Some(found) = self.lookup(module, last, ns) {
                return Some(found);
            }
            let shadowed = ns == Namespace::Type
                && self
                    .scopes
                    .get(module)
                    .is_some_and(|s| s.other_types.contains(last));
            if module.is_empty() || shadowed {
                return None;
            }
            // Fall back to the crate root.
            return self.lookup("", last, ns);
        }
        let m = self.resolve_module(module, prefix, 0)?;
        self.lookup(&m, last, ns)
    }
}

/// Rewrites alias and constant references to absolute `crate::module::Name`
/// paths so later lookups don't depend on the module they appear in.
struct PathRewriter<'r> {
    resolver: &'r Resolver,
    module: String,
}

impl PathRewriter<'_> {
    fn rewrite(&self, path: &mut syn::Path, ns: Namespace) -> bool {
        if path.leading_colon.is_some() || path.segments.iter().any(|s| !s.arguments.is_none()) {
            return false;
        }
        let segs: Vec<String> = path
            .segments
            .iter()
            .map(|s| clean_ident(&s.ident))
            .collect();
        let Some((module, name)) = self.resolver.resolve_path(&self.module, &segs, ns) else {
            return false;
        };
        let Some(last) = path.segments.last() else {
            return false;
        };
        let span = last.ident.span();
        let mut segments = Punctuated::new();
        segments.push(PathSegment::from(Ident::new("crate", span)));
        for part in module.split("::").filter(|s| !s.is_empty()) {
            segments.push(PathSegment::from(Ident::new(part, span)));
        }
        segments.push(PathSegment::from(Ident::new(&name, span)));
        path.segments = segments;
        true
    }
}

impl VisitMut for PathRewriter<'_> {
    // Function bodies never affect generated declarations.
    fn visit_block_mut(&mut self, _block: &mut syn::Block) {}

    fn visit_type_path_mut(&mut self, tp: &mut syn::TypePath) {
        if tp.qself.is_some() || !self.rewrite(&mut tp.path, Namespace::Type) {
            syn::visit_mut::visit_type_path_mut(self, tp);
        }
    }

    fn visit_expr_path_mut(&mut self, ep: &mut syn::ExprPath) {
        if ep.qself.is_none() {
            self.rewrite(&mut ep.path, Namespace::Value);
        }
    }
}

fn normalize_item_paths(items: &mut [CollectedItem]) {
    let resolver = Resolver::new(items);
    for collected in items.iter_mut() {
        if matches!(collected.item, Item::Use(_)) {
            continue;
        }
        let mut rewriter = PathRewriter {
            resolver: &resolver,
            module: collected.module.clone(),
        };
        rewriter.visit_item_mut(&mut collected.item);
    }
}

/// Computes the set of `#[repr(C)]` type names transitively referenced by
/// any exported function signature (used to avoid formatting or warning on
/// completely unreachable internal structs in `exported_only` mode).
fn pre_reachable_repr_c_types(
    repr_c_items: &[ScopedReprCItem<'_>],
    exported_fns: &[(&ItemFn, String, String)],
    known_types: &HashMap<String, ReprCKind>,
    type_aliases: &HashMap<String, HashMap<String, &Type>>,
    const_exprs: &HashMap<String, HashMap<String, &Expr>>,
) -> HashSet<String> {
    let empty_set = HashSet::new();
    let no_used = RefCell::new(Vec::new());
    let no_helpers = RefCell::new(Vec::new());
    let mut item_by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, scoped) in repr_c_items.iter().enumerate() {
        item_by_name
            .entry(scoped.item.name())
            .or_default()
            .push(idx);
    }

    let mut queue = Vec::new();
    let mut seen = HashSet::new();
    for (fn_item, module, _) in exported_fns {
        if !fn_item.sig.generics.params.is_empty() {
            continue;
        }
        let ctx = TypeContext {
            known_types,
            defined_types: &empty_set,
            type_aliases,
            const_exprs,
            module,
            current_name: None,
            opaque_types: &empty_set,
            local_types: &empty_set,
            used_local_opaque: &no_used,
            align_helpers: &no_helpers,
            strict_by_value: false,
            referenced_types: None,
            referenced_align_helpers: None,
        };
        let mut deps = TypeDeps::default();
        for input in &fn_item.sig.inputs {
            if let FnArg::Typed(pat_type) = input {
                collect_type_deps(&pat_type.ty, &ctx, false, &mut deps, 0);
            }
        }
        if let ReturnType::Type(_, ret_ty) = &fn_item.sig.output {
            collect_type_deps(ret_ty, &ctx, false, &mut deps, 0);
        }
        for name in deps.value.into_iter().chain(deps.pointer) {
            if seen.insert(name.clone()) {
                queue.push(name);
            }
        }
    }

    while let Some(name) = queue.pop() {
        let Some(indices) = item_by_name.get(&name) else {
            continue;
        };
        for &idx in indices {
            let scoped = &repr_c_items[idx];
            let ctx = TypeContext {
                known_types,
                defined_types: &empty_set,
                type_aliases,
                const_exprs,
                module: &scoped.module,
                current_name: None,
                opaque_types: &empty_set,
                local_types: &empty_set,
                used_local_opaque: &no_used,
                align_helpers: &no_helpers,
                strict_by_value: false,
                referenced_types: None,
                referenced_align_helpers: None,
            };
            let deps = scoped.item.deps(&ctx);
            for dep in deps.value.into_iter().chain(deps.pointer) {
                if seen.insert(dep.clone()) {
                    queue.push(dep);
                }
            }
        }
    }

    seen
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
/// assert_eq!(decls, vec!["extern int ping(void);"]);
///
/// let _ = fs::remove_dir_all(&dir);
/// ```
pub fn try_get_c_declarations(input_src: &Path) -> Result<Vec<String>, Error> {
    collect_c_declarations(input_src, &HeaderOptions::default()).map(|(decls, _)| decls)
}

/// Like [`try_get_c_declarations`], applying [`HeaderOptions`] such as
/// [`HeaderOptions::features`], [`HeaderOptions::cfgs`], and
/// [`HeaderOptions::exported_only`].
///
/// # Errors
///
/// Returns [`Error::Io`] if reading fails, [`Error::Parse`] on syntax errors,
/// or [`Error::MissingModule`] if a `mod <name>;` file can't be found.
pub fn try_get_c_declarations_with_options(
    input_src: &Path,
    options: &HeaderOptions,
) -> Result<Vec<String>, Error> {
    collect_c_declarations(input_src, options).map(|(decls, _)| decls)
}

/// Like [`try_get_c_declarations`], also returning the sorted canonical paths
/// of every Rust source file parsed (including traversed `mod` files).
///
/// This is useful in `build.rs` scripts so every dependency can be passed to
/// `cargo:rerun-if-changed=...`.
///
/// # Errors
///
/// Returns [`Error::Io`] if reading fails, [`Error::Parse`] on syntax errors,
/// or [`Error::MissingModule`] if a `mod <name>;` file can't be found.
pub fn try_get_c_declarations_with_deps(
    input_src: &Path,
) -> Result<(Vec<String>, Vec<PathBuf>), Error> {
    collect_c_declarations(input_src, &HeaderOptions::default())
}

/// Like [`try_get_c_declarations_with_deps`], applying [`HeaderOptions`].
///
/// # Errors
///
/// Returns [`Error::Io`] if reading fails, [`Error::Parse`] on syntax errors,
/// or [`Error::MissingModule`] if a `mod <name>;` file can't be found.
pub fn try_get_c_declarations_with_options_and_deps(
    input_src: &Path,
    options: &HeaderOptions,
) -> Result<(Vec<String>, Vec<PathBuf>), Error> {
    collect_c_declarations(input_src, options)
}

/// Declarations plus the canonical paths of every source file that was parsed.
fn collect_c_declarations(
    input_src: &Path,
    options: &HeaderOptions,
) -> Result<(Vec<String>, Vec<PathBuf>), Error> {
    let cfg_env = CfgEnv::from_options(options);
    let mut visited = HashSet::new();
    let mut all_items = Vec::new();
    collect_items_from_file(input_src, true, "", &cfg_env, &mut visited, &mut all_items)?;
    let mut source_files: Vec<PathBuf> = visited.into_iter().collect();
    source_files.sort();
    normalize_item_paths(&mut all_items);

    let mut known_types = HashMap::new();
    let mut type_aliases: HashMap<String, HashMap<String, &Type>> = HashMap::new();
    let mut const_exprs: HashMap<String, HashMap<String, &Expr>> = HashMap::new();
    let mut repr_c_items = Vec::new();
    let mut exported_fns: Vec<(&ItemFn, String, String)> = Vec::new();
    let mut local_types: HashSet<String> = HashSet::new();

    for collected in &all_items {
        match &collected.item {
            Item::Enum(it) if has_repr_c_or_int_attr(&it.attrs) => {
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
            Item::Struct(it) => {
                local_types.insert(clean_ident(&it.ident));
            }
            Item::Enum(it) => {
                local_types.insert(clean_ident(&it.ident));
            }
            Item::Union(it) => {
                local_types.insert(clean_ident(&it.ident));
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
            Item::Fn(it)
                if has_no_mangle_attr(&it.attrs)
                    || extract_export_name_attr(&it.attrs).is_some() =>
            {
                let explicit_export = extract_export_name_attr(&it.attrs);
                if has_c_compatible_abi(it) {
                    let symbol_name = match explicit_export {
                        Some(name) if is_c_ident(&name) => name,
                        Some(name) => {
                            eprintln!(
                                "Skipping #[export_name = \"{name}\"] function `{}`: exported symbol is not a valid C identifier",
                                it.sig.ident
                            );
                            continue;
                        }
                        None => clean_ident(&it.sig.ident),
                    };
                    exported_fns.push((it, collected.module.clone(), symbol_name));
                } else {
                    let abi = it
                        .sig
                        .abi
                        .as_ref()
                        .and_then(|abi| abi.name.as_ref())
                        .map_or_else(|| "Rust".to_string(), |name| name.value());
                    let attr_label = if explicit_export.is_some() {
                        "#[export_name]"
                    } else {
                        "#[no_mangle]"
                    };
                    eprintln!(
                        "Skipping {attr_label} function `{}`: it uses the \"{abi}\" ABI; declare it `extern \"C\"` to call it from C",
                        it.sig.ident
                    );
                }
            }
            _ => {}
        }
    }

    // A name defined both with and without `#[repr(C)]` is treated as the C type.
    local_types.retain(|name| !known_types.contains_key(name));
    if options.exported_only {
        let pre_reachable = pre_reachable_repr_c_types(
            &repr_c_items,
            &exported_fns,
            &known_types,
            &type_aliases,
            &const_exprs,
        );
        repr_c_items.retain(|scoped| pre_reachable.contains(&scoped.item.name()));
    }

    let mut defined_types = HashSet::new();
    let mut opaque_types: HashSet<String> = HashSet::new();
    let used_local_opaque = RefCell::new(Vec::new());
    let align_helpers = RefCell::new(Vec::new());
    let mut emitted_types: Vec<(String, Vec<String>)> = Vec::new();
    let mut type_deps: HashMap<String, HashSet<String>> = HashMap::new();
    let mut type_helpers: HashMap<String, HashSet<String>> = HashMap::new();

    for scoped in order_repr_c_items(repr_c_items, &known_types, &type_aliases, &const_exprs) {
        let item_name = scoped.item.name();
        let item_refs = RefCell::new(HashSet::new());
        let item_helpers = RefCell::new(HashSet::new());
        let ctx = TypeContext {
            known_types: &known_types,
            defined_types: &defined_types,
            type_aliases: &type_aliases,
            const_exprs: &const_exprs,
            module: &scoped.module,
            current_name: Some(&item_name),
            opaque_types: &opaque_types,
            local_types: &local_types,
            used_local_opaque: &used_local_opaque,
            align_helpers: &align_helpers,
            strict_by_value: false,
            referenced_types: Some(&item_refs),
            referenced_align_helpers: Some(&item_helpers),
        };
        let decls = match scoped.item {
            ReprCItem::Enum(it) => format_enum_declaration(it, &ctx),
            ReprCItem::Struct(it) => format_struct_declaration(it, &ctx).map(|d| vec![d]),
            ReprCItem::Union(it) => format_union_declaration(it, &ctx).map(|d| vec![d]),
        };
        if let Some(ds) = decls {
            defined_types.insert(item_name.clone());
            type_deps
                .entry(item_name.clone())
                .or_default()
                .extend(item_refs.into_inner());
            type_helpers
                .entry(item_name.clone())
                .or_default()
                .extend(item_helpers.into_inner());
            emitted_types.push((item_name, ds));
        } else if !defined_types.contains(&item_name) && !opaque_types.contains(&item_name) {
            // Keep pointers to the skipped type valid C by declaring it opaque.
            eprintln!(
                "Emitting opaque forward declaration `typedef struct {item_name} {item_name};` for skipped #[repr(C)] type `{item_name}`"
            );
            emitted_types.push((
                item_name.clone(),
                vec![format!("typedef struct {item_name} {item_name};")],
            ));
            opaque_types.insert(item_name);
        }
    }

    let mut fn_decls = Vec::new();
    let mut fn_root_types = HashSet::new();
    for (fn_item, module, symbol_name) in exported_fns {
        let fn_refs = RefCell::new(HashSet::new());
        let ctx = TypeContext {
            known_types: &known_types,
            defined_types: &defined_types,
            type_aliases: &type_aliases,
            const_exprs: &const_exprs,
            module: &module,
            current_name: None,
            opaque_types: &opaque_types,
            local_types: &local_types,
            used_local_opaque: &used_local_opaque,
            align_helpers: &align_helpers,
            strict_by_value: false,
            referenced_types: Some(&fn_refs),
            referenced_align_helpers: None,
        };
        if let Some(d) = format_fn_declaration(fn_item, &symbol_name, &ctx) {
            fn_root_types.extend(fn_refs.into_inner());
            fn_decls.push(d);
        }
    }

    let mut c_declarations = Vec::new();
    let (reachable_types, needed_helpers) = if options.exported_only {
        let mut reachable = HashSet::new();
        let mut needed_helpers = HashSet::new();
        let mut queue: Vec<String> = fn_root_types.into_iter().collect();
        while let Some(name) = queue.pop() {
            if !reachable.insert(name.clone()) {
                continue;
            }
            if let Some(helpers) = type_helpers.get(&name) {
                needed_helpers.extend(helpers.iter().cloned());
            }
            if let Some(deps) = type_deps.get(&name) {
                for dep in deps {
                    if !reachable.contains(dep) {
                        queue.push(dep.clone());
                    }
                }
            }
        }
        (Some(reachable), Some(needed_helpers))
    } else {
        (None, None)
    };

    for (item_name, ds) in emitted_types {
        if reachable_types
            .as_ref()
            .is_none_or(|r| r.contains(&item_name))
        {
            c_declarations.extend(ds);
        }
    }
    c_declarations.extend(fn_decls);

    let forward: Vec<String> = used_local_opaque
        .into_inner()
        .into_iter()
        .filter(|name| reachable_types.as_ref().is_none_or(|r| r.contains(name)))
        .map(|name| {
            eprintln!(
                "Emitting opaque forward declaration for non-#[repr(C)] type `{name}` used behind a pointer"
            );
            format!("typedef struct {name} {name};")
        })
        .collect();
    if !forward.is_empty() {
        c_declarations.splice(0..0, forward);
    }
    let helpers: Vec<String> = align_helpers
        .into_inner()
        .into_iter()
        .filter(|(name, _)| needed_helpers.as_ref().is_none_or(|h| h.contains(name)))
        .map(|(_, decl)| decl)
        .collect();
    if !helpers.is_empty() {
        c_declarations.splice(0..0, helpers);
    }

    Ok((c_declarations, source_files))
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

/// Options controlling how [`try_write_c_header_with_options`] wraps the declarations.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HeaderOptions {
    /// Emit only the declarations: no include guard, no `#include` lines, and
    /// no `extern "C"` wrapper. Use this for consumers that can't handle
    /// preprocessor directives, such as LuaJIT's `ffi.cdef`.
    pub raw: bool,
    /// Custom include guard macro name for `#ifndef` / `#define` / `#endif`.
    /// When `None` (and [`HeaderOptions::pragma_once`] is `false`), a guard
    /// name is derived from the output file name (see `GENBIND_<NAME>_H`).
    pub guard: Option<String>,
    /// Emit `#pragma once` instead of `#ifndef` / `#define` / `#endif`.
    pub pragma_once: bool,
    /// Always emit `#include <stdbool.h>`, `#include <stddef.h>`, and
    /// `#include <stdint.h>` instead of only the headers detected from the
    /// declarations.
    pub include_std: bool,
    /// Only emit type definitions and opaque forward declarations transitively
    /// referenced by exported `#[no_mangle]` / `#[export_name]` functions.
    pub exported_only: bool,
    /// Cargo feature names enabled when evaluating `#[cfg(feature = "...")]`
    /// attributes. Any feature not listed here evaluates to `false`.
    pub features: Vec<String>,
    /// Additional `#[cfg(...)]` flags (`"NAME"` or `"NAME=VALUE"`). Unspecified
    /// non-`feature`, non-`test` keys remain unknown and are kept.
    pub cfgs: Vec<String>,
}

impl HeaderOptions {
    /// Default options: a self-contained C/C++ header.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`HeaderOptions::raw`].
    #[must_use]
    pub fn raw(mut self, raw: bool) -> Self {
        self.raw = raw;
        self
    }

    /// Sets [`HeaderOptions::guard`].
    #[must_use]
    pub fn guard(mut self, guard: impl Into<String>) -> Self {
        self.guard = Some(guard.into());
        self
    }

    /// Sets [`HeaderOptions::pragma_once`].
    #[must_use]
    pub fn pragma_once(mut self, pragma_once: bool) -> Self {
        self.pragma_once = pragma_once;
        self
    }

    /// Sets [`HeaderOptions::include_std`].
    #[must_use]
    pub fn include_std(mut self, include_std: bool) -> Self {
        self.include_std = include_std;
        self
    }

    /// Sets [`HeaderOptions::exported_only`].
    #[must_use]
    pub fn exported_only(mut self, exported_only: bool) -> Self {
        self.exported_only = exported_only;
        self
    }

    /// Sets [`HeaderOptions::features`].
    #[must_use]
    pub fn features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.features = features.into_iter().map(Into::into).collect();
        self
    }

    /// Sets [`HeaderOptions::cfgs`].
    #[must_use]
    pub fn cfgs<I, S>(mut self, cfgs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.cfgs = cfgs.into_iter().map(Into::into).collect();
        self
    }
}

/// Sanitizes an explicit include guard macro name to an ASCII C identifier.
fn sanitize_guard_name(raw: &str) -> String {
    let mut guard = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            guard.push(ch);
        } else {
            guard.push('_');
        }
    }
    if guard.is_empty() {
        return "GENBIND_HEADER_H".to_string();
    }
    if guard.starts_with(|c: char| c.is_ascii_digit()) {
        guard.insert(0, '_');
    }
    guard
}

/// Include guard macro for `output_path`: `GENBIND_` followed by the file
/// name upper-cased, with every character that isn't an ASCII letter or digit
/// replaced by `_` (e.g. `my-lib.h` → `GENBIND_MY_LIB_H`).
fn include_guard_name(output_path: &Path) -> String {
    let file_name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut guard = String::from("GENBIND_");
    for ch in file_name.chars() {
        if ch.is_ascii_alphanumeric() {
            guard.push(ch.to_ascii_uppercase());
        } else {
            guard.push('_');
        }
    }
    if guard.len() == "GENBIND_".len() {
        guard.push_str("HEADER_H");
    }
    guard
}

/// Standard headers that declare types used by `declarations`.
fn required_includes(declarations: &[String], include_std: bool) -> Vec<&'static str> {
    if include_std {
        return vec!["stdbool.h", "stddef.h", "stdint.h"];
    }
    let mut idents = HashSet::new();
    for decl in declarations {
        idents.extend(
            decl.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|t| !t.is_empty()),
        );
    }
    let uses_stdint = idents.iter().any(|t| {
        matches!(
            *t,
            "int8_t"
                | "int16_t"
                | "int32_t"
                | "int64_t"
                | "uint8_t"
                | "uint16_t"
                | "uint32_t"
                | "uint64_t"
                | "intptr_t"
                | "uintptr_t"
        )
    });
    let mut includes = Vec::new();
    if idents.contains("bool") {
        includes.push("stdbool.h");
    }
    if idents.contains("size_t") || idents.contains("ptrdiff_t") {
        includes.push("stddef.h");
    }
    if uses_stdint {
        includes.push("stdint.h");
    }
    includes
}

/// Renders the header text for `declarations` (see [`HeaderOptions`]).
fn render_c_header(declarations: &[String], output_path: &Path, options: &HeaderOptions) -> String {
    let mut body = String::new();
    for decl in declarations {
        body.push_str(decl);
        body.push('\n');
    }
    if options.raw {
        return body;
    }
    let guard = if options.pragma_once {
        None
    } else {
        Some(
            options
                .guard
                .as_deref()
                .map(sanitize_guard_name)
                .unwrap_or_else(|| include_guard_name(output_path)),
        )
    };
    let mut out = match &guard {
        Some(g) => format!("#ifndef {g}\n#define {g}\n\n"),
        None => "#pragma once\n\n".to_string(),
    };
    let includes = required_includes(declarations, options.include_std);
    for include in &includes {
        out.push_str(&format!("#include <{include}>\n"));
    }
    if !includes.is_empty() {
        out.push('\n');
    }
    out.push_str("#ifdef __cplusplus\nextern \"C\" {\n#endif\n\n");
    out.push_str(&body);
    if !body.is_empty() {
        out.push('\n');
    }
    out.push_str("#ifdef __cplusplus\n}\n#endif\n");
    if let Some(g) = guard {
        out.push_str(&format!("\n#endif /* {g} */\n"));
    }
    out
}

/// True if `a` and `b` name the same existing file (following symlinks; on
/// Unix this compares device and inode, so hard links are detected too).
fn is_same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(ca), Ok(cb)) => ca == cb,
            _ => false,
        }
    }
}

/// Generates a C header from `input_path` and writes it to `output_path`.
///
/// The header has an include guard derived from the output file name, the
/// `#include`s its declarations need (`<stdbool.h>`, `<stddef.h>`,
/// `<stdint.h>`), and an `extern "C"` block for C++. Use
/// [`try_write_c_header_with_options`] with [`HeaderOptions::raw`] for bare
/// declarations (LuaJIT `ffi.cdef`).
///
/// # Errors
///
/// Returns [`Error`] if reading/parsing `input_path` fails, if `output_path`
/// is one of the parsed Rust source files ([`Error::OutputIsSource`]; nothing
/// is written), or if writing to `output_path` fails.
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
/// assert!(content.starts_with("#ifndef GENBIND_OUT_H\n#define GENBIND_OUT_H\n"));
/// assert!(content.contains("extern void hello(void);"));
///
/// let _ = fs::remove_dir_all(&dir);
/// ```
pub fn try_write_c_header(input_path: &Path, output_path: &Path) -> Result<(), Error> {
    try_write_c_header_with_options(input_path, output_path, &HeaderOptions::default())
}

/// Like [`try_write_c_header`], with [`HeaderOptions`].
///
/// # Errors
///
/// Same as [`try_write_c_header`].
///
/// # Example
///
/// ```
/// use std::fs;
/// use genbind::HeaderOptions;
///
/// let dir = std::env::temp_dir().join("genbind_doctest_try_write_raw");
/// fs::create_dir_all(&dir).unwrap();
/// let src = dir.join("lib.rs");
/// let header = dir.join("out.h");
/// fs::write(&src, "#[unsafe(no_mangle)] pub extern \"C\" fn hello() {}").unwrap();
///
/// genbind::try_write_c_header_with_options(&src, &header, &HeaderOptions::new().raw(true))
///     .unwrap();
/// let content = fs::read_to_string(&header).unwrap();
/// assert_eq!(content, "extern void hello(void);\n");
///
/// let _ = fs::remove_dir_all(&dir);
/// ```
pub fn try_write_c_header_with_options(
    input_path: &Path,
    output_path: &Path,
    options: &HeaderOptions,
) -> Result<(), Error> {
    try_write_c_header_with_deps(input_path, output_path, options).map(|_| ())
}

/// Like [`try_write_c_header_with_options`], also returning the sorted
/// canonical paths of every Rust source file parsed (including traversed `mod`
/// files) for `cargo:rerun-if-changed=...` tracking in `build.rs`.
///
/// # Errors
///
/// Same as [`try_write_c_header`].
pub fn try_write_c_header_with_deps(
    input_path: &Path,
    output_path: &Path,
    options: &HeaderOptions,
) -> Result<Vec<PathBuf>, Error> {
    let (declarations, source_files) = collect_c_declarations(input_path, options)?;
    // Check before creating (and truncating) the output file.
    for source_file in std::iter::once(input_path).chain(source_files.iter().map(PathBuf::as_path))
    {
        if is_same_file(source_file, output_path) {
            return Err(Error::OutputIsSource {
                output: output_path.to_path_buf(),
                source_file: source_file.to_path_buf(),
            });
        }
    }
    let text = render_c_header(&declarations, output_path, options);
    let out_file = File::create(output_path).map_err(|source| Error::Io {
        path: output_path.to_path_buf(),
        source,
    })?;
    let mut writer = BufWriter::new(out_file);
    writer
        .write_all(text.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|source| Error::Io {
            path: output_path.to_path_buf(),
            source,
        })?;
    Ok(source_files)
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

/// Convenience wrapper around [`try_write_c_header_with_options`] that panics on error.
///
/// # Panics
///
/// Panics if `input_path` does not exist or reading/writing fails.
pub fn write_c_header_with_options(input_path: &Path, output_path: &Path, options: &HeaderOptions) {
    if !input_path.exists() {
        panic!("{} does not exist", input_path.display());
    }
    try_write_c_header_with_options(input_path, output_path, options)
        .unwrap_or_else(|e| panic!("{e}"));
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
        assert!(declarations.contains(&String::from("extern void simple(void);")));
        // Make sure only non-mangled functions are reported.
        assert!(!declarations.contains(&String::from("extern void mangled(void);")));
        // #[no_mangle] Rust-ABI functions can't be called from C.
        assert!(
            !declarations
                .iter()
                .any(|d| d.contains("rust_abi_no_mangle"))
        );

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
        assert!(declarations.contains(&String::from("extern void with_unsafe_keyword(void);")));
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
            "extern void with_libcint8_t_parameter(signed char p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint16_t_parameter(short p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint32_t_parameter(int p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_libcint64_t_parameter(long long p);",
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
            "extern void with_libcuint64_t_parameter(unsigned long long p);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_const_char_ptr(const char* c_str);",
        )));
        assert!(declarations.contains(&String::from(
            "extern void with_two_parameters(int i, long l);",
        )));
        assert!(declarations.contains(&String::from("extern bool with_bool_return_type(void);")));
        assert!(declarations.contains(&String::from("extern int with_int_return_type(void);")));
        // repr(C) struct pointers as parameters.
        assert!(declarations.contains(&String::from(
            "extern void with_struct_ptr_parameter(StructWithReprC* struct_struct_ptr, StructWithReprC** nested_struct_ptr_ptr);"
        )));
        // Boxed struct pointer (allocated on heap by std::boxed::Box<T>).
        assert!(declarations.contains(&String::from(
            "extern StructWithReprC* new_struct_on_heap(void);",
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

        assert!(written.contains("extern int from_sub(void);"));
        assert!(written.contains("extern unsigned int from_leaf(void);"));
        assert!(written.contains("extern int from_inline(int type);"));
        assert!(written.contains("extern bool from_custom_path(void);"));
        assert!(written.contains("extern unsigned char from_inline_path(void);"));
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
pub extern "C" fn generic_fn<T>(x: T) -> T { x }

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
                || d.contains("GenericStruct {")
                || d.contains("TaggedEnum {")
                || d.contains("generic_fn")
                || d.contains("consume_tuple(")),
            "Unexpected declarations: {decls:?}"
        );
        // Skipped #[repr(C)] types become opaque so pointers to them stay valid C.
        for name in [
            "GenericStruct",
            "TupleStruct",
            "TaggedEnum",
            "EmptyEnum",
            "EmptyUnion",
        ] {
            assert!(
                decls.contains(&format!("typedef struct {name} {name};")),
                "{name}: {decls:?}"
            );
        }
        assert!(decls.contains(&String::from(
            "extern void consume_tuple_ptr(TupleStruct* p);"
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
        assert!(decls.contains(&String::from("extern int from_pkg_mod_rs(void);")));
        assert!(decls.contains(&String::from("extern int from_pkg_sub(void);")));
        assert_eq!(
            decls
                .iter()
                .filter(|d| d.as_str() == "extern void shared_once(void);")
                .count(),
            1
        );
        assert!(decls.contains(&String::from(
            "typedef struct CyclicFallbacks CyclicFallbacks;"
        )));
        assert!(
            !decls.iter().any(|d| d.contains("void* bad_")),
            "{decls:#?}"
        );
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
                "typedef struct AlignPad { unsigned char a; unsigned char b __attribute__((aligned(__alignof__(genbind_align_unsigned_long_long)))); } AlignPad;"
            )),
            "{decls:?}"
        );
        assert!(
            decls.contains(&String::from(
                "typedef enum ShiftFlags { A = 1 << 3, B } ShiftFlags;"
            )),
            "{decls:?}"
        );
        let bad_disc: Vec<_> = decls.iter().filter(|d| d.contains("BadDisc")).collect();
        assert_eq!(
            bad_disc,
            vec!["typedef struct BadDisc BadDisc;"],
            "{decls:?}"
        );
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

    /// Writes `files` (relative path, contents) into a temp dir and returns the
    /// declarations generated from `lib.rs`.
    fn decls_for(name: &str, files: &[(&str, &str)]) -> Vec<String> {
        let dir = TempDir::new(name);
        for (rel, contents) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        try_get_c_declarations(&dir.path().join("lib.rs")).unwrap()
    }

    fn assert_has(decls: &[String], expected: &str) {
        assert!(
            decls.iter().any(|d| d == expected),
            "missing `{expected}` in {decls:#?}"
        );
    }

    #[test]
    fn regression_non_ascii_identifiers_do_not_panic() {
        let decls = decls_for(
            "unicode_idents",
            &[(
                "lib.rs",
                r#"
#[repr(C)] pub struct Größe { pub wert: i32, pub maß: u8 }
#[unsafe(no_mangle)] pub extern "C" fn groesse_neu(größe: i32) -> Größe { todo!() }
#[unsafe(no_mangle)] pub extern "C" fn größe_von(p: *const Größe, 名前: u8) -> i32 { 0 }
#[repr(C)] pub struct Cb { pub f: extern "C" fn(wert_ä: i32) -> i32 }
"#,
            )],
        );
        assert_has(
            &decls,
            "typedef struct Größe { int wert; unsigned char maß; } Größe;",
        );
        assert_has(&decls, "extern Größe groesse_neu(int größe);");
        assert_has(
            &decls,
            "extern int größe_von(const Größe* p, unsigned char 名前);",
        );
        assert_has(&decls, "typedef struct Cb { int (*f)(int wert_ä); } Cb;");
    }

    #[test]
    fn regression_consts_resolve_through_use_and_qualified_paths() {
        let decls = decls_for(
            "scoped_consts",
            &[
                (
                    "lib.rs",
                    r#"
pub const N: usize = 4;
pub const BASE: isize = 10;
pub mod sub;
pub mod shadow;
pub mod glob_user;
pub mod nested {
    pub const M: usize = 3;
    pub mod deeper {
        #[repr(C)] pub struct ViaSuperSuper { pub a: [u8; super::super::N] }
        #[repr(C)] pub struct ViaSuperM { pub a: [u8; super::M] }
    }
    pub mod reexport {
        pub use crate::sub::LOCAL as RENAMED;
    }
}
"#,
                ),
                (
                    "sub.rs",
                    r#"
use crate::N;
use crate::BASE as B;
pub const LOCAL: usize = 6;
#[repr(C)] pub struct ViaUse { pub a: [u8; N] }
#[repr(C)] pub struct ViaSuper { pub a: [u8; super::N] }
#[repr(C)] pub struct ViaCrate { pub a: [u8; crate::N] }
#[repr(C)] pub struct ViaSelf { pub a: [u8; self::LOCAL] }
#[repr(C)] pub struct ViaModPath { pub a: [u8; crate::nested::M * 2] }
#[repr(C)] pub struct ViaReexport { pub a: [u8; crate::nested::reexport::RENAMED] }
#[repr(C)] pub enum Code { First = B, Second = B + 1, Third = crate::BASE * 2 }
"#,
                ),
                (
                    "shadow.rs",
                    r#"
pub const N: usize = 9;
#[repr(C)] pub struct Shadowed { pub a: [u8; N], pub b: [u8; crate::N] }
"#,
                ),
                (
                    "glob_user.rs",
                    r#"
use crate::nested::*;
#[repr(C)] pub struct ViaGlob { pub a: [u8; M] }
// `N` is neither defined nor imported here, so it falls back to the crate root.
#[repr(C)] pub struct RootFallback { pub a: [u8; N] }
"#,
                ),
            ],
        );
        assert_has(
            &decls,
            "typedef struct ViaUse { unsigned char a[4]; } ViaUse;",
        );
        assert_has(
            &decls,
            "typedef struct ViaSuper { unsigned char a[4]; } ViaSuper;",
        );
        assert_has(
            &decls,
            "typedef struct ViaCrate { unsigned char a[4]; } ViaCrate;",
        );
        assert_has(
            &decls,
            "typedef struct ViaSelf { unsigned char a[6]; } ViaSelf;",
        );
        assert_has(
            &decls,
            "typedef struct ViaModPath { unsigned char a[3 * 2]; } ViaModPath;",
        );
        assert_has(
            &decls,
            "typedef struct ViaReexport { unsigned char a[6]; } ViaReexport;",
        );
        assert_has(
            &decls,
            "typedef struct ViaSuperSuper { unsigned char a[4]; } ViaSuperSuper;",
        );
        assert_has(
            &decls,
            "typedef struct ViaSuperM { unsigned char a[3]; } ViaSuperM;",
        );
        assert_has(
            &decls,
            "typedef struct ViaGlob { unsigned char a[3]; } ViaGlob;",
        );
        assert_has(
            &decls,
            "typedef struct RootFallback { unsigned char a[4]; } RootFallback;",
        );
        assert_has(
            &decls,
            "typedef enum Code { First = 10, Second = 10 + 1, Third = 10 * 2 } Code;",
        );
        // A module-local constant shadows the crate root's.
        assert_has(
            &decls,
            "typedef struct Shadowed { unsigned char a[9]; unsigned char b[4]; } Shadowed;",
        );
        // No unresolved identifiers leak into the C output.
        assert!(
            !decls
                .iter()
                .any(|d| d.contains("[N]") || d.contains("= B") || d.contains("[M]")),
            "{decls:#?}"
        );
    }

    #[test]
    fn regression_aliases_resolve_through_use_and_qualified_paths() {
        let decls = decls_for(
            "scoped_aliases",
            &[
                (
                    "lib.rs",
                    r#"
pub type Id = u64;
#[repr(C)] pub struct Point { pub x: i32 }
pub type PointAlias = Point;
pub mod sub;
pub mod other {
    pub type Id = u16;
    pub type Chained = crate::Id;
    #[repr(C)] pub struct Local { pub id: Id, pub root: super::Id, pub chained: Chained }
}
"#,
                ),
                (
                    "sub.rs",
                    r#"
use crate::{Id, PointAlias};
use crate::other::Id as SmallId;
use crate::other::Chained;
#[repr(C)] pub struct Rec {
    pub id: Id,
    pub p: PointAlias,
    pub q: crate::Id,
    pub r: super::Id,
    pub s: SmallId,
    pub t: crate::other::Id,
    pub u: Chained,
    pub v: *const PointAlias,
    pub w: [Id; 2],
}
#[unsafe(no_mangle)] pub extern "C" fn rec_id(id: Id, small: SmallId) -> Id { id }
"#,
                ),
            ],
        );
        assert_has(
            &decls,
            "typedef struct Rec { unsigned long long id; Point p; unsigned long long q; unsigned long long r; unsigned short s; unsigned short t; unsigned long long u; const Point* v; unsigned long long w[2]; } Rec;",
        );
        assert_has(
            &decls,
            "typedef struct Local { unsigned short id; unsigned long long root; unsigned long long chained; } Local;",
        );
        assert_has(
            &decls,
            "extern unsigned long long rec_id(unsigned long long id, unsigned short small);",
        );
        assert!(!decls.iter().any(|d| d.contains("void*")), "{decls:#?}");
    }

    #[test]
    fn regression_zero_length_arrays_align_the_next_field() {
        let decls = decls_for(
            "zero_len_arrays",
            &[(
                "lib.rs",
                r#"
#[repr(C)] pub struct Mid { pub a: u8, pub z: [u64; 0], pub b: u8 }
#[repr(C)] pub struct Tail { pub a: u8, pub b: u16, pub z: [u32; 0] }
#[repr(C, align(16))] pub struct TailAligned { pub a: u8, pub z: [u64; 0] }
#[repr(C, packed)] pub struct Packed { pub a: u8, pub z: [u64; 0], pub b: u8 }
#[repr(C)] pub union U { pub a: u8, pub z: [u32; 0] }
#[repr(C)] pub struct Elem { pub x: u16, pub z: [Mid; 0], pub y: u8 }
#[repr(C)] pub struct TwoInARow { pub a: u8, pub z1: [u16; 0], pub z2: [u64; 0], pub b: [u8; 3] }
#[repr(C)] pub struct ByteZla { pub a: u8, pub z: [u8; 0], pub b: u8 }
#[repr(C)] pub struct InnerZero { pub a: u8, pub z: [[u32; 0]; 4], pub b: u8 }
#[repr(C)] pub struct OnlyZla { pub z: [u64; 0] }
"#,
            )],
        );
        assert_has(
            &decls,
            "typedef struct Mid { unsigned char a; unsigned char b __attribute__((aligned(__alignof__(genbind_align_unsigned_long_long)))); } Mid;",
        );
        assert_has(
            &decls,
            "typedef struct __attribute__((aligned(__alignof__(genbind_align_unsigned_int)))) Tail { unsigned char a; unsigned short b; } Tail;",
        );
        assert_has(
            &decls,
            "typedef struct __attribute__((aligned(16 > __alignof__(genbind_align_unsigned_long_long) ? 16 : __alignof__(genbind_align_unsigned_long_long)))) TailAligned { unsigned char a; } TailAligned;",
        );
        assert_has(
            &decls,
            "typedef struct __attribute__((packed)) Packed { unsigned char a; unsigned char b; } Packed;",
        );
        assert_has(
            &decls,
            "typedef union __attribute__((aligned(__alignof__(genbind_align_unsigned_int)))) U { unsigned char a; } U;",
        );
        assert_has(
            &decls,
            "typedef struct Elem { unsigned short x; unsigned char y __attribute__((aligned(__alignof__(Mid)))); } Elem;",
        );
        assert_has(
            &decls,
            "typedef struct TwoInARow { unsigned char a; unsigned char b[3] __attribute__((aligned(__alignof__(genbind_align_unsigned_short) > __alignof__(genbind_align_unsigned_long_long) ? __alignof__(genbind_align_unsigned_short) : __alignof__(genbind_align_unsigned_long_long)))); } TwoInARow;",
        );
        assert_has(
            &decls,
            "typedef struct ByteZla { unsigned char a; unsigned char b; } ByteZla;",
        );
        assert_has(
            &decls,
            "typedef struct InnerZero { unsigned char a; unsigned char b __attribute__((aligned(__alignof__(genbind_align_unsigned_int)))); } InnerZero;",
        );
        assert_has(&decls, "typedef struct OnlyZla OnlyZla;");
        assert!(!decls.iter().any(|d| d.contains("[0]")), "{decls:#?}");
        // `Elem` needs `Mid` to be complete first.
        let mid = decls
            .iter()
            .position(|d| d.contains("struct Mid {"))
            .unwrap();
        let elem = decls
            .iter()
            .position(|d| d.contains("struct Elem {"))
            .unwrap();
        assert!(mid < elem);
    }

    #[test]
    fn regression_struct_with_skipped_value_field_is_forward_declared() {
        let decls = decls_for(
            "skipped_by_value",
            &[(
                "lib.rs",
                r#"
#[repr(C)] pub struct Pair(pub i32, pub i32);
#[repr(C)] pub struct Wrap { pub p: Pair, pub z: i32 }
#[repr(C)] pub struct Outer { pub w: Wrap }
#[repr(C)] pub struct UsesPtr { pub w: *mut Wrap, pub o: *const Outer }
#[unsafe(no_mangle)] pub unsafe extern "C" fn wrap_ptr(w: *const Wrap) -> i32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn wrap_by_value(w: Wrap) {}
"#,
            )],
        );
        assert_has(&decls, "typedef struct Pair Pair;");
        assert_has(&decls, "typedef struct Wrap Wrap;");
        // Skipping cascades to structs that contain `Wrap` by value.
        assert_has(&decls, "typedef struct Outer Outer;");
        assert_has(
            &decls,
            "typedef struct UsesPtr { Wrap* w; const Outer* o; } UsesPtr;",
        );
        assert_has(&decls, "extern int wrap_ptr(const Wrap* w);");
        assert!(
            !decls.iter().any(|d| d.contains("wrap_by_value")),
            "{decls:#?}"
        );
        assert!(!decls.iter().any(|d| d.contains("Wrap {")), "{decls:#?}");
    }

    #[test]
    fn regression_only_c_abi_functions_are_emitted() {
        let decls = decls_for(
            "abi_filter",
            &[(
                "lib.rs",
                r#"
#[unsafe(no_mangle)] pub fn rust_abi(x: f32) -> f32 { x }
#[unsafe(no_mangle)] pub unsafe fn rust_abi_unsafe() {}
#[unsafe(no_mangle)] pub extern "Rust" fn explicit_rust_abi() {}
#[unsafe(no_mangle)] pub extern "C" fn c_abi() {}
#[unsafe(no_mangle)] pub extern "system" fn system_abi() {}
#[unsafe(no_mangle)] pub extern "C-unwind" fn c_unwind_abi() {}
#[unsafe(no_mangle)] pub extern "system-unwind" fn system_unwind_abi() {}
#[unsafe(no_mangle)] pub extern fn bare_extern() {}
"#,
            )],
        );
        assert_eq!(
            decls,
            vec![
                "extern void c_abi(void);",
                "extern void system_abi(void);",
                "extern void c_unwind_abi(void);",
                "extern void system_unwind_abi(void);",
                "extern void bare_extern(void);",
            ]
        );
    }

    #[test]
    fn regression_rust_char_is_uint32() {
        let decls = decls_for(
            "rust_char",
            &[(
                "lib.rs",
                r#"
use core::ffi::c_char;
#[repr(C)] pub struct Glyph { pub c: char, pub w: u8, pub raw: c_char, pub prim: core::primitive::char }
#[repr(C)] pub struct CharZla { pub a: u8, pub z: [char; 0], pub b: u8 }
#[unsafe(no_mangle)] pub extern "C" fn next_char(c: char) -> char { c }
"#,
            )],
        );
        assert_has(
            &decls,
            "typedef struct Glyph { uint32_t c; unsigned char w; char raw; uint32_t prim; } Glyph;",
        );
        assert_has(
            &decls,
            "typedef struct CharZla { unsigned char a; unsigned char b __attribute__((aligned(__alignof__(genbind_align_uint32_t)))); } CharZla;",
        );
        assert_has(&decls, "extern uint32_t next_char(uint32_t c);");
    }

    #[test]
    fn regression_pointers_to_non_repr_c_types_are_opaque() {
        let decls = decls_for(
            "opaque_pointers",
            &[(
                "lib.rs",
                r#"
use core::ptr::NonNull;
pub struct Engine { v: Vec<u8> }
pub enum State { A, B }
pub struct Gen<T>(T);
#[repr(C)] pub struct Holder { pub e: *mut Engine, pub s: *const State, pub g: *mut Gen<u8> }
#[unsafe(no_mangle)] pub extern "C" fn engine_new() -> *mut Engine { todo!() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn engine_free(e: *mut Engine) {}
#[unsafe(no_mangle)] pub extern "C" fn engine_boxed() -> Box<Engine> { todo!() }
#[unsafe(no_mangle)] pub extern "C" fn engine_opt(e: Option<Box<Engine>>, r: Option<&Engine>, n: NonNull<Engine>) {}
#[unsafe(no_mangle)] pub extern "C" fn engine_pp(e: *mut *mut Engine, c: *const crate::Engine) {}
#[unsafe(no_mangle)] pub extern "C" fn unknown_ptrs(f: *mut std::fs::File, v: *const Vec<u8>, b: Box<std::string::String>, pp: *mut *mut std::fs::File) {}
"#,
            )],
        );
        assert_eq!(
            &decls[..3],
            &[
                "typedef struct Engine Engine;",
                "typedef struct State State;",
                "typedef struct Gen Gen;",
            ],
            "forward declarations come first: {decls:#?}"
        );
        assert_has(
            &decls,
            "typedef struct Holder { Engine* e; const State* s; Gen* g; } Holder;",
        );
        assert_has(&decls, "extern Engine* engine_new(void);");
        assert_has(&decls, "extern void engine_free(Engine* e);");
        assert_has(&decls, "extern Engine* engine_boxed(void);");
        assert_has(
            &decls,
            "extern void engine_opt(Engine* e, const Engine* r, Engine* n);",
        );
        assert_has(
            &decls,
            "extern void engine_pp(Engine** e, const Engine* c);",
        );
        assert_has(
            &decls,
            "extern void unknown_ptrs(void* f, const void* v, void* b, void** pp);",
        );
        assert!(
            !decls
                .iter()
                .any(|d| d.contains("void**") && !d.contains("void** pp")),
            "{decls:#?}"
        );
    }

    #[test]
    fn regression_empty_parameter_lists_are_void() {
        let decls = decls_for(
            "void_params",
            &[(
                "lib.rs",
                r#"
#[repr(C)] pub struct S { pub cb: extern "C" fn(), pub opt: Option<unsafe extern "C" fn() -> i32> }
#[unsafe(no_mangle)] pub extern "C" fn get_zero() -> i32 { 0 }
#[unsafe(no_mangle)] pub extern "C" fn nothing() {}
#[unsafe(no_mangle)] pub extern "C" fn take_cb(cb: extern "C" fn()) {}
#[unsafe(no_mangle)] pub extern "C" fn get_cb() -> Option<extern "C" fn()> { None }
#[unsafe(no_mangle)] pub unsafe extern "C" fn log(fmt: *const u8, ...) {}
"#,
            )],
        );
        assert_has(
            &decls,
            "typedef struct S { void (*cb)(void); int (*opt)(void); } S;",
        );
        assert_has(&decls, "extern int get_zero(void);");
        assert_has(&decls, "extern void nothing(void);");
        assert_has(&decls, "extern void take_cb(void (*cb)(void));");
        assert_has(&decls, "extern void (*get_cb(void))(void);");
        assert_has(&decls, "extern void log(const unsigned char* fmt, ...);");
        assert!(!decls.iter().any(|d| d.contains("()")), "{decls:#?}");
    }

    // N1: glob imports between many modules used to make name lookup
    // exponential (minutes on real crates). Must finish quickly and still
    // resolve through globs with Rust's precedence rules.
    #[test]
    fn glob_heavy_crates_resolve_quickly() {
        let mut src = String::new();
        for i in 0..10 {
            src.push_str(&format!("pub use m{i}::*;\n"));
        }
        for i in 0..10 {
            src.push_str(&format!(
                "pub mod m{i} {{ use super::*; pub type T{i} = u64; pub const N{i}: usize = {}; \
                 #[repr(C)] pub struct S{i} {{ pub a: u8, pub b: [u32; N{i}], pub c: T{i} }} }}\n",
                i + 1
            ));
        }
        // Six modules all glob-importing each other (a glob cycle).
        for i in 0..6 {
            src.push_str(&format!("pub mod c{i} {{ "));
            for j in 0..6 {
                if j != i {
                    src.push_str(&format!("pub use crate::c{j}::*; "));
                }
            }
            src.push_str(&format!(
                "pub const K{i}: usize = {}; #[repr(C)] pub struct G{i} {{ pub v: [u8; K{}] }} }}\n",
                i + 2,
                (i + 1) % 6
            ));
        }
        // Explicit import beats glob; local beats both.
        src.push_str(
            "pub mod pa { pub const LEN: usize = 2; }\n\
             pub mod pb { pub const LEN: usize = 3; }\n\
             pub mod shadow { use crate::pa::*; use crate::pb::LEN; \
             #[repr(C)] pub struct E { pub v: [u8; LEN] } }\n\
             pub mod local { use crate::pa::*; const LEN: usize = 5; \
             #[repr(C)] pub struct L { pub v: [u8; LEN] } }\n",
        );
        let dir = TempDir::new("glob_heavy");
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, &src).unwrap();

        let start = std::time::Instant::now();
        let decls = try_get_c_declarations(&path).unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "took {elapsed:?}"
        );

        let has = |s: &str| assert!(decls.iter().any(|d| d == s), "missing {s}\n{decls:#?}");
        has("typedef struct S0 { unsigned char a; unsigned int b[1]; unsigned long long c; } S0;");
        has("typedef struct S9 { unsigned char a; unsigned int b[10]; unsigned long long c; } S9;");
        has("typedef struct G0 { unsigned char v[3]; } G0;");
        has("typedef struct G5 { unsigned char v[2]; } G5;");
        has("typedef struct E { unsigned char v[3]; } E;");
        has("typedef struct L { unsigned char v[5]; } L;");
    }

    // N2: zero-length-array alignment must not bake in a host number; u64 is
    // 4-aligned on i686 Linux. A helper struct gives the ABI member alignment.
    #[test]
    fn zero_len_array_alignment_uses_helper_structs() {
        let dir = TempDir::new("zla_helper");
        let path = dir.path().join("lib.rs");
        std::fs::write(
            &path,
            "#[repr(C)] pub struct A { pub a: u8, pub z: [u64; 0], pub b: u8 }\n\
             #[repr(C)] pub struct B { pub a: u8, pub z: [f64; 0], pub y: [u64; 0], pub b: u8 }\n\
             #[repr(C)] pub struct P { pub a: u8, pub z: [*const u8; 0], pub w: [Option<extern \"C\" fn()>; 0], pub b: u8 }\n\
             #[repr(C)] pub struct Q { pub a: u8, pub z: [A; 0], pub b: u8 }\n\
             #[repr(C)] pub struct R { pub a: u8, pub z: [u8; 0], pub b: u8 }\n",
        )
        .unwrap();
        let decls = try_get_c_declarations(&path).unwrap();
        let joined = decls.join("\n");
        assert_eq!(
            decls[0],
            "typedef struct genbind_align_unsigned_long_long { unsigned long long x; } genbind_align_unsigned_long_long;"
        );
        assert_eq!(
            joined
                .matches("typedef struct genbind_align_unsigned_long_long ")
                .count(),
            1,
            "{joined}"
        );
        assert!(
            joined.contains(
                "typedef struct genbind_align_double { double x; } genbind_align_double;"
            )
        );
        assert!(
            joined.contains("typedef struct genbind_align_ptr { void* x; } genbind_align_ptr;")
        );
        assert!(joined.contains(
            "typedef struct A { unsigned char a; unsigned char b __attribute__((aligned(__alignof__(genbind_align_unsigned_long_long)))); } A;"
        ), "{joined}");
        assert!(joined.contains("aligned(__alignof__(A))"), "{joined}");
        assert!(
            joined.contains("typedef struct R { unsigned char a; unsigned char b; } R;"),
            "{joined}"
        );
        assert!(
            !joined.contains("aligned(8)") && !joined.contains("aligned(4)"),
            "{joined}"
        );
        assert!(!joined.contains("[0]"), "{joined}");
    }

    #[test]
    fn include_guard_names_are_sanitized() {
        use crate::include_guard_name;
        assert_eq!(
            include_guard_name(Path::new("example.h")),
            "GENBIND_EXAMPLE_H"
        );
        assert_eq!(
            include_guard_name(Path::new("out/dir/my-lib.v2.hpp")),
            "GENBIND_MY_LIB_V2_HPP"
        );
        assert_eq!(include_guard_name(Path::new("1x é.h")), "GENBIND_1X___H");
        assert_eq!(include_guard_name(Path::new("")), "GENBIND_HEADER_H");
    }

    #[test]
    fn default_header_is_guarded_and_raw_header_is_bare() {
        use crate::{HeaderOptions, try_write_c_header_with_options};
        let dir = TempDir::new("guard_raw");
        let src = dir.path().join("lib.rs");
        std::fs::write(
            &src,
            "#[unsafe(no_mangle)] pub extern \"C\" fn f(a: bool, n: usize, c: char) -> i32 { 0 }\n",
        )
        .unwrap();
        let guarded = dir.path().join("my-api.h");
        try_write_c_header(&src, &guarded).unwrap();
        assert_eq!(
            std::fs::read_to_string(&guarded).unwrap(),
            "#ifndef GENBIND_MY_API_H\n#define GENBIND_MY_API_H\n\n\
             #include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n\
             #ifdef __cplusplus\nextern \"C\" {\n#endif\n\n\
             extern int f(bool a, size_t n, uint32_t c);\n\n\
             #ifdef __cplusplus\n}\n#endif\n\n#endif /* GENBIND_MY_API_H */\n"
        );
        let raw = dir.path().join("raw.h");
        try_write_c_header_with_options(&src, &raw, &HeaderOptions::new().raw(true)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&raw).unwrap(),
            "extern int f(bool a, size_t n, uint32_t c);\n"
        );

        // No includes when nothing needs them; an empty crate is still a valid header.
        std::fs::write(
            &src,
            "#[unsafe(no_mangle)] pub extern \"C\" fn g(x: i32) {}\n",
        )
        .unwrap();
        try_write_c_header(&src, &guarded).unwrap();
        let text = std::fs::read_to_string(&guarded).unwrap();
        assert!(!text.contains("#include"), "{text}");
        std::fs::write(&src, "").unwrap();
        try_write_c_header(&src, &guarded).unwrap();
        let text = std::fs::read_to_string(&guarded).unwrap();
        assert!(
            text.starts_with("#ifndef GENBIND_MY_API_H\n")
                && text.ends_with("#endif /* GENBIND_MY_API_H */\n")
        );
        try_write_c_header_with_options(&src, &raw, &HeaderOptions::new().raw(true)).unwrap();
        assert_eq!(std::fs::read_to_string(&raw).unwrap(), "");
    }

    // U1: never truncate the Rust source when the output path points at it.
    #[test]
    fn refuses_to_overwrite_source_files() {
        let dir = TempDir::new("same_file");
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(src_dir.join("m")).unwrap();
        let lib = src_dir.join("lib.rs");
        let lib_text = "mod m;\n#[unsafe(no_mangle)] pub extern \"C\" fn f() {}\n";
        let module = src_dir.join("m").join("mod.rs");
        let module_text = "#[repr(C)] pub struct K { pub a: u8 }\n";
        std::fs::write(&lib, lib_text).unwrap();
        std::fs::write(&module, module_text).unwrap();

        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut targets = vec![
            lib.clone(),
            src_dir.join(".").join("lib.rs"),
            src_dir.join("m").join("..").join("lib.rs"),
            module.clone(),
        ];
        #[cfg(unix)]
        {
            let link = dir.path().join("link.h");
            std::os::unix::fs::symlink(&lib, &link).unwrap();
            targets.push(link);
            let hard = dir.path().join("hard.h");
            std::fs::hard_link(&module, &hard).unwrap();
            targets.push(hard);
        }
        for target in &targets {
            match try_write_c_header(&lib, target) {
                Err(Error::OutputIsSource { output, .. }) => assert_eq!(&output, target),
                other => panic!(
                    "expected OutputIsSource for {}, got {other:?}",
                    target.display()
                ),
            }
            assert_eq!(std::fs::read_to_string(&lib).unwrap(), lib_text);
            assert_eq!(std::fs::read_to_string(&module).unwrap(), module_text);
        }
        try_write_c_header(&lib, &dir.path().join("ok.h")).unwrap();
    }

    #[test]
    fn export_name_functions_and_validation() {
        let decls = decls_for(
            "export_name",
            &[
                (
                    "lib.rs",
                    r#"
mod sub;

#[export_name = "legacy_export"]
pub extern "C" fn internal_legacy(x: i32) -> i32 { x }

#[unsafe(export_name = "modern_export")]
pub extern "C" fn internal_modern(a: u8, b: i64) -> u64 { a as u64 + b as u64 }

#[unsafe(export_name = "system_export")]
pub extern "system" fn internal_system() {}

#[unsafe(export_name = "system_unwind_export")]
pub extern "system-unwind" fn internal_system_unwind() {}

#[unsafe(export_name = "unwind_export")]
pub extern "C-unwind" fn internal_unwind() {}

#[unsafe(export_name = "bare_extern_export")]
pub extern fn internal_bare_extern() {}

#[unsafe(export_name = "rust_abi_export")]
pub fn internal_rust_abi() {}

#[export_name = "legacy_rust_abi_export"]
pub fn internal_legacy_rust_abi() {}

#[unsafe(export_name = "explicit_rust_abi_export")]
pub extern "Rust" fn internal_explicit_rust_abi() {}

#[unsafe(export_name = "bad-symbol-name")]
pub extern "C" fn internal_bad_name() {}

#[unsafe(export_name = "123leading_digit")]
pub extern "C" fn internal_digit_name() {}

#[unsafe(export_name = "")]
pub extern "C" fn internal_empty_name() {}

#[export_name = 123]
pub extern "C" fn internal_non_string_export() {}

#[unsafe(export_name = "generic_export")]
pub extern "C" fn internal_generic<T>(x: T) -> T { x }

#[unsafe(export_name = "array_param_export")]
pub extern "C" fn internal_array_param(a: [u8; 4]) {}

#[unsafe(export_name = "opt_raw_ptr_export")]
pub extern "C" fn internal_opt_raw_ptr(p: Option<*mut u8>) {}
"#,
                ),
                (
                    "sub.rs",
                    r#"
#[unsafe(export_name = "sub_module_export")]
pub extern "C" fn internal_sub(v: i16) -> i16 { v }
"#,
                ),
            ],
        );
        assert_eq!(
            decls,
            vec![
                "extern short sub_module_export(short v);",
                "extern int legacy_export(int x);",
                "extern unsigned long long modern_export(unsigned char a, long long b);",
                "extern void system_export(void);",
                "extern void system_unwind_export(void);",
                "extern void unwind_export(void);",
                "extern void bare_extern_export(void);",
            ]
        );
    }

    #[test]
    fn fixed_width_and_repr_c_int_enums() {
        let decls = decls_for(
            "fixed_width_enums",
            &[(
                "lib.rs",
                r#"
pub const BASE_VAL: u32 = 4;

#[repr(C)]
pub struct Holder {
    pub p_color: *const Color,
    pub mode: Mode,
}

#[repr(C)]
pub struct PackedAligned {
    pub a: u8,
    pub b: u32,
}

#[repr(C, packed, align(8))]
pub struct BothPackedAndAligned {
    pub a: u8,
    pub b: u32,
}

#[repr(C, packed(2))]
pub struct PackedTwo {
    pub a: u8,
    pub b: u32,
}

#[repr(u8)]
pub enum Color {
    Red = 0,
    Green = 1,
    Blue = 2,
}

#[repr(C, i32)]
pub enum Mode {
    Idle = 0,
    Active = 1,
    Err = -1,
}

#[repr(C)]
#[repr(u16)]
pub enum Port {
    Http = 80,
    Https = 443,
}

#[repr(i8)]
pub enum Delta {
    Neg = -1,
    Zero = 0,
    Pos = 1,
}

#[repr(i16)]
pub enum ShortCode {
    Low = -10,
}

#[repr(u32)]
pub enum Flags32 {
    None32 = 0,
    One32 = 1,
    FromConst = BASE_VAL,
    Shifted = 1 << 3,
}

#[repr(u32)]
pub enum AutoDisc {
    AutoFirst,
    AutoSecond,
}

#[repr(i64)]
pub enum WideI64 {
    StartI64 = 0,
}

#[repr(u64)]
pub enum WideU64 {
    StartU64 = 0,
}

#[repr(usize)]
pub enum SizeTag {
    Small = 1,
}

#[repr(isize)]
pub enum DiffTag {
    Back = -2,
}

#[repr(c_char)] pub enum ReprCChar { RCChar = 1 }
#[repr(c_schar)] pub enum ReprCSchar { RCSchar = -1 }
#[repr(c_uchar)] pub enum ReprCUchar { RCUchar = 2 }
#[repr(c_short)] pub enum ReprCShort { RCShort = -3 }
#[repr(c_ushort)] pub enum ReprCUshort { RCUshort = 3 }
#[repr(c_int)] pub enum ReprCInt { RCInt = -4 }
#[repr(c_uint)] pub enum ReprCUint { RCUint = 4 }
#[repr(c_long)] pub enum ReprCLong { RCLong = -5 }
#[repr(c_ulong)] pub enum ReprCUlong { RCUlong = 5 }
#[repr(c_longlong)] pub enum ReprCLongLong { RCLongLong = -6 }
#[repr(c_ulonglong)] pub enum ReprCUlongLong { RCUlongLong = 6 }

#[repr(u128)]
pub enum TooWideU128 {
    OneU128 = 1,
}

#[repr(i128)]
pub enum TooWideI128 {
    OneI128 = 1,
}

#[repr(u32)]
pub enum DataEnum {
    Payload(u32),
}

#[repr(u32)]
pub enum EmptyIntEnum {}

#[repr(u32)]
pub enum GenericIntEnum<T> {
    Var(T),
}

#[repr(u32)]
pub enum BadDiscIntEnum {
    Bad = {
        let x = 1;
        x
    },
}

#[repr(u32, align(8))]
pub enum AlignedIntEnum {
    Al = 1,
}

#[repr(C, packed, u32)]
pub enum PackedIntEnum {
    Pk = 1,
}

#[unsafe(no_mangle)]
pub extern "C" fn pick_color(c: Color, m: Mode) -> Port {
    let _ = (c, m);
    Port::Http
}
"#,
            )],
        );
        assert_has(&decls, "typedef uint8_t Color;");
        assert_has(&decls, "enum { Red = 0, Green = 1, Blue = 2 };");
        assert_has(&decls, "typedef int32_t Mode;");
        assert_has(&decls, "enum { Idle = 0, Active = 1, Err = -1 };");
        assert_has(&decls, "typedef uint16_t Port;");
        assert_has(&decls, "enum { Http = 80, Https = 443 };");
        assert_has(&decls, "typedef int8_t Delta;");
        assert_has(&decls, "typedef int16_t ShortCode;");
        assert_has(&decls, "typedef uint32_t Flags32;");
        assert_has(
            &decls,
            "enum { None32 = 0, One32 = 1, FromConst = 4, Shifted = 1 << 3 };",
        );
        assert_has(&decls, "typedef uint32_t AutoDisc;");
        assert_has(&decls, "enum { AutoFirst, AutoSecond };");
        assert_has(&decls, "typedef int64_t WideI64;");
        assert_has(&decls, "typedef uint64_t WideU64;");
        assert_has(&decls, "typedef size_t SizeTag;");
        assert_has(&decls, "typedef ptrdiff_t DiffTag;");
        assert_has(&decls, "typedef char ReprCChar;");
        assert_has(&decls, "typedef signed char ReprCSchar;");
        assert_has(&decls, "typedef unsigned char ReprCUchar;");
        assert_has(&decls, "typedef short ReprCShort;");
        assert_has(&decls, "typedef unsigned short ReprCUshort;");
        assert_has(&decls, "typedef int ReprCInt;");
        assert_has(&decls, "typedef unsigned int ReprCUint;");
        assert_has(&decls, "typedef long ReprCLong;");
        assert_has(&decls, "typedef unsigned long ReprCUlong;");
        assert_has(&decls, "typedef long long ReprCLongLong;");
        assert_has(&decls, "typedef unsigned long long ReprCUlongLong;");
        assert_has(
            &decls,
            "typedef struct Holder { const Color* p_color; Mode mode; } Holder;",
        );
        assert_has(&decls, "extern Port pick_color(Color c, Mode m);");
        // packed/align layout modifier checks
        assert_has(
            &decls,
            "typedef struct __attribute__((packed, aligned(8))) BothPackedAndAligned { unsigned char a; unsigned int b; } BothPackedAndAligned;",
        );
        assert_has(&decls, "typedef struct PackedTwo PackedTwo;");
        // Unsupported enums become opaque forward declarations.
        for skipped in [
            "TooWideU128",
            "TooWideI128",
            "DataEnum",
            "EmptyIntEnum",
            "GenericIntEnum",
            "BadDiscIntEnum",
            "AlignedIntEnum",
            "PackedIntEnum",
        ] {
            assert_has(&decls, &format!("typedef struct {skipped} {skipped};"));
        }
        // Never reference a fixed-width enum with an `enum` tag.
        assert!(
            !decls.iter().any(|d| d.contains("enum Color")),
            "{decls:#?}"
        );
        // Color and Mode must precede Holder.
        let color_idx = decls
            .iter()
            .position(|d| d == "typedef uint8_t Color;")
            .unwrap();
        let mode_idx = decls
            .iter()
            .position(|d| d == "typedef int32_t Mode;")
            .unwrap();
        let holder_idx = decls
            .iter()
            .position(|d| d.starts_with("typedef struct Holder"))
            .unwrap();
        assert!(color_idx < holder_idx);
        assert!(mode_idx < holder_idx);
    }

    #[test]
    fn sanitize_guard_name_handles_edge_cases() {
        use crate::sanitize_guard_name;
        assert_eq!(sanitize_guard_name("MY_API_H"), "MY_API_H");
        assert_eq!(sanitize_guard_name("_FOO_123"), "_FOO_123");
        assert_eq!(sanitize_guard_name("my-api.v2 é"), "my_api_v2__");
        assert_eq!(sanitize_guard_name("123_H"), "_123_H");
        assert_eq!(sanitize_guard_name(""), "GENBIND_HEADER_H");
    }

    #[test]
    fn header_options_guard_pragma_once_include_std_and_deps() {
        use crate::{
            HeaderOptions, try_get_c_declarations_with_deps, try_write_c_header_with_deps,
            try_write_c_header_with_options,
        };
        let dir = TempDir::new("opts_and_deps");
        std::fs::create_dir_all(dir.path().join("pkg")).unwrap();
        let src = dir.path().join("lib.rs");
        let sub = dir.path().join("sub.rs");
        let pkg_mod = dir.path().join("pkg").join("mod.rs");
        let pkg_leaf = dir.path().join("pkg").join("leaf.rs");
        let shared = dir.path().join("shared.rs");

        std::fs::write(
            &src,
            "mod sub;\nmod pkg;\n#[path = \"shared.rs\"] mod s1;\n#[path = \"shared.rs\"] mod s2;\n#[unsafe(no_mangle)] pub extern \"C\" fn root_fn(x: i32) {}\n",
        )
        .unwrap();
        std::fs::write(
            &sub,
            "#[unsafe(no_mangle)] pub extern \"C\" fn sub_fn(y: i32) {}\n",
        )
        .unwrap();
        std::fs::write(&pkg_mod, "mod leaf;\n").unwrap();
        std::fs::write(
            &pkg_leaf,
            "#[unsafe(no_mangle)] pub extern \"C\" fn leaf_fn() {}\n",
        )
        .unwrap();
        std::fs::write(
            &shared,
            "#[unsafe(no_mangle)] pub extern \"C\" fn shared_fn() {}\n",
        )
        .unwrap();

        let (decls, deps) = try_get_c_declarations_with_deps(&src).unwrap();
        assert_eq!(
            decls,
            vec![
                "extern void sub_fn(int y);",
                "extern void leaf_fn(void);",
                "extern void shared_fn(void);",
                "extern void root_fn(int x);",
            ]
        );
        let mut expected_deps = vec![
            std::fs::canonicalize(&src).unwrap(),
            std::fs::canonicalize(&sub).unwrap(),
            std::fs::canonicalize(&pkg_mod).unwrap(),
            std::fs::canonicalize(&pkg_leaf).unwrap(),
            std::fs::canonicalize(&shared).unwrap(),
        ];
        expected_deps.sort();
        assert_eq!(deps, expected_deps);

        // Custom guard + include_std
        let out_guard = dir.path().join("custom.h");
        let write_deps = try_write_c_header_with_deps(
            &src,
            &out_guard,
            &HeaderOptions::new()
                .guard("MY_CUSTOM_API_H")
                .include_std(true),
        )
        .unwrap();
        assert_eq!(write_deps, deps);
        assert_eq!(
            std::fs::read_to_string(&out_guard).unwrap(),
            "#ifndef MY_CUSTOM_API_H\n#define MY_CUSTOM_API_H\n\n\
             #include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n\
             #ifdef __cplusplus\nextern \"C\" {\n#endif\n\n\
             extern void sub_fn(int y);\nextern void leaf_fn(void);\nextern void shared_fn(void);\nextern void root_fn(int x);\n\n\
             #ifdef __cplusplus\n}\n#endif\n\n#endif /* MY_CUSTOM_API_H */\n"
        );

        // Library API sanitizes an unusual guard name.
        try_write_c_header_with_options(&src, &out_guard, &HeaderOptions::new().guard("123-bad.h"))
            .unwrap();
        let sanitized = std::fs::read_to_string(&out_guard).unwrap();
        assert!(sanitized.starts_with("#ifndef _123_bad_h\n#define _123_bad_h\n\n"));
        assert!(sanitized.ends_with("#endif /* _123_bad_h */\n"));

        // pragma_once without extra includes
        let out_pragma = dir.path().join("pragma.h");
        try_write_c_header_with_options(&src, &out_pragma, &HeaderOptions::new().pragma_once(true))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&out_pragma).unwrap(),
            "#pragma once\n\n\
             #ifdef __cplusplus\nextern \"C\" {\n#endif\n\n\
             extern void sub_fn(int y);\nextern void leaf_fn(void);\nextern void shared_fn(void);\nextern void root_fn(int x);\n\n\
             #ifdef __cplusplus\n}\n#endif\n"
        );

        // pragma_once + include_std (and pragma_once takes precedence over guard)
        try_write_c_header_with_options(
            &src,
            &out_pragma,
            &HeaderOptions::new()
                .guard("IGNORED_H")
                .pragma_once(true)
                .include_std(true),
        )
        .unwrap();
        let pragma_std = std::fs::read_to_string(&out_pragma).unwrap();
        assert!(pragma_std.starts_with(
            "#pragma once\n\n#include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n"
        ));
        assert!(!pragma_std.contains("IGNORED_H"));

        // raw(true) overrides wrapper options in the library API.
        let out_raw = dir.path().join("raw.h");
        try_write_c_header_with_options(
            &src,
            &out_raw,
            &HeaderOptions::new()
                .raw(true)
                .guard("SHOULD_NOT_APPEAR")
                .pragma_once(true)
                .include_std(true),
        )
        .unwrap();
        let raw_text = std::fs::read_to_string(&out_raw).unwrap();
        assert!(!raw_text.contains("#ifndef"));
        assert!(!raw_text.contains("#pragma"));
        assert!(!raw_text.contains("#include"));

        // Empty crate with pragma_once is still a valid header.
        let empty = dir.path().join("empty.rs");
        std::fs::write(&empty, "").unwrap();
        try_write_c_header_with_options(
            &empty,
            &out_pragma,
            &HeaderOptions::new().pragma_once(true),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&out_pragma).unwrap(),
            "#pragma once\n\n#ifdef __cplusplus\nextern \"C\" {\n#endif\n\n#ifdef __cplusplus\n}\n#endif\n"
        );

        // Fixed-width enum auto-includes <stdint.h> only.
        let enum_src = dir.path().join("enum_only.rs");
        std::fs::write(&enum_src, "#[repr(u8)] pub enum E { A = 0 }\n").unwrap();
        let enum_hdr = dir.path().join("enum_only.h");
        try_write_c_header_with_options(&enum_src, &enum_hdr, &HeaderOptions::new()).unwrap();
        let enum_text = std::fs::read_to_string(&enum_hdr).unwrap();
        assert!(enum_text.contains("#include <stdint.h>\n"), "{enum_text}");
        assert!(!enum_text.contains("<stdbool.h>"), "{enum_text}");
        assert!(!enum_text.contains("<stddef.h>"), "{enum_text}");

        // Error propagation for *_with_deps APIs.
        let missing = dir.path().join("missing.rs");
        assert!(matches!(
            try_get_c_declarations_with_deps(&missing),
            Err(Error::Io { .. })
        ));
        assert!(matches!(
            try_write_c_header_with_deps(&src, &sub, &HeaderOptions::new()),
            Err(Error::OutputIsSource { .. })
        ));
        let bad_dest = dir.path().join("no_such_dir").join("out.h");
        assert!(matches!(
            try_write_c_header_with_deps(&src, &bad_dest, &HeaderOptions::new()),
            Err(Error::Io { .. })
        ));
    }

    #[test]
    fn unknown_by_value_fields_become_opaque_not_void_ptr() {
        let decls = decls_for(
            "unknown_by_value",
            &[(
                "lib.rs",
                r#"
pub struct LocalNonRepr { x: i32 }

#[repr(C)]
pub struct Helper {
    pub v: i32,
}

#[repr(C)]
pub struct Camera {
    pub modelview_matrix: [[f32; 4]; 4],
    pub position: glam::Vec3,
    pub direction: Vec3,
    pub helper: Helper,
    pub yaw: f64,
}

#[repr(C)]
pub union UnknownUnion {
    pub a: i32,
    pub b: external_crate::Thing,
}

#[repr(C)]
pub struct WithUnknownArray {
    pub items: [external_crate::Item; 4],
}

#[repr(C)]
pub struct WithUnknownZla {
    pub a: u8,
    pub z: [external_crate::Align; 0],
    pub b: u8,
}

#[repr(C)]
pub struct WithLocalByValue {
    pub inner: LocalNonRepr,
}

#[repr(C)]
pub struct WithUnknownPtr {
    pub p: *mut external_crate::Opaque,
    pub cb: extern "C" fn(external_crate::ByValArg),
}

#[unsafe(no_mangle)]
pub extern "C" fn get_camera() -> *mut Camera { core::ptr::null_mut() }

#[unsafe(no_mangle)]
pub extern "C" fn camera_by_value(c: Camera) { let _ = c; }
"#,
            )],
        );
        for opaque in [
            "Camera",
            "UnknownUnion",
            "WithUnknownArray",
            "WithUnknownZla",
            "WithLocalByValue",
        ] {
            assert_has(&decls, &format!("typedef struct {opaque} {opaque};"));
            assert!(
                !decls.iter().any(|d| d.contains(&format!("{opaque} {{"))),
                "should not emit body for {opaque}: {decls:#?}"
            );
        }
        assert!(
            !decls.iter().any(|d| d.contains("void* position")),
            "{decls:#?}"
        );
        assert_has(&decls, "extern Camera* get_camera(void);");
        assert!(
            !decls.iter().any(|d| d.contains("camera_by_value")),
            "{decls:#?}"
        );
        // Pointers and function pointers to unknown types still keep the struct valid.
        assert_has(
            &decls,
            "typedef struct WithUnknownPtr { void* p; void (*cb)(void*); } WithUnknownPtr;",
        );
    }

    #[test]
    fn exported_only_filters_unreachable_types_and_helpers() {
        use crate::{HeaderOptions, try_get_c_declarations_with_options};
        let dir = TempDir::new("exported_only");
        let entry = dir.path().join("lib.rs");
        std::fs::write(
            &entry,
            r#"
#[repr(C)]
pub struct InternalVulkan {
    pub x: f32,
    pub z: [u64; 0],
    pub y: u8,
}

#[repr(C)]
pub struct InternalOnlyBad {
    pub v: glam::Vec3,
}

#[repr(C)]
pub struct InternalForCamera {
    pub v: i32,
}

#[repr(C)]
pub struct Camera {
    pub pos: glam::Vec3,
    pub hidden: InternalForCamera,
}

#[repr(C)]
pub struct UnusedLocalRef {
    pub e: *mut UnusedEngine,
}
pub struct UnusedEngine { _x: u8 }
pub struct UsedEngine { _x: u8 }

#[repr(C)]
pub struct TransitiveLeaf {
    pub code: i32,
}

#[repr(C)]
pub struct Mouse {
    pub x: i32,
    pub leaf: TransitiveLeaf,
}

#[repr(u8)]
pub enum KeyCode {
    Space = 32,
}

#[repr(u8)]
pub enum UnusedEnum {
    UnusedVar = 1,
}

#[unsafe(no_mangle)]
pub extern "C" fn poll_event(key: KeyCode, mouse: *const Mouse, cam: *mut Camera, eng: *mut UsedEngine) {
    let _ = (key, mouse, cam, eng);
}
"#,
        )
        .unwrap();

        let decls =
            try_get_c_declarations_with_options(&entry, &HeaderOptions::new().exported_only(true))
                .unwrap();
        assert_has(&decls, "typedef struct UsedEngine UsedEngine;");
        assert_has(&decls, "typedef struct Camera Camera;");
        assert_has(&decls, "typedef uint8_t KeyCode;");
        assert_has(&decls, "enum { Space = 32 };");
        assert_has(
            &decls,
            "typedef struct TransitiveLeaf { int code; } TransitiveLeaf;",
        );
        assert_has(
            &decls,
            "typedef struct Mouse { int x; TransitiveLeaf leaf; } Mouse;",
        );
        assert_has(
            &decls,
            "extern void poll_event(KeyCode key, const Mouse* mouse, Camera* cam, UsedEngine* eng);",
        );

        for dropped in [
            "InternalVulkan",
            "InternalOnlyBad",
            "InternalForCamera",
            "UnusedLocalRef",
            "UnusedEngine",
            "UnusedEnum",
            "genbind_align_",
        ] {
            assert!(
                !decls.iter().any(|d| d.contains(dropped)),
                "unexpected `{dropped}` in {decls:#?}"
            );
        }
    }

    #[test]
    fn cfg_feature_and_flag_evaluation() {
        use crate::{HeaderOptions, try_get_c_declarations_with_options_and_deps};
        let dir = TempDir::new("cfg_features");
        let entry = dir.path().join("lib.rs");
        let sqlite_mod = dir.path().join("sqlite_mod.rs");
        std::fs::write(
            &entry,
            r#"
#[cfg(feature = "sqlite")]
mod sqlite_mod;

#[cfg(feature = "missing_feat")]
mod nonexistent_mod;

#[repr(C)]
#[cfg(feature = "sqlite")]
pub struct DbHandle {
    pub id: i32,
}

#[cfg(feature = "sqlite")]
#[unsafe(no_mangle)]
pub extern "C" fn create_db(p: *mut DbHandle) {}

#[cfg(not(feature = "sqlite"))]
#[unsafe(no_mangle)]
pub extern "C" fn create_db(p: *mut core::ffi::c_void) {}

#[cfg(all(feature = "sqlite", feature = "extra"))]
#[unsafe(no_mangle)]
pub extern "C" fn db_extra() {}

#[cfg(any(feature = "sqlite", feature = "alt"))]
#[unsafe(no_mangle)]
pub extern "C" fn db_or_alt() {}

#[cfg(all(feature = "sqlite", target_os = "linux"))]
#[unsafe(no_mangle)]
pub extern "C" fn sqlite_linux() {}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
pub extern "C" fn win_only() {}

#[cfg(unix)]
#[unsafe(no_mangle)]
pub extern "C" fn unix_only() {}

#[cfg(all(target_os = "linux", not(feature = "sqlite")))]
#[unsafe(no_mangle)]
pub extern "C" fn linux_no_sqlite() {}
"#,
        )
        .unwrap();
        std::fs::write(
            &sqlite_mod,
            "#[unsafe(no_mangle)] pub extern \"C\" fn from_sqlite_mod() {}\n",
        )
        .unwrap();

        // Default (no features, no cfgs): unset features are false, platform cfgs remain unknown (kept).
        let (default_decls, default_deps) =
            try_get_c_declarations_with_options_and_deps(&entry, &HeaderOptions::new()).unwrap();
        assert_has(&default_decls, "extern void create_db(void* p);");
        assert_has(&default_decls, "extern void win_only(void);");
        assert_has(&default_decls, "extern void unix_only(void);");
        assert_has(&default_decls, "extern void linux_no_sqlite(void);");
        assert!(!default_decls.iter().any(|d| d.contains("DbHandle")));
        assert!(!default_decls.iter().any(|d| d.contains("db_extra")));
        assert!(!default_decls.iter().any(|d| d.contains("db_or_alt")));
        assert!(!default_decls.iter().any(|d| d.contains("sqlite_linux")));
        assert!(!default_decls.iter().any(|d| d.contains("from_sqlite_mod")));
        assert_eq!(default_deps.len(), 1);

        // --features sqlite + --cfg target_os=linux + --cfg unix
        let opts = HeaderOptions::new()
            .features(["sqlite"])
            .cfgs(["target_os=linux", "unix"]);
        let (sqlite_decls, sqlite_deps) =
            try_get_c_declarations_with_options_and_deps(&entry, &opts).unwrap();
        assert_has(
            &sqlite_decls,
            "typedef struct DbHandle { int id; } DbHandle;",
        );
        assert_has(&sqlite_decls, "extern void create_db(DbHandle* p);");
        assert_has(&sqlite_decls, "extern void from_sqlite_mod(void);");
        assert_has(&sqlite_decls, "extern void db_or_alt(void);");
        assert_has(&sqlite_decls, "extern void sqlite_linux(void);");
        assert_has(&sqlite_decls, "extern void unix_only(void);");
        assert!(!sqlite_decls.iter().any(|d| d.contains("void* p")));
        assert!(!sqlite_decls.iter().any(|d| d.contains("db_extra")));
        assert!(!sqlite_decls.iter().any(|d| d.contains("win_only")));
        assert!(!sqlite_decls.iter().any(|d| d.contains("linux_no_sqlite")));
        assert_eq!(sqlite_deps.len(), 2);

        // --cfg feature=sqlite, --features extra
        let opts_both = HeaderOptions::new()
            .features(["extra"])
            .cfgs(["feature=\"sqlite\""]);
        let (both_decls, _) =
            try_get_c_declarations_with_options_and_deps(&entry, &opts_both).unwrap();
        assert_has(&both_decls, "extern void db_extra(void);");
        assert_has(&both_decls, "extern void create_db(DbHandle* p);");
    }
}
