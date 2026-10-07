use std::collections::{HashMap, HashSet};

use crate::db::SymbolEntry;
use crate::parser::cpp::{USING_KIND, scope_of};
use crate::parser::dart::TYPE_TRACKING_PREFIX;
use crate::parser::rust::{LOCAL_BINDING_SENTINEL, strip_generic_args};
use crate::parser::{ExtractedImport, ExtractedRef, ExtractedSymbol, RefContextKind, SymbolKind};
use crate::rust_imports::{WorkspaceLayout, file_to_module_segments};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionMethod {
    ScopeChain,
    LocalBinding,
    Import,
    GlobalFallback,
    TypeTracking,
    QualifiedPath,
    /// A dot-call bound by short name alone where the name is also a common
    /// std method (`v.len()` binding to the only user `len`). Kept for
    /// liveness, which is by name for method calls anyway; every dependency
    /// read (calls, impact, trace, context, graphs) treats it as unresolved
    /// (sutra/513).
    NameOnly,
}

impl ResolutionMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScopeChain => "scope_chain",
            Self::LocalBinding => "local_binding",
            Self::Import => "import",
            Self::GlobalFallback => "global_fallback",
            Self::TypeTracking => "type_tracking",
            Self::QualifiedPath => "qualified_path",
            Self::NameOnly => crate::db::NAME_ONLY_RESOLUTION,
        }
    }
}

/// Method names std/core give the types every Rust file uses (iterators,
/// slices, `Vec`, `str`/`String`, `Option`/`Result`, maps and sets, smart
/// pointers and locks, `Path`, io and fmt). A receiver call with one of these
/// names and no receiver evidence is more likely the std method than a
/// same-named user method, so a by-name binding is recorded as
/// [`ResolutionMethod::NameOnly`]. Names user types overwhelmingly own
/// (`store`, `update`) are left out: there the by-name guess is usually right.
const RUST_STD_METHODS: &[&str] = &[
    // Iterator and IntoIterator
    "all",
    "any",
    "chain",
    "cloned",
    "collect",
    "copied",
    "count",
    "cycle",
    "enumerate",
    "filter",
    "filter_map",
    "find",
    "find_map",
    "flat_map",
    "flatten",
    "fold",
    "for_each",
    "into_iter",
    "iter",
    "iter_mut",
    "last",
    "map",
    "max",
    "max_by",
    "max_by_key",
    "min",
    "min_by",
    "min_by_key",
    "next",
    "nth",
    "partition",
    "peekable",
    "position",
    "product",
    "rev",
    "skip",
    "skip_while",
    "step_by",
    "sum",
    "take",
    "take_while",
    "unzip",
    "zip",
    // slices and Vec
    "append",
    "as_slice",
    "binary_search",
    "capacity",
    "chunks",
    "clear",
    "concat",
    "contains",
    "dedup",
    "drain",
    "extend",
    "first",
    "first_mut",
    "get",
    "get_mut",
    "insert",
    "is_empty",
    "join",
    "last_mut",
    "len",
    "pop",
    "push",
    "remove",
    "reserve",
    "retain",
    "reverse",
    "sort",
    "sort_by",
    "sort_by_key",
    "sort_unstable",
    "sort_unstable_by",
    "sort_unstable_by_key",
    "split_at",
    "swap",
    "to_vec",
    "truncate",
    "windows",
    // str and String
    "as_bytes",
    "as_str",
    "bytes",
    "char_indices",
    "chars",
    "ends_with",
    "lines",
    "parse",
    "push_str",
    "replace",
    "rfind",
    "rsplit",
    "rsplit_once",
    "split",
    "split_once",
    "split_whitespace",
    "starts_with",
    "strip_prefix",
    "strip_suffix",
    "to_lowercase",
    "to_uppercase",
    "trim",
    "trim_end",
    "trim_start",
    // Option and Result
    "and_then",
    "as_deref",
    "as_mut",
    "expect",
    "is_err",
    "is_none",
    "is_ok",
    "is_some",
    "map_err",
    "map_or",
    "map_or_else",
    "ok",
    "ok_or",
    "ok_or_else",
    "or_else",
    "unwrap",
    "unwrap_or",
    "unwrap_or_default",
    "unwrap_or_else",
    // maps and sets
    "contains_key",
    "entry",
    "keys",
    "or_default",
    "or_insert",
    "or_insert_with",
    "values",
    "values_mut",
    // conversion, comparison and formatting traits
    "as_ref",
    "borrow",
    "borrow_mut",
    "clone",
    "cmp",
    "eq",
    "fmt",
    "hash",
    "into",
    "partial_cmp",
    "to_owned",
    "to_string",
    "try_into",
    // Path, io, locks and hashers
    "exists",
    "extension",
    "file_name",
    "file_stem",
    "finish",
    "flush",
    "is_dir",
    "is_file",
    "lock",
    "parent",
    "path",
    "read",
    "read_to_string",
    "to_path_buf",
    "to_str",
    "to_string_lossy",
    "write",
    "write_all",
    "write_str",
];

/// Member function names the standard library gives the types every C++
/// file uses (containers, iterators, `std::string`/`string_view`, smart
/// pointers, `optional`, atomics, mutexes and locks, threads, streams), the
/// C++ counterpart of [`RUST_STD_METHODS`] (sutra/544). Names a user type
/// mirroring one of these (a `Slice::size()`) bind by name only too: that is
/// the price of not knowing the receiver's type.
const CPP_STD_METHODS: &[&str] = &[
    // containers and iterators
    "at",
    "back",
    "begin",
    "capacity",
    "cbegin",
    "cend",
    "clear",
    "contains",
    "count",
    "crbegin",
    "crend",
    "data",
    "emplace",
    "emplace_back",
    "emplace_front",
    "emplace_hint",
    "empty",
    "end",
    "equal_range",
    "erase",
    "extract",
    "find",
    "front",
    "insert",
    "insert_or_assign",
    "lower_bound",
    "max_size",
    "merge",
    "pop",
    "pop_back",
    "pop_front",
    "push",
    "push_back",
    "push_front",
    "rbegin",
    "rend",
    "reserve",
    "resize",
    "shrink_to_fit",
    "size",
    "splice",
    "swap",
    "top",
    "try_emplace",
    "upper_bound",
    // string and string_view
    "append",
    "assign",
    "c_str",
    "compare",
    "ends_with",
    "find_first_not_of",
    "find_first_of",
    "find_last_not_of",
    "find_last_of",
    "length",
    "remove_prefix",
    "remove_suffix",
    "replace",
    "rfind",
    "starts_with",
    "substr",
    // smart pointers, optional, function
    "get",
    "has_value",
    "release",
    "reset",
    "use_count",
    "value",
    "value_or",
    // atomics, mutexes, locks, condition variables, threads, futures
    "compare_exchange_strong",
    "compare_exchange_weak",
    "detach",
    "exchange",
    "fetch_add",
    "fetch_sub",
    "join",
    "joinable",
    "load",
    "lock",
    "notify_all",
    "notify_one",
    "store",
    "try_lock",
    "unlock",
    "wait",
    "wait_for",
    "wait_until",
    // streams
    "fail",
    "flush",
    "good",
    "read",
    "str",
    "write",
];

