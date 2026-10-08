# Adding language support to sutra

## Current state

Seven adapters ship, all registered in `default_registry()`
(`src/parser/adapter.rs`):

| Id | Extensions | Grammar crate | Boundary | Import resolver |
|---|---|---|---|---|
| `rust` | `rs` | tree-sitter-rust | Strong | `src/rust_imports.rs` |
| `dart` | `dart` | tree-sitter-dart | Moderate | `src/dart_packages.rs` |
| `c` | `c`, `h` | tree-sitter-c | Weak | `src/c_imports.rs` |
| `cpp` | `cc`, `cpp`, `cxx`, `c++`, `hpp`, `hh`, `hxx`, `h++`, `ipp`, `tpp`, `inl` (+ `h`, `c` by routing) | tree-sitter-cpp | Weak | `src/c_imports.rs` (shared with C) |
| `python` | `py` (`pyi` pattern-only) | tree-sitter-python | Weak | `src/python_imports.rs` |
| `javascript` | `js`, `jsx`, `mjs`, `cjs` | tree-sitter-javascript | Moderate | `src/js_imports.rs` |
| `typescript` | `ts`, `tsx`, `mts`, `cts` | tree-sitter-typescript (TSX) | Moderate | `src/js_imports.rs` + `src/tsconfig.rs` |