/// Whether a by-name receiver-call binding of `name` in `lang` is only a
/// name match ([`RUST_STD_METHODS`], [`CPP_STD_METHODS`]). Other languages
/// keep the by-name bind.
fn is_std_method_name(lang: &str, name: &str) -> bool {
    match lang {
        "rust" => RUST_STD_METHODS.contains(&name),
        "cpp" => CPP_STD_METHODS.contains(&name),
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedRef {
    pub original: ExtractedRef,
    pub target_symbol_id: Option<i64>,
    pub unresolved_name: Option<String>,
    /// True when resolution was skipped (Import context).
    pub skipped: bool,
    pub resolution_method: Option<ResolutionMethod>,
    /// The rest of the bound C++ function's overload set, one ref row each,
    /// so a call links to every overload of the name (sutra/543).
    pub overloads: Vec<i64>,
}

/// Maps parent_symbol_id → list of (member_short_name, member_symbol_id).
/// Borrows short_name from `all_symbols` to avoid allocation.
pub type ClassMembers<'a> = HashMap<i64, Vec<(&'a str, i64)>>;

pub fn build_class_members(all_symbols: &[SymbolEntry]) -> ClassMembers<'_> {
    let mut map: ClassMembers<'_> = HashMap::new();
    for s in all_symbols {
        if let Some(parent_id) = s.parent_symbol_id {
            map.entry(parent_id)
                .or_default()
                .push((s.short_name.as_str(), s.id));
        }
    }
    map
}

/// Keyed views over the all-symbols list, built once per resolution pass.
/// Candidate lists preserve `all_symbols` iteration order so first-match and
/// tie-break semantics are identical to the linear scans they replace.
pub struct SymbolIndex<'a> {
    by_short_name: HashMap<&'a str, Vec<&'a SymbolEntry>>,
    by_qualified_name: HashMap<&'a str, Vec<&'a SymbolEntry>>,
    class_members: ClassMembers<'a>,
    /// Module of each `.rs` file, for resolving `module::item` paths.
    rust_modules: HashMap<i64, RustFile>,
    /// Source root of each workspace crate, by import name.
    crate_srcs: HashMap<String, String>,
    /// Every Rust module path, file or inline, keyed by [`module_key`].
    rust_module_paths: HashSet<String>,
}

/// Where a Rust file sits: its crate's source root and its module path below
/// that root (`src/db/graph.rs` is `["db", "graph"]` under `src`).
struct RustFile {
    src: String,
    segs: Vec<String>,
}

/// Directories whose top-level files are each a crate root of their own
/// (`tests/api.rs`), with shared modules below (`tests/common/mod.rs`).
const TARGET_DIRS: &[&str] = &["tests", "benches", "examples"];

impl RustFile {
    /// A file outside every known crate is placed in an unnamed crate at `src`.
    fn locate(path: &str, layout: &WorkspaceLayout) -> Self {
        let src = layout
            .crate_for_file(path)
            .map_or_else(|| "src".to_string(), |(_, src)| src);
        let crate_dir = src.strip_suffix("src").unwrap_or_default();
        for dir in TARGET_DIRS {
            let root = format!("{crate_dir}{dir}");
            let Some(rest) = path
                .strip_prefix(root.as_str())
                .and_then(|r| r.strip_prefix('/'))
            else {
                continue;
            };
            let segs = if rest.contains('/') {
                file_to_module_segments(path, &root)
            } else {
                Vec::new()
            };
            return Self { src: root, segs };
        }
        let segs = file_to_module_segments(path, &src);
        Self { src, segs }
    }
}

impl<'a> SymbolIndex<'a> {
    pub fn build(all_symbols: &'a [SymbolEntry]) -> Self {
        let mut by_short_name: HashMap<&'a str, Vec<&'a SymbolEntry>> = HashMap::new();
        let mut by_qualified_name: HashMap<&'a str, Vec<&'a SymbolEntry>> = HashMap::new();
        for s in all_symbols {
            by_short_name
                .entry(s.short_name.as_str())
                .or_default()
                .push(s);
            by_qualified_name
                .entry(s.qualified_name.as_str())
                .or_default()
                .push(s);
        }
        Self {
            by_short_name,
            by_qualified_name,
            class_members: build_class_members(all_symbols),
            rust_modules: HashMap::new(),
            crate_srcs: HashMap::new(),
            rust_module_paths: HashSet::new(),
        }
    }

    /// Supply file paths and the Cargo layout so Rust `module::item` paths can
    /// resolve. Without them every path-qualified Rust ref stays unresolved.
    /// A file outside every known crate is placed in an unnamed crate at `src`.
    pub fn with_file_paths<'p>(
        mut self,
        paths: impl IntoIterator<Item = (i64, &'p str)>,
        layout: &WorkspaceLayout,
    ) -> Self {
        self.rust_modules = paths
            .into_iter()
            .filter(|(_, path)| path.ends_with(".rs"))
            .map(|(id, path)| (id, RustFile::locate(path, layout)))
            .collect();
        self.crate_srcs = layout
            .all_crate_names()
            .into_iter()
            .filter_map(|name| Some((name.to_string(), layout.src_prefix_for_crate(name)?)))
            .collect();
        let file_modules = self
            .rust_modules
            .values()
            .flat_map(|f| (0..=f.segs.len()).map(|n| module_key(&f.src, &f.segs[..n].join("::"))));
        let inline_modules = self
            .by_short_name
            .values()
            .flatten()
            .filter(|s| s.kind == "module")
            .filter_map(|s| {
                let src = &self.rust_modules.get(&s.file_id)?.src;
                let container = self.item_container(s, src)?;
                let path = if container.is_empty() {
                    s.short_name.to_string()
                } else {
                    format!("{container}::{}", s.short_name)
                };
                Some(module_key(src, &path))
            });
        self.rust_module_paths = file_modules.chain(inline_modules).collect();
        self
    }

    fn is_module(&self, src: &str, path: &str) -> bool {
        self.rust_module_paths.contains(&module_key(src, path))
    }

    /// The module path containing `s` (its file's module, then any inline
    /// module or type in its qualified name), joined with `::`, or `None` when
    /// `s` is not in the crate rooted at `src`.
    fn item_container(&self, s: &SymbolEntry, src: &str) -> Option<String> {
        let file = self.rust_modules.get(&s.file_id).filter(|f| f.src == src)?;
        let qn = strip_generic_args(&s.qualified_name);
        let parent = qn.rsplit_once("::").map(|(p, _)| p);
        Some(
            file.segs
                .iter()
                .map(String::as_str)
                .chain(parent)
                .collect::<Vec<_>>()
                .join("::"),
        )
    }

    fn short(&self, name: &str) -> &[&'a SymbolEntry] {
        self.by_short_name.get(name).map_or(&[], Vec::as_slice)
    }

    fn qualified(&self, name: &str) -> &[&'a SymbolEntry] {
        self.by_qualified_name.get(name).map_or(&[], Vec::as_slice)
    }
}

pub fn resolve_refs(
    file_symbols: &[ExtractedSymbol],
    refs: &[ExtractedRef],
    index: &SymbolIndex<'_>,
    file_imports: &[ExtractedImport],
    file_id: i64,
    lang: &str,
) -> Vec<ResolvedRef> {
    refs.iter()
        .map(|r| {
            let mut rr = resolve_single(r, file_symbols, index, file_imports, file_id, lang);
            if lang == "cpp" {
                rr.overloads = overload_siblings(&rr, index, file_id);
            }
            rr
        })
        .collect()
}

/// The other overloads of the C++ function or method `rr` bound: symbols
/// sharing its qualified name and kind (sutra/525's policy, built in
/// sutra/543). A call to `foo` links to every overload, which over-reports
/// callers but never misses one. Definitions stay with definitions, as
/// [`prefer_definition`] has it: a bound definition brings its sibling
/// definitions, not their header declarations. An internal-linkage function
/// in another file is not callable from here. A name-only binding is a guess,
/// so it stays a single row.
fn overload_siblings(rr: &ResolvedRef, index: &SymbolIndex<'_>, file_id: i64) -> Vec<i64> {
    let Some(id) = rr.target_symbol_id else {
        return Vec::new();
    };
    if rr.resolution_method == Some(ResolutionMethod::NameOnly) {
        return Vec::new();
    }
    let Some(bound) = index.short(&rr.original.name).iter().find(|s| s.id == id) else {
        return Vec::new();
    };
    if !matches!(bound.kind.as_str(), "function" | "method") {
        return Vec::new();
    }
    index
        .qualified(&bound.qualified_name)
        .iter()
        .filter(|s| {
            s.id != id
                && s.kind == bound.kind
                && s.declaration_only == bound.declaration_only
                && !(s.internal_linkage && s.file_id != file_id)
        })
        .map(|s| s.id)
        .collect()
}

fn kind_compatible(context: &RefContextKind, symbol_kind: &str) -> bool {
    match context {
        RefContextKind::TypeUse | RefContextKind::Construction => matches!(
            symbol_kind,
            "struct" | "enum" | "trait" | "type_alias" | "class" | "mixin" | "extension"
        ),
        RefContextKind::Call => matches!(symbol_kind, "function" | "method" | "macro"),
        RefContextKind::FieldAccess => matches!(symbol_kind, "field" | "method"),
        _ => true,
    }
}

/// Which symbol kinds a ref may bind to across the resolution steps.
#[derive(Clone, Copy)]
enum KindFilter<'a> {
    Any,
    Context(&'a RefContextKind),
    /// Rust or C++ `recv.name()`: method-call syntax can only dispatch to a
    /// method, never to a same-named free function (sutra/433).
    MethodOnly,
    /// Rust value read: a const or static, a fn or method passed as a value,
    /// or a unit struct. Never a field, module or type-only item.
    RustRead,
}

impl KindFilter<'_> {
    fn accepts(self, symbol_kind: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Context(context) => kind_compatible(context, symbol_kind),
            Self::MethodOnly => symbol_kind == "method",
            Self::RustRead => matches!(
                symbol_kind,
                "const" | "static" | "function" | "method" | "struct"
            ),
        }
    }
}