`.h` and `.c` are shared between C and C++; see
[Routing shared extensions](#routing-shared-extensions-h-c).

Everything above Layer 0 — constraints (DD), similarity (HRR), components,
review — is language-agnostic *in principle*. In practice every language
added so far needed post-hoc fixes at sites the old version of this guide
didn't list (sutra/119, /261, /280, /295, /526, /535). The
[integration checklist](#integration-checklist) is that list. Work through
it in full; don't stop at "parser + registration".

## Adapter interface

Every language implements `LanguageAdapter` (`src/parser/adapter.rs`):

```
language_id()                  → &str               // "rust", "cpp"
extensions()                   → &[&str]            // indexed extensions
pattern_extensions()           → &[&str]            // superset; extras are forbidden_pattern-only (.pyi)
grammar()                      → tree_sitter::Language
grammar_source(src)            → Cow<str>           // byte-preserving rewrite before parsing (C++ macro blanking)
fallback_grammar_source(src)   → Option<String>     // second attempt when the first parse has errors (C/C++ #if blanking)
parse(ctx)                     → ParseResult        // symbols, refs, imports
test_line_ranges(ctx)          → Vec<(u32, u32)>    // test-only spans inside a production file
is_test_path(path)             → bool               // whole-file test convention
module_boundary_hints()        → ModuleBoundaryStrength
```

`parse()` returns `ParseResult`:
- `Vec<ExtractedSymbol>`: definitions with kind, qualified name,
  visibility, signature, docstring, complexity metrics, `language_attrs` JSON
  and flags.
- `Vec<ExtractedRef>`: identifier references with a `context_kind`.
- `Vec<ExtractedImport>`: raw import strings, resolved later.

**Variable/constant extraction.** Index top-level and class-level bindings:
immutable (`const`, `final`, `readonly`) → `SymbolKind::Const`, mutable →
`SymbolKind::Static`. Otherwise `sutra_lookup` can't find module-level
configuration or global state.

**The test hooks are opt-in.** `test_line_ranges` and `is_test_path` default
to "nothing is test". A language that skips them gets its tests counted as
production code by every `forbidden_pattern` rule (sutra/295).

## Integration checklist

Each row is a site a new adapter must touch, the failure if it doesn't, and
the incident that put it here. "Registry-derived" means the site reads the
registry and needs nothing new, but has a pinned test that does.

| # | Site | File | Without it | Incident |
|---|---|---|---|---|
| 1 | Grammar dependency | `Cargo.toml` | — | — |
| 2 | Parser module | `src/parser/{lang}.rs`, `pub mod` in `src/parser/mod.rs` | — | — |
| 3 | Adapter struct + registration | `src/parser/adapter.rs`: `impl LanguageAdapter`, `default_registry()` | Files are never walked. | — |
| 4 | Complexity arms | `src/parser/complexity.rs` (`classify_cognitive`, cyclomatic walk) | Every function reports complexity 0. The hotspot, refactor-target and similarity weighting all go silent. | — |
| 5 | Test scope | `is_test_path` and, if the language marks tests inline, `test_line_ranges` on the adapter | `forbidden_pattern` rules fire on test files. | sutra/295 |
| 6 | Import resolver | `src/{lang}_imports.rs`, `Db::unresolved_{lang}_imports` in `src/db/mod.rs`, called from `resolve_references` in `src/pipeline.rs`, `pub mod` in `src/lib.rs` | Zero import edges: `sutra_deps` is empty, PageRank has no import graph, and every `forbidden_dep`/`boundary` constraint is dormant. Fails silently. | sutra/119 |
| 7 | Resolver language gates | `src/resolver.rs`: `lang == ...` arms in `resolve_single` (receiver-call kind filter, constructor skipping, qualified-path binding) and `is_std_method_name` (`RUST_STD_METHODS`, `CPP_STD_METHODS`) | Refs resolve by bare name only. Receiver calls bind free functions, and `x.size()` binds a workspace `size`. | sutra/513, /534, /547 |
| 8 | Language aliases | `LANGUAGE_ID_ALIASES` in `src/parser/adapter.rs` (applied by `workspace::canonical_languages` at CLI add, MCP register and workspaces.toml load) | A workspace declared with an alias (`c++`) matches no adapter and indexes nothing, with no error. | sutra/535 |
| 9 | Lessons language tags | `LANGUAGE_ALIASES` in `src/lessons.rs`. `KNOWN_LANGUAGES` is registry-derived. | A lesson tagged with one spelling is filtered out of a workspace using the other. | sutra/280 |
| 10 | Path → language | Registry-derived via `adapter::language_for_path` and `LanguageRegistry::language_for_path`. Never add a literal ext→language table. Pinned test: `language_for_path_covers_every_registered_adapter` (`adapter.rs`). | Three literal tables drifted before: the lessons filter, the guard's `parse_proposed`, and `symbol_diff`, which silently reported no changes for C/Python and later JS/TS. | sutra/261, /280, /283, /526 |
| 11 | `symbol_diff` | `diff_file` / `diff_files` in `src/tools/symbol_diff.rs` take the registry. Nothing new, as long as #10 holds. | — | sutra/261, /526, /532 |
| 12 | Boundary multiplier | `module_boundary_hints()`. Pinned test in `adapter.rs` asserts every language's multiplier. | Component scoring treats the language as Weak by default. | — |
| 13 | Pattern rules | Registry-derived via `adapter_for_pattern_path`. Pinned test: `remaining_languages_exclude_test_paths` (`src/constraints/patterns.rs`); add a `Case` with a language-only query, a production path and test paths that must be excluded. | — | sutra/295 |
| 14 | Lessons round trip | Test in `src/tools/remember.rs` (see `cpp_file_lesson_round_trips_through_cxx_canonical_tag`): a lesson anchored to a file of the language surfaces in that language's workspace and not in a neighbour's. | — | sutra/280, /535 |
| 15 | Shared extensions | `SHARED_EXTENSIONS` in `adapter.rs`, only if the new grammar also parses an extension another adapter owns. See the C++ section for the routing rule and its reparse contract. | Last registration wins `ext_map`, and the other language loses the extension. | sutra/532 |
| 16 | Parser stamp | Automatic: `build.rs` hashes `src/parser/` and `src/resolver.rs` into `SUTRA_PARSER_STAMP`. Only matters if extraction logic lives elsewhere. | Unchanged files keep stale symbols after an extractor change. | sutra/364 |
| 17 | Contract tests | `tests/parse_{lang}_test.rs` through the public `parse_file`: smoke parse, every symbol kind, visibility, refs by context kind, imports, complexity, flags, registration. Plus a pipeline fixture asserting non-zero import edges. | — | sutra/536 |
| 18 | README | Languages list in `README.md`. | — | — |

Two things the checklist cannot catch:

- **Flag bits are not uniform.** `FLAG_TEST` (0x01) means test everywhere.
  0x02 is `cfg(test)` only in Rust and Dart; TypeScript uses it for
  `override`. Read it through `parser::flags_mark_test(flags, language)`,
  never bare.
- **Dogfood on a real codebase before calling it done.** Every C++ defect
  after the parser phase (sutra/545–554) was found that way, not by unit
  tests.

### Deliberately language-gated sites

These match on language literals and don't include C, C++, Python or JS/TS.
That's by design: each needs language-specific work that has not been
justified yet. Don't "fix" them by adding a language to the `matches!`; each
needs real per-language logic first.

| Site | Languages | Why it is gated |
|---|---|---|
| `import_edges::content_import_edges`, called from `guard::extract_proposed_imports` | rust, dart | Content-based edges for not-yet-written files. Other languages fall back to the file's indexed edges. |
| `constraints/external.rs` `external_crate_of_import` | rust, dart | Other languages return `None`, so `external` rules never fire for them. C/C++ `#include <...>` has no package name to report. |
| `similarity/diff.rs` `fn_kinds_for_language` | rust, dart | Shape-diff node kinds were only back-tested on these two. |
| `parser/literals.rs` `indexed_language` | rust, dart | String-literal indexing. |
| `tools/dup_exists.rs` `TREE_BODY_LANGUAGES` | python | Tree-body duplicate matching. |
| `tools/sibling_pattern.rs` `supported` | rust, dart | Its stoplist is Rust/Dart only. |
| `parser/mod.rs` `flags_mark_test` (the 0x02 bit) | rust, dart | See flag bits above. |
| `guard.rs` `extract_proposed_imports` workspace layout | rust | Cargo workspace layout only. |
| `tools/orphans.rs` unreferenced-variable exemption | dart | Works around the Dart adapter not emitting public-variable reads (sutra/497). |

## C (as built)

`src/parser/c.rs`, `src/c_imports.rs`.

- **Kinds**: `function_definition` → Function, `struct_specifier` /
  `enum_specifier` with body → Struct / Enum, `type_definition` → TypeAlias,
  `preproc_function_def` → Macro, `preproc_def` and top-level variables →
  Const. Prototypes are **not** symbols. Every function would otherwise
  appear twice, with nothing to pair the two.
- **Names**: no namespaces. The short name is the qualified name, and the
  file path disambiguates `static` functions.
- **Visibility**: `static` → private, else pub.
- **Preprocessor**: `#if`/`#ifdef` blocks are descended into (sutra/541), so
  every branch's symbols are indexed unconditionally. When a parse has
  errors, a second parse with conditional directives blanked is tried
  (sutra/551; see the C++ risks).
- **Includes**: quoted includes resolve relative to the includer, then the
  workspace root, then `-I`/`-isystem` dirs from a `compile_commands.json`
  at the workspace root. `<...>` includes stay unresolved externals.
  `unresolved_include_imports` covers both C and C++ (sutra/533).
- **Tests**: `*_test.c`, `test_*.c`, `test/`/`tests/` dirs.

## Python (as built)

`src/parser/python.rs`, `src/python_imports.rs`.

- **Kinds**: functions, methods, classes (Struct), `decorated_definition`
  unwrapped, module-level assignments as Const/Static.
- **Visibility**: a leading `_` means private.
- **Resolution**: name-based. A `Call` that binds nothing is retried as a
  `Construction`, so `Foo()` binds class `Foo` (shared with C++, the
  `python | cpp` arm in `resolver.rs`). `getattr`, `*args` forwarding and
  dynamic imports are invisible; accept the noise.
- **Imports**: relative imports resolve against the package root, and
  absolute dotted paths map to `foo/bar.py` or `foo/bar/__init__.py`.
  Packages outside the workspace stay unresolved.
- **Stubs**: `.pyi` is pattern-only (`pattern_extensions`). Indexing it would
  double every symbol its `.py` sibling declares (sutra/275).

## C++

Design decisions settled in sutra/525; grammar measurements behind them are in
sutra/538 (leveldb, Hyprland, udis86, kala-reverse).

### Language id

`cpp`. Workspace languages also accept `c++` and `cxx`, which are
canonicalized to `cpp` on CLI add, MCP register and workspaces.toml load
(`LANGUAGE_ID_ALIASES`). Lessons canonicalize the other way: `cpp` and `cxx`
fold onto `c++` (`lessons.rs` `LANGUAGE_ALIASES`), applied to both stored
tags and workspace languages, so lesson filtering doesn't depend on spelling.

### Extensions

cpp owns `cc`, `cpp`, `cxx`, `c++`, `hpp`, `hh`, `hxx`, `h++`, `ipp`, `tpp`,
`inl` (`cpp::EXTENSIONS`). C++20 module units (`cppm`, `ixx`) are not
indexed. `.h` and `.c` are shared with the C adapter; see the next section.

### Routing shared extensions (`.h`, `.c`)

An extension maps to an **ordered candidate list** of adapters:
`.h → [cpp, c]`, `.c → [c, cpp]`. The adapter is the first candidate the
workspace declares in `languages`:

| Workspace languages | `.h` | `.c` |
|---|---|---|
| `c` | c | c |
| `cpp` | cpp | cpp |
| `c`, `cpp` | cpp | c |

- Mixed workspaces send `.h` to cpp. On leveldb, the C++ grammar was never
  worse than C on any header, including pure-C API headers under
  `extern "C"`. The C grammar broke 39/40 class headers.
- A cpp-only workspace sends `.c` to cpp. Before this, such a workspace didn't
  index `.c` at all. This is also how a decompiled C++ corpus like
  kala-reverse opts into the C++ grammar: declare `languages = ["cpp"]`.
- **No fallback to C on parse errors.** On the sutra/538 corpora it would have
  rescued zero headers, while doubling parse cost on the 16–78% of files that
  macros push into error. It would also flip a file's grammar when an edit
  tips the error comparison, churning symbol ids.
- **No content sniffing.** A header would flip language when someone adds
  `class`.
- **No per-workspace extension → language override.** sutra/538 measured
  +0.35% function names on kala and 38 resolvable qualified callees. That
  isn't worth a permanent config surface, and the candidate-list rule above
  already covers the opt-in.

**Where resolution happens.** `LanguageRegistry::for_languages(&[String])`
builds a workspace-scoped registry. It resolves each shared extension once, at
construction, so `adapter_for_extension` keeps its signature.
`default_registry()` has no workspace context and keeps `.h → c`, so
behavior without a workspace is unchanged.

- The pipeline, freshness, the CLI and the MCP parse paths build the scoped
  registry from `workspace.languages`.
- The guard builds it from `SELECT DISTINCT language FROM files`
  (`guard::indexed_registry`). This covers proposed files that aren't indexed
  yet. Tools that hold a database but no workspace entry (review, constraints,
  `sutra_similar`) use the same source via `LanguageRegistry::for_index`.
- Every adapter stays registered in a scoped registry; only path → adapter
  resolution moves. Lookups by stored `files.language` or by a rule's
  `language` are unaffected.
- `extensions_for_languages` follows the routing, so a cpp-only workspace
  walks `.h` and `.c`.
- `symbol_diff` (`diff_file`, `diff_files`) takes the registry rather than the
  global `language_for_path`, which stays default-routed for path-only callers
  with no workspace.
- `any_language_is_test_path` unions every adapter's rules and never picks a
  grammar, so it is unaffected.

**Pattern rules follow the routing.** A `forbidden_pattern` rule applies to a
path only when the registry routes the path to the rule's language
(`adapter_for_pattern_path`), and rule coverage counts the same way. A
`language = "cpp"` rule therefore matches `.h` in a cpp or mixed workspace,
and a `language = "c"` rule stops matching `.h` once the workspace declares
cpp, since the header is C++ there.

**Routing changes force a reparse.** Changing a workspace's `languages`
changes which grammar its `.h` files get, and so changes their symbol ids.
The drift probe reports a file whose stored `files.language` differs from its
routed language as `changed`, whatever its bytes. `parse_single_file` skips
neither the mtime nor the content-hash short-circuit for such a row. Both the
incremental and the full parse therefore re-extract it.

### Declarations vs definitions

- **In-class member declarations** → `Method`. These are the API surface and
  the only home of pure virtuals. A bodiless declaration carries
  `language_attrs.declaration_only: true`. Complexity, similarity and the
  shape diff skip it; otherwise every method would appear twice, once at
  complexity 0.
- **Namespace-scope prototypes** (`int f(int);` in a header) → `Function`
  with `declaration_only: true`, qualified with the enclosing namespaces
  (sutra/552). This covers templates and `extern "C"` blocks, where a
  prototype gets `FLAG_FFI_ENTRY`. C doesn't do this (see above): C has no
  qualified definitions to pair them with.
- **Out-of-line definitions** (`void Foo::bar() {}`) → `Method` with the same
  qualified name `Foo::bar`, and `language_attrs.out_of_line: true`.
  Template arguments in the qualifier are dropped (`Foo<T>::bar` →
  `Foo::bar`). When the class is defined in the same file, the definition
  becomes a child of the class and takes the access of its in-class
  declaration; otherwise it stays where it was written, `pub`.
- **Two pipeline passes fix what one file can't see.** Both run at the start
  of `resolve_references` (`pipeline.rs`), on every pass, so they undo
  themselves when the header changes:
  - `requalify_cpp_out_of_line` (sutra/550): after `using namespace N;`,
    `void C::m() {}` is extracted as `C::m` but defines `N::C::m`. It is
    renamed when its written name declares nothing and exactly one name the
    `using`s in effect allow does. The old name is kept in
    `requalified_from`.
  - `retype_cpp_out_of_line` (sutra/554): the parser can't tell
    `void ns::f() {}` from a member definition, so it emits `Method`. A
    definition whose final name matches a `declaration_only` function, and
    no `declaration_only` method, becomes `Function`. Side effect: receiver
    calls (`MethodOnly`) no longer bind it.
- When a declaration and a definition share a name, the resolver prefers the
  bodied definition as a `Call` target, and qualified-name lookup
  (`sutra_impact`, `sutra_symbol`) prefers the bodied row (sutra/546).

### Overloads

Overloads share a `qualified_name` and differ by signature. The symbols table
has no uniqueness constraint that blocks this, and `sutra_symbol` returns
every overload.

The resolver does no overload resolution. A call to `foo` links to **every**
overload of `foo`: that over-reports callers but never misses one, while
linking none would make `sutra_refs` and `sutra_impact` silently wrong for
overloaded APIs (sutra/543).

How it is stored: the resolver binds one overload as before (definitions
before declarations, then the referring file's), and `overload_siblings` adds
the rest of the set: same `qualified_name` and kind, and definitions only
when it bound a definition. The pipeline writes **one ref row per target**,
so every reader keyed on `target_symbol_id` is correct unchanged. Exclusions:
a name-only binding stays one row, and a `static` / anonymous-namespace
function in another file is never an overload, since it is not callable from
there.

Invariants the rows rely on:

- `refs` rows are one per *site* `(line, col, context_kind)` except for these
  overload rows. Resolution counters count sites, not rows.
- On the incremental path an edit unbinds only the rows that point into the
  edited file. `resolve_file_refs` therefore resolves each site once and
  drops the carried rows at that site. Otherwise the untouched overloads'
  rows would be duplicated.
- Known miss: an overload that is only *declared* in the workspace, while a
  sibling is defined, does not get a row (`SymbolEntry` has no signature to
  pair declarations with definitions).

### Resolution

Set in sutra/534 (`resolver.rs`, the `lang == "cpp"` arm of
`resolve_single`):

- **Qualified refs** (`ns::f`, `Foo::make`) bind only where the path leads.
  `::x` is the global namespace. Otherwise the path is tried in each
  enclosing scope, innermost first, then anywhere a symbol's qualified name
  ends with it (this covers `using namespace` and base classes named from
  another namespace). A path matching nothing in the workspace (`std::max`)
  stays unresolved rather than binding a same-named workspace symbol.
- **Unqualified names** search enclosing scopes outward: the enclosing class
  (for an in-class or out-of-line member body, the member's class), each
  enclosing namespace, then the global namespace. A name no scope declares
  falls through to the shared by-name steps.
- **Receiver calls** (`x.m()`, `p->m()`) bind only methods, as in Rust.
  `this->m` looks in the enclosing class first. Any other receiver has a type
  the parser doesn't track, so it skips the same-file scope lookup and binds
  by name alone (sutra/547). Without that, `mem->Get()` inside `DBImpl::Get`
  bound to `DBImpl::Get` as if it were certain.
- **`Foo(args)`** is emitted as a `Call`. It binds the class, like
  `new Foo(..)`, never the constructor `Foo::Foo`; a callable named `Foo`
  still wins. The ref keeps its `Call` context so `sutra_impact` counts it.
- **Declaration/definition pairs** resolve to the definition. The resolver
  reads `declaration_only` through `SymbolEntry`.
- **`using`** (sutra/544): the parser records `using namespace X;` and
  `using enum X;` as imports of `X::*` and `using X::f;` as one of `X::f`,
  kind `using` (include resolution skips them). One is in effect for a name
  written after it in the same function, class or namespace block, or
  anywhere after it at file scope; a reopened namespace or an including file
  doesn't see it. `using X::f;` binds `f` only through that path, before the
  scope chain, and leaves it unresolved if the path leads outside the
  workspace (`using std::max;`). A `using namespace` is searched after the
  scope chain fails.
- **Std method names**: a receiver call bound by name alone whose name is in
  `CPP_STD_METHODS` (`size`, `push_back`, `c_str`, `load`, …) is recorded
  `NameOnly`, as Rust's list does (sutra/513). A user type with an STL-like
  API (`Slice::size()`) pays for this too.

### Templates

`template<...> X` is unwrapped to the symbols `X` declares, the way Python's
`decorated_definition` is. The symbol's span starts at `template`, the
parameter list goes into `language_attrs.template_params`, and the signature
is prefixed with `template<...>`. Nested headers
(`template<class T> template<class U>`) join with a space. A class template
gets the signature `template<...> class Foo`.

Specializations keep the primary's name: `template<> class Foo<int>` and
`template<> void f<int>(int)` are `Foo` and `f`, with
`language_attrs.specialization_args: "<int>"`.

A `concept` is a `Trait`: it names requirements on a type, the role a trait
bound plays. It isn't a type, so `TypeAlias` would misdescribe it.

### Test macros

Test-registration macros look like function definitions: gtest `TEST`,
`TEST_F`, `TEST_P`, `TYPED_TEST` and `TYPED_TEST_P`, Catch2 `TEST_CASE`,
`TEST_CASE_METHOD` and `SCENARIO`, and doctest `TEST_CASE` and
`TEST_CASE_FIXTURE`. The grammar parses them in one of two shapes,
depending on the arguments:

- **Identifier arguments** (`TEST(Suite, Name) {`) parse as a
  `function_definition`. The arguments become parameter types, and there may
  be no return type. Hyprland's `TEST_CASE(name) {` is an example.
- **A string argument** (`TEST_CASE("does x") {`) can't be a parameter. It
  parses as a call `expression_statement` with a MISSING `;`, followed by a
  sibling `compound_statement` that holds the body. The symbol spans both
  nodes.

In either shape, the macro name isn't used as the symbol name. Instead:

- The symbol is a `Function` named from the macro's arguments, joined with
  `.`. String-literal quotes are stripped, and Catch2 tag arguments
  (`"[tag]"`) are dropped. So `TEST(Suite, Name)` becomes `Suite.Name`,
  `TEST_CASE("does x", "[fast]")` becomes `does x`, and
  `TEST_CASE_METHOD(Fix, "does y")` becomes `Fix.does y`.
- `FLAG_TEST` is set.
- The separator is `.`, not `::`, so the suite doesn't read as a class
  qualifier to name resolution.
- `test_line_ranges` returns the same spans. Pattern rules then skip tests
  that share a file with production code.

Catch2's `SECTION` and doctest's `SUBCASE` live inside a test body, so they
are not symbols. Project-specific macros aren't recognised: Hyprland's
`SUBTEST` yields functions named `SUBTEST`.

Without this, `TEST` becomes a name collision hundreds of entries wide.

Test paths: `*_test.*` and `*_unittest.*` on any C++ extension, plus
`test/`/`tests/` dirs.

### FFI entry points

A non-`static` function defined or declared inside `extern "C"` gets
`FLAG_FFI_ENTRY`. This covers both the block form and the single-declaration
form. A `static` function inside the block still has internal linkage, so it
isn't flagged. `extern "C++"` isn't flagged either.

### Module boundary strength

Weak. Namespaces are open and nothing enforces them. Revisit if C++20 modules
are ever indexed.

### Layering

`cpp.rs` reuses `c.rs` helpers for the C subset, with their visibility widened
to `pub(super)`, the same way `typescript.rs` reuses `javascript.rs`.
`cpp::parse` is `c::parse_dialect(ctx, Dialect::Cpp)`. C extraction is not
copy-pasted.

### Parse-error mitigation

Macros, not C++ syntax, cause most parse errors on real code. Two
byte-preserving rewrites run before tree-sitter sees the file.

**`cpp::blank_macros`** (`grammar_source`, always applied) blanks four
macro shapes:

- export macros between `class` and the name (`class LEVELDB_EXPORT DB`,
  sutra/545);
- annotations after a declarator (`GUARDED_BY(mu_)`,
  `void Lock() EXCLUSIVE_LOCK_FUNCTION()`, sutra/548), which tree-sitter
  reads as the declarator, so a method named after the macro replaced the
  real member;
- object-like macros leading a declaration (`APICALL SP<T> N::f() {`,
  sutra/553), which read as the return type and folded the real one into the
  qualifier (`SP::N::f`);
- macro calls at a declaration start with a bare operator argument
  (`GTEST_IMPL_CMP_HELPER_(LT, <)`, sutra/555). The `<` opens a template
  argument list that never closes, and how far that error spreads depends
  on the code around it: once sutra/553 blanked the `GTEST_API_` macros
  nearby, it swallowed all of `namespace testing` in gtest.h (379 → 0
  symbols). A blanked call counts as a declaration boundary, so the macros
  after it are still blanked.

Blanking changes the error-recovery context of everything near it, so test a
new rule on whole real files, not just snippets.

Guards against over-blanking:

- A leading caps run is blanked only when a whole `type declarator` follows
  it, so `HANDLE f()` and `DWORD WINAPI f()` keep their caps return type.
  `APICALL T f()` with a caps return type stays unfixed: it has the same
  shape as `DWORD WINAPI`.
- The annotation rule needs a real declarator before the macro, so statement
  macros (`if (x) CHECK(y);`), `Status OK(x);`, and K&R `f P((int))`
  wrappers are left alone.
- Its backward token scan skips comments and directive lines. Without that,
  `// their own inverse` reads as a type and a name, and 2283 Hyprland
  test-macro lines were blanked.

**Conditional-directive fallback** (`fallback_grammar_source`, C and C++,
sutra/551). An `#if` inside a construct, such as a mem-initializer list in
leveldb's `env_posix.cc`, can wrap the rest of the file in one ERROR node
and leave no symbols. When the primary parse has errors, the parser pool
re-parses with every `#if`/`#else`/`#endif` line blanked. It keeps the
fallback only if it yields more symbols, or as many with a clean parse.

- Symbol count is the yardstick because error-byte coverage misranks:
  astrolog `xscreen.cpp` has a whole-file ERROR root whose intact children
  still extract, and its fallback nests the file tail in one function.
- Branches whose braces don't balance would leave a `{` unmatched if all of
  them stayed live, as when `#if`/`#else` gives one body two heads (googlemock
  `gmock-matchers-comparisons_test.cc`: `TEST(T, DISABLED_X) {` / `TEST(T, X) {`).
  So the fallback keeps only the first unbalanced branch of each conditional
  and blanks the rest (sutra/556). Balanced branches all stay live. On the
  corpora this took that file from 0 to 288 symbols and astrolog `swecl.cpp`
  from 44 to 88; no other file changed.
- ERROR nodes are deliberately not descended into. In `env_posix.cc` a class
  swallows the rest of the file, so its "members" would be misattributed.

### Dogfood results

Measured at `cd3111d` (2026-10-08) on scratch copies, `languages = ["cpp"]`,
with a hand-written `compile_commands.json` at the root (leveldb
`-I include -I .`; Hyprland `-I . -I src -I protocols`). The first pass,
before sutra/545–554, is in sutra/536.

| | leveldb (core) | leveldb (+ third_party) | Hyprland | astrolog |
|---|---|---|---|---|
| Files | 133 | 405 | 1096 | 44 |
| Parse without errors | 95.5% | 77.3% | 84.9% | 22.7% |
| Symbols | 3498 | 15445 | 22062 | 6413 |
| Ref sites | 16118 | 73450 | 136571 | 40832 |
| — resolved | 54.3% | 48.6% | 45.3% | 78.0% |
| — name-only | 21.7% | 11.2% | 23.4% | 9.5% |
| — local binding | 0.9% | 4.4% | 1.0% | 0.0% |
| — unresolved | 23.1% | 35.8% | 30.4% | 12.4% |
| Quoted includes resolved | 405/439 | 545/1067 | 4329/4438 | 43/43 |
| Out-of-line definitions | 305 | 829 | 5387 | 2 |
| — unpaired with a declaration | 0 | 133 | 5 | 2 |

How to read it:

- **Ref sites** count one per `(line, col, context_kind)`, so overload rows
  (sutra/543) aren't double-counted. *Resolved* excludes name-only bindings,
  which are guesses by design (std method names, unknown receivers). The
  `sutra parse` summary line counts name-only as resolved.
- **Unresolved is mostly correct.** The top unresolved names on leveldb are
  `string`, `vector`, `push_back`, `ostream`, `printf`, and gtest's
  `EXPECT_EQ`/`ASSERT_TRUE` (see the next bullet). They aren't defined in the
  workspace, so binding them would be wrong.
- **leveldb + third_party**: 50980 of 73459 refs resolved (69%), 28 unpaired
  out-of-line definitions, all in third_party. sutra/553 briefly emptied
  googletest's `gtest.h` (59% resolved, 133 unpaired) until sutra/555.
  googlemock's `gmock-matchers-comparisons_test.cc` extracts 0 symbols for
  an unrelated reason (it did before sutra/553 too).
- **Unresolved quoted includes** are all outside the hand-written `-I` set:
  leveldb's are `gtest/gtest.h`, `benchmark/benchmark.h` (third_party
  include dirs) and the generated `port/port_config.h`; Hyprland's are
  build-generated headers (Wayland protocol bindings, `version.h`,
  `build.hpp`). A real CMake `compile_commands.json` closes
  them (sutra/536 measured 1051/1056 on leveldb).
- **Pairing**: every core-leveldb out-of-line definition pairs with its
  declaration. Hyprland went 2757 → 355 (sutra/550) → 13 (sutra/552) → 5
  (sutra/553); the rest are explicit specializations of class-template
  members and a class body broken by a `DEFINE_PROP` member macro. 349
  Hyprland definitions are retyped to `function` (sutra/554).
- **Test macros**: leveldb has 230 gtest tests, all named `Suite.Name` and
  none named `TEST`. Hyprland's own `SUBTEST` macro isn't recognised and
  yields 47 functions named `SUBTEST`.
- **astrolog** is pre-ANSI-era C++: K&R `CONST` and `P((args))` macros push
  most files into error, but intact children still extract, so its symbols
  and resolution hold up.
- **Wall time**: leveldb full index 73s, dominated by git history ingestion
  (sutra/536 measured parse + resolve at about 2s). Hyprland took 140–148s in sutra/536. No
  parse timeouts on any corpus.

### Known gaps

Not modelled; each is a deliberate stop, not a pending bug:

- **ADL.** An unqualified call is never looked up through its argument
  types' namespaces. It falls through to the by-name steps.
- **Overload resolution.** A call links to every overload (see above). A
  declared-only overload with a defined sibling gets no row.
- **Template-dependent names** (`T::value`, `typename T::iterator`),
  **namespace aliases** (`namespace fs = ...`) and **typedef'd qualifiers**
  stay unresolved or bind by name.
- **Macros.** Only the three blanked shapes above are handled. Remaining
  failure sources on the dogfood corpora: `if UNLIKELY(x)` (Hyprland),
  `= {}` default arguments, `typeid`, `decltype(member)` in argument lists,
  and K&R-era `CONST` / `P((args))` (astrolog). A class whose head the blanker
  doesn't match (anything between the macros and the name other than
  `[[...]]` attributes) isn't extracted, so refs to it stay unresolved,
  including through a `using` that names it. Budget for this in the adapter's error
  tolerance.
- **Explicit specializations of class-template members** and class bodies
  broken by a member macro (`DEFINE_PROP`) leave a handful of out-of-line
  definitions unpaired.
- **C++20 modules** (`cppm`, `ixx`, `import`/`export module`) are not
  indexed.
- **`compile_commands.json`** is read only from the workspace root
  (`c_imports::parse_compile_commands`). A build directory elsewhere has to
  be copied or symlinked in. It affects include edges only, never symbols
  or ref resolution.
- **tree-sitter-cpp defects**: comma expressions inside parenthesized
  conditions, and `T *this;` local declarations (which Ghidra emits). Both
  matter only for decompiled `.c` routed to cpp.
- **`sutra_impact` is not read-only**: it writes guard acks to
  `<workspace>/.sutra/acks/`. Dogfood third-party repos from a copy.