fn resolve_single(
    r: &ExtractedRef,
    file_symbols: &[ExtractedSymbol],
    index: &SymbolIndex<'_>,
    file_imports: &[ExtractedImport],
    file_id: i64,
    lang: &str,
) -> ResolvedRef {
    if matches!(r.context_kind, RefContextKind::Import) {
        return ResolvedRef {
            original: r.clone(),
            target_symbol_id: None,
            unresolved_name: Some(r.name.clone()),
            skipped: true,
            resolution_method: None,
            overloads: Vec::new(),
        };
    }

    let name = &r.name;
    let use_kind_filter = matches!(
        r.context_kind,
        RefContextKind::TypeUse
            | RefContextKind::Call
            | RefContextKind::Construction
            | RefContextKind::FieldAccess
    );
    // A call through a receiver (`x.name()`, `p->name()`) is a method call.
    // Rust and C++ have no other meaning for that syntax, so candidates narrow
    // to methods. Dart's `prefix.fn()` also carries a receiver and the parser
    // does not record import prefixes, so Dart only *prefers* methods in the
    // global fallback.
    let receiver_call = matches!(r.context_kind, RefContextKind::Call) && r.receiver.is_some();
    // A C++ receiver other than `this` has a type the parser does not track,
    // so the member it names is found by name alone: never by the same-file
    // scope lookup (Step 1), which would bind `mem->Get()` in `DBImpl::Get`
    // to `DBImpl::Get` as if it were certain (sutra/547).
    let unknown_receiver = lang == "cpp" && r.receiver.as_deref().is_some_and(|x| x != "this");
    let filter = if receiver_call && matches!(lang, "rust" | "cpp") {
        KindFilter::MethodOnly
    } else if lang == "rust" && matches!(r.context_kind, RefContextKind::Read) {
        KindFilter::RustRead
    } else if use_kind_filter {
        KindFilter::Context(&r.context_kind)
    } else {
        KindFilter::Any
    };
    // A C++ class-name call `Foo(args)` constructs a `Foo`, like `new Foo(..)`,
    // so it binds the class (Step 3b), never the constructor `Foo::Foo`.
    let skip_ctors = lang == "cpp" && matches!(r.context_kind, RefContextKind::Call);
    let accepts = |kind: &str, qualified: &str, short: &str| {
        filter.accepts(kind)
            && !(skip_ctors && kind == "method" && is_constructor(qualified, short))
    };
    let accepts_entry = |s: &SymbolEntry| accepts(&s.kind, &s.qualified_name, &s.short_name);

    // A Rust path names where the item lives, so it binds only there. A
    // `Self::` path is left to the impl's scope chain below.
    if lang == "rust"
        && let Some(qualifier) = r.qualifier.as_deref()
        && qualifier.split("::").next() != Some("Self")
    {
        let site = PathSite {
            index,
            file_symbols,
            file_imports,
            file_id,
        };
        return match resolve_rust_path(&site, qualifier, name, r.line, filter) {
            Some(id) => resolved(r, id, ResolutionMethod::QualifiedPath),
            None => unresolved(r),
        };
    }

    if lang == "cpp" {
        let scopes = cpp_scopes(file_symbols, r.line);
        // A C++ path binds only where it leads, like a Rust one. A call that
        // reaches no callable may be `ns::Foo(args)`, which constructs.
        let is_call = matches!(r.context_kind, RefContextKind::Call);
        let constructs =
            |s: &SymbolEntry| KindFilter::Context(&RefContextKind::Construction).accepts(&s.kind);
        let find_path = |qualifier: &str| {
            find_cpp_qualified(index, &scopes, qualifier, name, &accepts_entry, file_id).or_else(
                || {
                    is_call.then_some(())?;
                    find_cpp_qualified(index, &scopes, qualifier, name, &constructs, file_id)
                },
            )
        };
        if let Some(qualifier) = r.qualifier.as_deref() {
            return match find_path(qualifier) {
                Some(s) => resolved(r, s.id, ResolutionMethod::QualifiedPath),
                None => unresolved(r),
            };
        }
        let bare = r.receiver.is_none() && r.resolved_local_target.is_none();
        let usings = if bare {
            cpp_usings(file_symbols, file_imports, r.line)
        } else {
            Vec::new()
        };
        // `using X::name;` says where the name lives, as a path does, and
        // hides the same name in enclosing scopes.
        let mut declared = usings
            .iter()
            .filter(|u| u.member == name.as_str())
            .peekable();
        if declared.peek().is_some() {
            return match declared.find_map(|u| find_path(u.qualifier)) {
                Some(s) => resolved(r, s.id, ResolutionMethod::Import),
                None => unresolved(r),
            };
        }
        // An unqualified name is looked up in the enclosing scopes outward;
        // `this->m` only in the enclosing class. Any other receiver's type is
        // unknown, and a name no scope declares may come from a base class:
        // that is left to the steps below.
        let searched = match r.receiver.as_deref() {
            _ if r.resolved_local_target.is_some() => &[][..],
            None => &scopes[..],
            Some("this") => &scopes[..1],
            Some(_) => &[][..],
        };
        if let Some(s) = searched
            .iter()
            .find_map(|scope| find_cpp_in_scope(index, scope, name, &accepts_entry, file_id))
        {
            return resolved(r, s.id, ResolutionMethod::ScopeChain);
        }
        // Then each namespace a `using namespace X;` in effect brings in.
        if let Some(s) = usings
            .iter()
            .filter(|u| u.member == "*")
            .find_map(|u| find_path(u.qualifier))
        {
            return resolved(r, s.id, ResolutionMethod::Import);
        }
    }

    // --- Step 0: scope-chain / type-tracking hints from parse-time resolution ---
    if let Some(hint) = &r.resolved_local_target {
        if hint == LOCAL_BINDING_SENTINEL {
            return ResolvedRef {
                original: r.clone(),
                target_symbol_id: None,
                unresolved_name: Some(name.clone()),
                skipped: false,
                resolution_method: Some(ResolutionMethod::LocalBinding),
                overloads: Vec::new(),
            };
        }

        // Type-tracking hint: "::type_tracking::ClassName" — look up ClassName.{name}
        // in the class_members map built from parent_symbol_id chains.
        if let Some(class_name) = hint.strip_prefix(TYPE_TRACKING_PREFIX) {
            let class_syms = index
                .short(class_name)
                .iter()
                .filter(|s| matches!(s.kind.as_str(), "class" | "mixin" | "extension" | "struct"));
            for class_sym in class_syms {
                if let Some(members) = index.class_members.get(&class_sym.id)
                    && let Some(&(_, member_id)) = members.iter().find(|(n, _)| *n == name.as_str())
                {
                    return resolved(r, member_id, ResolutionMethod::TypeTracking);
                }
            }
            // Type found but member not in DB — fall through to standard resolution.
        }

        // The scope chain matches by name alone, and an `impl Foo` block is in
        // scope under `Foo`: a type use must still bind to the type.
        if let Some(s) = index
            .qualified(hint)
            .iter()
            .find(|s| s.file_id == file_id && filter.accepts(&s.kind))
        {
            return resolved(r, s.id, ResolutionMethod::ScopeChain);
        }
    }

    // --- Step 1: local scope (file_symbols by short_name) ---
    let local_matches: Vec<&ExtractedSymbol> = file_symbols
        .iter()
        .filter(|s| {
            !unknown_receiver
                && s.short_name == *name
                && accepts(s.kind.as_str(), &s.qualified_name, &s.short_name)
        })
        .collect();

    if let Some(best) = pick_nearest_local(&local_matches, r.line, file_symbols) {
        // A C++ declaration and its out-of-line definition share a name.
        if let Some(s) = index
            .qualified(&best.qualified_name)
            .iter()
            .filter(|s| s.file_id == file_id)
            .min_by_key(|s| s.declaration_only)
        {
            return resolved(r, s.id, ResolutionMethod::ScopeChain);
        }
        if let Some(s) = index
            .short(&best.short_name)
            .iter()
            .find(|s| s.file_id == file_id)
        {
            return resolved(r, s.id, ResolutionMethod::ScopeChain);
        }
    }

    // --- Step 2: import-filtered match ---
    let mut visited: HashSet<&str> = HashSet::new();
    if let Some(id) = find_via_imports(name, filter, index, file_imports, &mut visited) {
        return resolved(r, id, ResolutionMethod::Import);
    }

    // --- Step 3: global match (all_symbols by short_name) ---
    let mut global_matches: Vec<&SymbolEntry> = index
        .short(name)
        .iter()
        .copied()
        .filter(|s| accepts_entry(s))
        .collect();
    // Receiver calls prefer methods: otherwise the shortest-qualified-name
    // tie-break below favours unqualified free functions over `Type::name`.
    if receiver_call && global_matches.iter().any(|s| s.kind == "method") {
        global_matches.retain(|s| s.kind == "method");
    }
    // Nothing here looks at the receiver, so `v.len()` binds to the only user
    // `len` whatever `v` is. For a std method name that is a guess, not an edge.
    // Nor, through an unknown C++ receiver, is a pick between members of
    // different classes; a declaration and its definition are one member.
    let ambiguous = unknown_receiver
        && global_matches
            .iter()
            .any(|s| s.qualified_name != global_matches[0].qualified_name);
    let by_name = if (receiver_call && is_std_method_name(lang, name)) || ambiguous {
        ResolutionMethod::NameOnly
    } else {
        ResolutionMethod::GlobalFallback
    };

    if global_matches.len() == 1 {
        return resolved(r, global_matches[0].id, by_name);
    }

    if global_matches.len() > 1 {
        let same_file: Vec<&&SymbolEntry> = global_matches
            .iter()
            .filter(|s| s.file_id == file_id)
            .collect();
        if same_file.len() == 1 {
            return resolved(r, same_file[0].id, by_name);
        }

        let pool = if same_file.len() > 1 {
            same_file.into_iter().copied().collect::<Vec<_>>()
        } else {
            global_matches.clone()
        };
        let best = pool
            .iter()
            .min_by_key(|s| (s.qualified_name.len(), s.declaration_only))
            .unwrap();
        return resolved(r, best.id, by_name);
    }

    // --- Step 3b: Python and C++ class-as-constructor (language-scoped) ---
    // `ClassName(...)` is emitted as a Call ref but constructs an instance.
    // `kind_compatible(Call, "class")` is false, so steps 1-3 (which match only
    // function|method|macro) never bind a class. Reaching here means no
    // function/method candidate resolved — so a same-named function still wins
    // (it would have returned above). Retry the name search as Construction,
    // which binds to `class` via `kind_compatible`, but keep the ref's Call
    // context: `sutra_impact` counts direct callers by `context_kind == "call"`
    // (impact.rs), so re-tagging Construction would *exclude* the site from the
    // caller count — the opposite of the goal. Python and C++ only: Rust/Dart/TS
    // resolution is unchanged, and a dynamic `factory()` base stays unresolved
    // (no class symbol of that name exists to bind).
    if matches!(lang, "python" | "cpp") && matches!(r.context_kind, RefContextKind::Call) {
        let as_construction = ExtractedRef {
            context_kind: RefContextKind::Construction,
            ..r.clone()
        };
        let retry = resolve_single(
            &as_construction,
            file_symbols,
            index,
            file_imports,
            file_id,
            lang,
        );
        if let Some(id) = retry.target_symbol_id {
            let method = retry
                .resolution_method
                .unwrap_or(ResolutionMethod::GlobalFallback);
            return resolved(r, id, method);
        }
    }

    // Kind-agnostic last resort; a Rust receiver call stays method-only. A
    // bare Rust call that reached here is a tuple-struct constructor or
    // something outside the workspace (`Err(..)`, a variant, a closure), so it
    // binds only a struct, never a type alias such as `type Err = ..` (sutra/487).
    if use_kind_filter && !matches!(filter, KindFilter::MethodOnly) {
        let fallback = index.short(name);
        let rust_call = lang == "rust" && matches!(r.context_kind, RefContextKind::Call);
        if let [only] = fallback
            && (!rust_call || only.kind == "struct")
        {
            return resolved(r, only.id, ResolutionMethod::GlobalFallback);
        }
    }

    unresolved(r)
}

/// The C++ scopes a name written on `line` is looked up in, innermost first:
/// the class or namespace enclosing it — for a member body, in-class or out
/// of line (`void ns::Foo::bar() {}`), the member's class — then each
/// enclosing namespace, then the global namespace `""`.
fn cpp_scopes(file_symbols: &[ExtractedSymbol], line: usize) -> Vec<&str> {
    let mut scope = match innermost_cpp_scope(file_symbols, line) {
        Some(s) if matches!(s.kind, SymbolKind::Struct | SymbolKind::Module) => {
            s.qualified_name.as_str()
        }
        // The C++ parser qualifies every function by its scope (an explicit
        // specialization's arguments go to `language_attrs`, not its name),
        // so no scope means the global namespace.
        Some(s) => scope_of(&s.qualified_name, &s.short_name).unwrap_or(""),
        None => "",
    };
    let mut scopes = vec![scope];
    while let Some((outer, _)) = scope.rsplit_once("::") {
        scopes.push(outer);
        scope = outer;
    }
    if !scope.is_empty() {
        scopes.push("");
    }
    scopes
}

/// The innermost function, class or namespace enclosing `line`; `None` at
/// file scope.
fn innermost_cpp_scope(file_symbols: &[ExtractedSymbol], line: usize) -> Option<&ExtractedSymbol> {
    file_symbols
        .iter()
        .filter(|s| {
            matches!(
                s.kind,
                SymbolKind::Function | SymbolKind::Method | SymbolKind::Struct | SymbolKind::Module
            ) && (s.start_line..=s.end_line).contains(&line)
        })
        .min_by_key(|s| s.end_line - s.start_line)
}

/// A C++ `using` in effect: `using X::f;` is qualifier `X`, member `f`;
/// `using namespace X;` is member `*`. A global path `::f` has qualifier `::`.
pub(crate) struct CppUsing<'a> {
    qualifier: &'a str,
    member: &'a str,
}

/// The `using`s in effect on `line`, in source order: those written before
/// it in the function, class or namespace enclosing both, or at file scope.
/// A namespace reopened later in the file does not see them, nor does a
/// file that includes this one.
pub(crate) fn cpp_usings<'a>(
    file_symbols: &[ExtractedSymbol],
    file_imports: &'a [ExtractedImport],
    line: usize,
) -> Vec<CppUsing<'a>> {
    file_imports
        .iter()
        .filter(|imp| imp.kind == USING_KIND && imp.line <= line)
        .filter(|imp| {
            innermost_cpp_scope(file_symbols, imp.line)
                .is_none_or(|s| (s.start_line..=s.end_line).contains(&line))
        })
        .filter_map(|imp| {
            let (qualifier, member) = imp.raw_path.rsplit_once("::")?;
            Some(CppUsing {
                qualifier: if qualifier.is_empty() {
                    "::"
                } else {
                    qualifier
                },
                member,
            })
        })
        .collect()
}

/// The names an out-of-line C++ definition written as `written` may stand
/// for, given the `using`s in effect where it is written, kept to those
/// `declared` accepts: after `using namespace N;`, `void C::m() {}` may define
/// `N::C::m`; after `using N::C;`, it may too. The parser names the definition
/// as written, since which namespace `C` lives in is known only from the
/// header that declares it (sutra/550). Distinct and in `usings` order.
pub(crate) fn cpp_using_qualified_names(
    written: &str,
    usings: &[CppUsing],
    declared: impl Fn(&str) -> bool,
) -> Vec<String> {
    let head = written.split("::").next().unwrap_or(written);
    let mut names: Vec<String> = Vec::new();
    for u in usings {
        if u.member != "*" && u.member != head {
            continue;
        }
        let qualifier = u.qualifier.trim_start_matches("::");
        if qualifier.is_empty() {
            continue;
        }
        let name = format!("{qualifier}::{written}");
        if declared(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The symbol `path` names in C++ `scope`. A declaration and its
/// out-of-line definition share a qualified name; the definition wins
/// (sutra/525), then one in the referring file.
fn find_cpp_in_scope<'i>(
    index: &SymbolIndex<'i>,
    scope: &str,
    path: &str,
    accepts: &impl Fn(&SymbolEntry) -> bool,
    file_id: i64,
) -> Option<&'i SymbolEntry> {
    let qualified = if scope.is_empty() {
        path.to_string()
    } else {
        format!("{scope}::{path}")
    };
    prefer_definition(
        index
            .qualified(&qualified)
            .iter()
            .copied()
            .filter(|s| accepts(s)),
        file_id,
    )
}

/// The C++ path `qualifier::name`. A leading `::` anchors it at the global
/// namespace. Otherwise it is tried in each enclosing scope, innermost first,
/// then wherever a symbol's qualified name ends with it: the parser does not
/// record `using` directives, and a base class is often named from another
/// namespace. A path that matches nothing in the workspace (`std::max`)
/// binds nothing.
fn find_cpp_qualified<'i>(
    index: &SymbolIndex<'i>,
    scopes: &[&str],
    qualifier: &str,
    name: &str,
    accepts: &impl Fn(&SymbolEntry) -> bool,
    file_id: i64,
) -> Option<&'i SymbolEntry> {
    if let Some(rest) = qualifier.strip_prefix("::") {
        let path = if rest.is_empty() {
            name.to_string()
        } else {
            format!("{rest}::{name}")
        };
        return find_cpp_in_scope(index, "", &path, accepts, file_id);
    }
    let path = format!("{qualifier}::{name}");
    scopes
        .iter()
        .find_map(|scope| find_cpp_in_scope(index, scope, &path, accepts, file_id))
        .or_else(|| {
            let suffix = format!("::{path}");
            prefer_definition(
                index
                    .short(name)
                    .iter()
                    .copied()
                    .filter(|s| accepts(s) && s.qualified_name.ends_with(&suffix)),
                file_id,
            )
        })
}

/// A definition over a bodiless declaration, then one in `file_id`, then the
/// first candidate.
fn prefer_definition<'i>(
    candidates: impl Iterator<Item = &'i SymbolEntry>,
    file_id: i64,
) -> Option<&'i SymbolEntry> {
    candidates.min_by_key(|s| (s.declaration_only, s.file_id != file_id))
}

/// A C++ constructor: a member named after its class (`ns::Foo::Foo`).
fn is_constructor(qualified_name: &str, short_name: &str) -> bool {
    scope_of(qualified_name, short_name)
        .is_some_and(|scope| scope.rsplit("::").next() == Some(short_name))
}

fn unresolved(r: &ExtractedRef) -> ResolvedRef {
    ResolvedRef {
        original: r.clone(),
        target_symbol_id: None,
        unresolved_name: Some(r.name.clone()),
        skipped: false,
        resolution_method: None,
        overloads: Vec::new(),
    }
}

/// The file a Rust path is written in.
struct PathSite<'a, 'i> {
    index: &'a SymbolIndex<'i>,
    file_symbols: &'a [ExtractedSymbol],
    file_imports: &'a [ExtractedImport],
    file_id: i64,
}

/// A module or type path from a crate's source root.
struct RustPath<'a> {
    src: &'a str,
    segs: Vec<&'a str>,
    /// Rooted in the workspace by `crate`/`self`/`super`, a crate name or an
    /// import, rather than guessed relative to the current module.
    anchored: bool,
}

impl RustPath<'_> {
    fn joined(&self) -> String {
        self.segs.join("::")
    }
}

/// How a path's first segment roots it.
enum Rooted<'a> {
    /// `crate`, `self`, `super` or a workspace crate name.
    Absolute(RustPath<'a>),
    /// `std`, `core`, `alloc`, `::x`, or `super` above the crate root.
    External,
    /// Anything else: an item or import of the current module, or a crate the
    /// workspace does not define.
    Relative,
}

/// Resolve the Rust path `qualifier::name` written on `line`, or `None` when it
/// leaves the workspace or reaches nothing. The qualifier is made absolute —
/// from `crate`/`self`/`super`, a crate name, a `use` import, or else the
/// current module and its glob imports — and the name is looked up only
/// there, never by name alone: `std::fs::read` must not bind a workspace
/// `fs::read`, nor `a::calls::handle` the `handle` of `b::calls`.
fn resolve_rust_path(
    site: &PathSite<'_, '_>,
    qualifier: &str,
    name: &str,
    line: usize,
    filter: KindFilter<'_>,
) -> Option<i64> {
    let file = site.index.rust_modules.get(&site.file_id)?;
    let crates = &site.index.crate_srcs;
    let qualifier = strip_generic_args(qualifier);
    let segs: Vec<&str> = qualifier.split("::").collect();
    let here = module_at(file, site.file_symbols, line);
    let mut targets = Vec::new();
    match root_path(&segs, &here, crates) {
        Rooted::Absolute(path) => targets.push(path),
        Rooted::External => return None,
        Rooted::Relative => {
            let imports: Vec<(&str, Option<&str>, usize)> = site
                .file_imports
                .iter()
                .map(|i| (i.raw_path.as_str(), i.alias.as_deref(), i.line))
                .collect();
            let named = imports.iter().find(|(path, alias, _)| {
                !path.ends_with("::*")
                    && alias
                        .or_else(|| path.rsplit("::").next())
                        .is_some_and(|n| n == segs[0])
            });
            if let Some(&(path, _, import_line)) = named {
                let import_site = module_at(file, site.file_symbols, import_line);
                let full: Vec<&str> = path.split("::").chain(segs[1..].iter().copied()).collect();
                targets.extend(import_target(full, import_site, crates));
            } else {
                targets.push(RustPath {
                    src: here.src,
                    segs: here.segs.iter().chain(&segs).copied().collect(),
                    anchored: false,
                });
                for &(path, _, import_line) in &imports {
                    let Some(prefix) = path.strip_suffix("::*") else {
                        continue;
                    };
                    let import_site = module_at(file, site.file_symbols, import_line);
                    let full: Vec<&str> = prefix.split("::").chain(segs.iter().copied()).collect();
                    targets.extend(import_target(full, import_site, crates));
                }
            }
        }
    }
    targets
        .iter()
        .find_map(|t| find_item(site.index, t, name, filter, site.file_id))
        .map(|s| s.id)
}

/// Where an imported path points. A `use child::item` path that no crate
/// root anchors is relative to the importing module.
fn import_target<'a>(
    path: Vec<&'a str>,
    site: RustPath<'a>,
    crates: &'a HashMap<String, String>,
) -> Option<RustPath<'a>> {
    match root_path(&path, &site, crates) {
        Rooted::Absolute(target) => Some(target),
        Rooted::External => None,
        Rooted::Relative => Some(RustPath {
            src: site.src,
            segs: site.segs.into_iter().chain(path).collect(),
            anchored: false,
        }),
    }
}

fn root_path<'a>(
    segs: &[&'a str],
    here: &RustPath<'a>,
    crates: &'a HashMap<String, String>,
) -> Rooted<'a> {
    let Some((&first, rest)) = segs.split_first() else {
        return Rooted::External;
    };
    let from = |src: &'a str, base: &[&'a str], rest: &[&'a str]| {
        Rooted::Absolute(RustPath {
            src,
            segs: base.iter().chain(rest).copied().collect(),
            anchored: true,
        })
    };
    match first {
        "" | "std" | "core" | "alloc" => Rooted::External,
        "crate" => from(here.src, &[], rest),
        "self" => from(here.src, &here.segs, rest),
        "super" => {
            let ups = segs.iter().take_while(|s| **s == "super").count();
            match here.segs.len().checked_sub(ups) {
                Some(keep) => from(here.src, &here.segs[..keep], &segs[ups..]),
                None => Rooted::External,
            }
        }
        crate_name => match crates.get(crate_name) {
            Some(src) => from(src, &[], rest),
            None => Rooted::Relative,
        },
    }
}

/// The module enclosing `line`: the file's module, extended by the innermost
/// inline `mod name { … }` around the line (`mod tests` in `src/a.rs` is
/// `a::tests`).
fn module_at<'a>(
    file: &'a RustFile,
    file_symbols: &'a [ExtractedSymbol],
    line: usize,
) -> RustPath<'a> {
    let inline = file_symbols
        .iter()
        .filter(|s| {
            s.kind == SymbolKind::Module
                && s.start_line < s.end_line
                && (s.start_line..=s.end_line).contains(&line)
        })
        .min_by_key(|s| s.end_line - s.start_line);
    RustPath {
        src: &file.src,
        segs: file
            .segs
            .iter()
            .map(String::as_str)
            .chain(
                inline
                    .into_iter()
                    .flat_map(|s| s.qualified_name.split("::")),
            )
            .collect(),
        anchored: true,
    }
}

/// The item `name` in `path`: directly there; else re-exported from a module
/// below it (`pub use child::*`, and a path to a child item that is not
/// re-exported would not compile); else, when `path` ends in a type, a member
/// of that type, whose `impl` may sit in any module of the crate.
fn find_item<'i>(
    index: &SymbolIndex<'i>,
    path: &RustPath<'_>,
    name: &str,
    filter: KindFilter<'_>,
    file_id: i64,
) -> Option<&'i SymbolEntry> {
    let candidates: Vec<(&'i SymbolEntry, String)> = index
        .short(name)
        .iter()
        .filter(|s| filter.accepts(&s.kind))
        .filter_map(|s| index.item_container(s, path.src).map(|c| (*s, c)))
        .collect();
    let pick = |matches: Vec<&(&'i SymbolEntry, String)>| {
        matches
            .iter()
            .find(|(s, _)| s.file_id == file_id)
            .or_else(|| matches.first())
            .map(|(s, _)| *s)
    };
    let target = path.joined();
    let direct: Vec<_> = candidates.iter().filter(|(_, c)| *c == target).collect();
    if !direct.is_empty() {
        return pick(direct);
    }

    // A `pub use child::*` or `pub use child::name` re-export: an item of a
    // direct child module. Deeper items are reached only through a chain of
    // re-exports, and taking them binds unrelated items (a `tests` helper).
    let child_of_target = |c: &str| {
        let rest = if target.is_empty() {
            Some(c)
        } else {
            c.strip_prefix(target.as_str())
                .and_then(|r| r.strip_prefix("::"))
        };
        rest.is_some_and(|r| !r.contains("::") && is_module_segment(r))
    };
    let reexported: Vec<_> = candidates
        .iter()
        .filter(|(_, c)| child_of_target(c))
        .collect();
    if !reexported.is_empty() {
        return pick(reexported);
    }

    let (&last, parent) = path.segs.split_last()?;
    // An anchored path through a module that does not exist there reaches
    // one re-exported under that name from elsewhere in the crate
    // (`pub use routes::shop::catalog;` in lib.rs makes `crate::catalog`).
    if is_module_segment(last) {
        if !path.anchored || index.is_module(path.src, &target) {
            return None;
        }
        let named: Vec<_> = candidates
            .iter()
            .filter(|(_, c)| {
                c.rsplit("::").next() == Some(last) && c.split("::").all(is_module_segment)
            })
            .collect();
        return pick(named);
    }
    let ty = last;
    let parent = RustPath {
        src: path.src,
        segs: parent.to_vec(),
        anchored: path.anchored,
    };
    find_item(
        index,
        &parent,
        ty,
        KindFilter::Context(&RefContextKind::TypeUse),
        file_id,
    )?;
    // An inherent `impl` sits in the type's crate, but a trait `impl` may sit
    // in any workspace crate (`impl TryFrom<Row> for chat_store::Message` in
    // the server), so members are taken from anywhere, the type's crate first.
    let members: Vec<(&'i SymbolEntry, bool)> = index
        .short(name)
        .iter()
        .filter(|s| filter.accepts(&s.kind))
        .filter_map(|s| {
            let file = index.rust_modules.get(&s.file_id)?;
            let qn = strip_generic_args(&s.qualified_name);
            let (owner, _) = qn.rsplit_once("::")?;
            (owner.rsplit("::").next() == Some(ty)).then_some((*s, file.src == path.src))
        })
        .collect();
    members
        .iter()
        .find(|(s, home)| *home && s.file_id == file_id)
        .or_else(|| members.iter().find(|(_, home)| *home))
        .or_else(|| members.iter().find(|(s, _)| s.file_id == file_id))
        .or_else(|| members.first())
        .map(|(s, _)| *s)
}

fn module_key(src: &str, path: &str) -> String {
    format!("{src}|{path}")
}

/// A module name segment (`db`, `r#type`), as opposed to a type (`Config`).
fn is_module_segment(seg: &str) -> bool {
    !seg.starts_with(char::is_uppercase)
}

fn resolved(r: &ExtractedRef, id: i64, method: ResolutionMethod) -> ResolvedRef {
    ResolvedRef {
        original: r.clone(),
        target_symbol_id: Some(id),
        unresolved_name: None,
        skipped: false,
        resolution_method: Some(method),
        overloads: Vec::new(),
    }
}

fn pick_nearest_local<'a>(
    candidates: &[&'a ExtractedSymbol],
    ref_line: usize,
    file_symbols: &[ExtractedSymbol],
) -> Option<&'a ExtractedSymbol> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }

    candidates
        .iter()
        .min_by(|a, b| {
            let scope_a = tightest_common_scope_size(a, ref_line, file_symbols);
            let scope_b = tightest_common_scope_size(b, ref_line, file_symbols);
            scope_a
                .cmp(&scope_b)
                .then_with(|| line_proximity_key(a, ref_line).cmp(&line_proximity_key(b, ref_line)))
        })
        .copied()
}

fn tightest_common_scope_size(
    candidate: &ExtractedSymbol,
    ref_line: usize,
    file_symbols: &[ExtractedSymbol],
) -> usize {
    file_symbols
        .iter()
        .filter(|s| {
            s.start_line <= ref_line
                && s.end_line >= ref_line
                && s.start_line <= candidate.start_line
                && s.end_line >= candidate.end_line
                && s.qualified_name != candidate.qualified_name
        })
        .map(|s| s.end_line - s.start_line)
        .min()
        .unwrap_or(usize::MAX)
}

fn line_proximity_key(sym: &ExtractedSymbol, ref_line: usize) -> (bool, usize) {
    if sym.start_line <= ref_line {
        (false, ref_line - sym.start_line)
    } else {
        (true, sym.start_line - ref_line)
    }
}

fn split_import_path(path: &str) -> Vec<&str> {
    if path.contains("::") {
        path.split("::").collect()
    } else {
        path.split('.').collect()
    }
}

fn rfind_separator(path: &str) -> Option<(&str, usize)> {
    if let Some(pos) = path.rfind("::") {
        Some((&path[..pos], 2))
    } else {
        path.rfind('.').map(|pos| (&path[..pos], 1))
    }
}

fn find_via_imports(
    name: &str,
    filter: KindFilter<'_>,
    index: &SymbolIndex<'_>,
    file_imports: &[ExtractedImport],
    visited: &mut HashSet<&str>,
) -> Option<i64> {
    for imp in file_imports {
        if visited.contains(imp.raw_path.as_str()) {
            continue;
        }

        let alias_match = imp.alias.as_deref().is_some_and(|alias| alias == name);

        let path = &imp.raw_path;
        let segments = split_import_path(path);
        let last_segment = segments.last().copied().unwrap_or("");

        if !alias_match && last_segment != name && !segments.contains(&name) {
            continue;
        }

        // First qualified-name match is checked for kind compatibility but not
        // searched past — mirrors the original scan's let-chain semantics.
        if let Some(s) = index.qualified(path).first()
            && filter.accepts(&s.kind)
        {
            return Some(s.id);
        }

        let import_prefix = rfind_separator(path)
            .map(|(prefix, _)| prefix)
            .unwrap_or(path.as_str());

        if let Some(s) = index
            .short(name)
            .iter()
            .find(|s| s.qualified_name.starts_with(import_prefix) && filter.accepts(&s.kind))
        {
            return Some(s.id);
        }

        if (last_segment == name || alias_match)
            && let Some(s) = index.short(name).iter().find(|s| filter.accepts(&s.kind))
        {
            return Some(s.id);
        }

        if alias_match
            && let Some(s) = index
                .short(last_segment)
                .iter()
                .find(|s| filter.accepts(&s.kind))
        {
            return Some(s.id);
        }
    }

    None
}
