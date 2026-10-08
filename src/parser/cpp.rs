//! C++ adapter. Layered on `c.rs` the way `typescript.rs` layers on
//! `javascript.rs`: the C subset (functions, structs, enums, typedefs, macros,
//! globals, includes) goes through the C extractors with [`Dialect::Cpp`], so
//! the two languages cannot drift apart on shared syntax. References have
//! their own walker here (qualifiers, receivers, scoped locals), sharing the
//! C definition-name table.
//! Design decisions: `docs/adding-languages.md` § C++ (sutra/525).

use std::borrow::Cow;

use crate::error::Result;
use crate::parser::adapter::{ParseContext, node_text, path_has_dir_segment};
use crate::parser::c::{self, Dialect};
use crate::parser::rust::{LOCAL_BINDING_SENTINEL, strip_generic_args};
use crate::parser::{
    ExtractedImport, ExtractedRef, ExtractedSymbol, ParseResult, RefContextKind, SymbolKind,
    complexity, structural_hash,
};
use tree_sitter::{Node, TreeCursor};

/// Extensions the C++ adapter owns outright. `.h` and `.c` are shared with
/// the C adapter and routed per workspace (sutra/525), so they are not here.
/// C++20 module units (`cppm`, `ixx`) are deliberately not indexed.
pub(super) const EXTENSIONS: &[&str] = &[
    "cc", "cpp", "cxx", "c++", "hpp", "hh", "hxx", "h++", "ipp", "tpp", "inl",
];

pub fn parse(ctx: &ParseContext) -> Result<ParseResult> {
    c::parse_dialect(ctx, Dialect::Cpp)
}

/// `source` with macros that expand to nothing overwritten by spaces, where
/// tree-sitter-cpp would otherwise read them as names or fail to parse them:
///
/// - Export macros in class heads (`class LEVELDB_EXPORT Slice {`,
///   `class GTEST_API_ [[nodiscard]] Test : Base {`). The whole class reads as
///   a function returning `class LEVELDB_EXPORT` whose body is the member
///   list, and the class and every member vanish (sutra/545). A head
///   qualifies when, after the class key, a run of ALL_CAPS identifiers and
///   `[[...]]` attributes ends in one more identifier (the name) followed by
///   `{`, a base clause `:`, or `final`; everything but the name is a macro.
///   `struct FOO bar;` (a variable of type `struct FOO`) never matches.
/// - Annotation macro calls after a declarator (`void Lock()
///   EXCLUSIVE_LOCK_FUNCTION() {`, `T x_ GUARDED_BY(mu_);`). The macro reads
///   as the declarator, so `Lock` and `x_` vanish and a method named after
///   the macro appears (sutra/548). See [`annotation_macro_span`].
/// - Object-like macros leading a declaration (`APICALL SP<T> N::f() {`,
///   `APICALL EXPORT std::string F() {`). The macro reads as the return type
///   and the real return type as part of the declarator's qualifier, so
///   `N::f` is extracted as `SP::N::f` (sutra/553). See
///   [`leading_macro_spans`].
/// - Macro calls at a declaration start with a bare operator argument
///   (`GTEST_IMPL_CMP_HELPER_(LT, <)`), whose unclosed `<` can turn a whole
///   namespace into one ERROR (sutra/555). See
///   [`operator_argument_macro_span`].
///
/// Blanking is length-preserving and ASCII-only, so the tree parsed from the
/// result has the same byte offsets as the original, which keeps serving node
/// text.
pub(super) fn blank_macros(source: &str) -> Cow<'_, str> {
    let bytes = source.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    // End of the last operator-argument macro call blanked, which ends a
    // declaration although the original bytes there read `)`.
    let mut call_end = None;
    let mut i = 0;
    while i < bytes.len() {
        if !is_ident_start(bytes[i]) || (i > 0 && is_ident_byte(bytes[i - 1])) {
            i += 1;
            continue;
        }
        let end = ident_end(bytes, i);
        let word = &bytes[i..end];
        if matches!(word, b"class" | b"struct" | b"union") {
            macro_spans_after_class_key(bytes, end, &mut spans);
        } else if is_macro_name(word)
            && let Some(span) = operator_argument_macro_span(bytes, i, end, call_end)
        {
            call_end = Some(span.1);
            spans.push(span);
            i = span.1;
            continue;
        } else if is_macro_name(word)
            && let Some(span) = annotation_macro_span(bytes, i, end, spans.last().copied())
        {
            spans.push(span);
            i = span.1;
            continue;
        } else if is_macro_name(word)
            && let Some(macros) = leading_macro_spans(bytes, i, call_end)
        {
            i = macros
                .last()
                .expect("invariant: the run starts with a macro")
                .1;
            spans.extend(macros);
            continue;
        }
        i = end;
    }
    if spans.is_empty() {
        return Cow::Borrowed(source);
    }
    let mut out = bytes.to_vec();
    for (start, end) in spans {
        out[start..end].fill(b' ');
    }
    Cow::Owned(String::from_utf8(out).expect("invariant: only ASCII bytes were overwritten"))
}

/// Push the macro spans of the class head whose key ends at `pos`, if the
/// head has the `KEY MACRO... Name {|:|final` shape.
fn macro_spans_after_class_key(bytes: &[u8], mut pos: usize, spans: &mut Vec<(usize, usize)>) {
    let mut idents: Vec<(usize, usize)> = Vec::new();
    loop {
        pos = skip_ws(bytes, pos);
        if bytes[pos..].starts_with(b"[[") {
            let Some(close) = find(bytes, pos + 2, b"]]") else {
                return;
            };
            pos = close + 2;
        } else if pos < bytes.len() && is_ident_start(bytes[pos]) {
            let end = ident_end(bytes, pos);
            idents.push((pos, end));
            pos = end;
        } else {
            break;
        }
    }
    // `final` was collected as an identifier; the name is the one before it.
    if idents
        .last()
        .is_some_and(|&(s, e)| &bytes[s..e] == b"final")
    {
        idents.pop();
    }
    let Some((_name, macros)) = idents.split_last() else {
        return;
    };
    let rest = &bytes[pos..];
    let opens_body = rest.starts_with(b"{") || (rest.starts_with(b":") && !rest.starts_with(b"::"));
    if macros.is_empty() || !opens_body || !macros.iter().all(|&(s, e)| is_macro_name(&bytes[s..e]))
    {
        return;
    }
    // Attributes between macros stay: tree-sitter parses `class [[x]] Name`.
    spans.extend_from_slice(macros);
}

/// The span of `MACRO(args)` named at `name_start..name_end` when it trails a
/// declarator and is followed by what a declarator is followed by (`{ ; = , :`,
/// a trailing specifier, or another such macro).
///
/// The declarator is either a parameter list whose `(` follows a non-macro
/// name (`void Lock() const X()`, not `if (c) X(y);` and not `TEST(a, b)
/// X(y)`, unless `previous` is the annotation macro just before), or a name
/// with a type before it (`VersionSet* const versions_ X(m)`, `T a_[N]
/// X(m)`). A lone `Status OK(x)` or `const int MAX(3)` is a declaration whose
/// declarator *is* the caps name, so the type must be distinct from the
/// name and not a builtin.
fn annotation_macro_span(
    bytes: &[u8],
    name_start: usize,
    name_end: usize,
    previous: Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    let open = skip_ws(bytes, name_end);
    // `f P((int, char*))` is a K&R prototype wrapper: the macro's argument is
    // the parameter list, so blanking it would leave a variable.
    if bytes.get(open) != Some(&b'(')
        || bytes.get(skip_ws(bytes, open + 1)) == Some(&b'(')
        || in_directive_line(bytes, name_start)
    {
        return None;
    }
    let end = matching_close(bytes, open, b')', b"")? + 1;
    (trails_declarator(bytes, name_start, previous) && opens_declarator_tail(bytes, end))
        .then_some((name_start, end))
}

/// The spans of the run of ALL_CAPS identifiers starting at `start` when it
/// opens a declaration and a complete `type declarator` follows it, so the
/// run can only be macros: `APICALL bool f(int)`, `APICALL EXPORT std::string
/// F()`. `[[...]]` attributes may sit among them (`APICALL [[deprecated]] T
/// f()`) and are kept, since tree-sitter parses them.
///
/// A caps word followed by `<` or `::` is a type (`SP<T>`, `NS::T`), and a
/// caps run with only a declarator after it (`HANDLE f()`, `DWORD WINAPI
/// f()`) or only a type (`FOO x = y;`) is left alone, since one of its words
/// is the type. That leaves `APICALL T f()` with a caps return type broken:
/// it has the shape of `DWORD WINAPI f()`, where blanking the first word
/// would make the calling convention the return type.
fn leading_macro_spans(
    bytes: &[u8],
    start: usize,
    call_end: Option<usize>,
) -> Option<Vec<(usize, usize)>> {
    if in_directive_line(bytes, start) || !opens_declaration(bytes, start, call_end) {
        return None;
    }
    let mut macros = Vec::new();
    let mut pos = start;
    loop {
        if bytes[pos..].starts_with(b"[[") {
            pos = skip_ws(bytes, find(bytes, pos + 2, b"]]")? + 2);
            continue;
        }
        if pos >= bytes.len() || !is_ident_start(bytes[pos]) {
            break;
        }
        let e = ident_end(bytes, pos);
        if !is_macro_name(&bytes[pos..e]) || names_type(bytes, e) {
            break;
        }
        macros.push((pos, e));
        pos = skip_ws(bytes, e);
    }
    let after = qualified_name_end(bytes, type_name_start(bytes, pos))
        .and_then(|e| qualified_name_end(bytes, skip_type_suffix(bytes, e)))?;
    (!macros.is_empty() && matches!(bytes.get(after), Some(b'(' | b';' | b'=' | b'[' | b',')))
        .then_some(macros)
}

/// The span of the macro call `NAME(...)` whose name runs from `start` to
/// `end`, when it opens a declaration and one of its arguments is a bare
/// operator (`GTEST_IMPL_CMP_HELPER_(LT, <)`). No such call parses, and a `<`
/// argument opens a template argument list that never closes; how far the
/// resulting error spreads depends on the code around it, and in googletest
/// `gtest.h` it took the whole enclosing namespace (sutra/555).
fn operator_argument_macro_span(
    bytes: &[u8],
    start: usize,
    end: usize,
    call_end: Option<usize>,
) -> Option<(usize, usize)> {
    let open = skip_ws(bytes, end);
    if bytes.get(open) != Some(&b'(')
        || in_directive_line(bytes, start)
        || !opens_declaration(bytes, start, call_end)
    {
        return None;
    }
    let close = matching_close(bytes, open, b')', b"")?;
    bytes[open + 1..close]
        .split(|&b| b == b',')
        .any(is_bare_operator)
        .then_some((start, close + 1))
}

/// Whether a macro argument is only operator punctuation (`<`, `!=`).
fn is_bare_operator(arg: &[u8]) -> bool {
    let arg = arg.trim_ascii();
    !arg.is_empty() && arg.iter().all(|b| b"<>=!+-*/%&|^~".contains(b))
}

/// Whether the token before `pos` ends a declaration or opens a scope, so a
/// declaration may start at `pos`: file start, `;`, braces, `[[...]]`, or an
/// access label's `:`, or the end of a blanked macro call (`call_end`).
fn opens_declaration(bytes: &[u8], pos: usize, call_end: Option<usize>) -> bool {
    let Some(p) = prev_code_byte(bytes, pos) else {
        return true;
    };
    if call_end == Some(p + 1) {
        return true;
    }
    match bytes[p] {
        b';' | b'{' | b'}' => true,
        b']' => p > 0 && bytes[p - 1] == b']',
        b':' => p == 0 || bytes[p - 1] != b':',
        _ => false,
    }
}

/// Whether the identifier ending at `end` is followed by `<` or `::`, making
/// it a type or scope name rather than an object-like macro.
fn names_type(bytes: &[u8], end: usize) -> bool {
    let p = skip_ws(bytes, end);
    bytes.get(p) == Some(&b'<') || bytes[p..].starts_with(b"::")
}

/// Position past the declaration specifiers (`static const`) at `pos`.
fn type_name_start(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && is_ident_start(bytes[pos]) {
        let e = ident_end(bytes, pos);
        if !DECL_SPECIFIERS.contains(&&bytes[pos..e]) {
            break;
        }
        pos = skip_ws(bytes, e);
    }
    pos
}

/// End (past trailing whitespace) of a possibly qualified, possibly
/// templated name at `pos` (`std::string`, `SP<HOOK_CALLBACK_FN>`,
/// `::a::B<int>::f`), or `None` when `pos` does not start one. Keywords,
/// specifiers, and builtin types are not names, and a builtin type is read
/// as a whole (`unsigned long`).
fn qualified_name_end(bytes: &[u8], mut pos: usize) -> Option<usize> {
    if bytes[pos..].starts_with(b"::") {
        pos = skip_ws(bytes, pos + 2);
    }
    let first = ident_end(bytes, pos);
    if first > pos && BUILTIN_TYPES.contains(&&bytes[pos..first]) {
        while pos < bytes.len() && is_ident_start(bytes[pos]) {
            let e = ident_end(bytes, pos);
            if !BUILTIN_TYPES.contains(&&bytes[pos..e]) {
                break;
            }
            pos = skip_ws(bytes, e);
        }
        return Some(pos);
    }
    loop {
        if pos >= bytes.len() || !is_ident_start(bytes[pos]) {
            return None;
        }
        let e = ident_end(bytes, pos);
        let word = &bytes[pos..e];
        if STATEMENT_KEYWORDS.contains(&word)
            || DECL_SPECIFIERS.contains(&word)
            || BUILTIN_TYPES.contains(&word)
        {
            return None;
        }
        pos = skip_ws(bytes, e);
        if bytes.get(pos) == Some(&b'<') {
            pos = skip_ws(bytes, matching_close(bytes, pos, b'>', b";{}")? + 1);
        }
        if !bytes[pos..].starts_with(b"::") {
            return Some(pos);
        }
        pos = skip_ws(bytes, pos + 2);
    }
}

/// Position past the cv-qualifiers, `*`, and `&` after a type.
fn skip_type_suffix(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        match bytes.get(pos) {
            Some(b'*' | b'&') => pos = skip_ws(bytes, pos + 1),
            Some(&b) if is_ident_start(b) => {
                let e = ident_end(bytes, pos);
                if !matches!(&bytes[pos..e], b"const" | b"volatile") {
                    return pos;
                }
                pos = skip_ws(bytes, e);
            }
            _ => return pos,
        }
    }
}

/// Specifiers that may sit between a parameter list and an annotation macro.
const FUNCTION_QUALIFIERS: &[&[u8]] = &[b"const", b"volatile", b"override", b"final", b"noexcept"];

/// Specifiers that may sit between a declaration's type and its name.
const DECL_SPECIFIERS: &[&[u8]] = &[
    b"const",
    b"volatile",
    b"static",
    b"extern",
    b"mutable",
    b"inline",
    b"constexpr",
    b"constinit",
    b"thread_local",
    b"register",
    b"typedef",
    b"friend",
    b"virtual",
    b"explicit",
];

/// Keywords that open a statement or expression, so they are never a
/// declarator name nor the type before one.
const STATEMENT_KEYWORDS: &[&[u8]] = &[
    b"return",
    b"case",
    b"default",
    b"goto",
    b"throw",
    b"new",
    b"delete",
    b"else",
    b"do",
    b"co_return",
    b"co_yield",
    b"co_await",
    b"sizeof",
    b"alignof",
    b"typeid",
    b"operator",
    b"using",
    b"namespace",
    b"class",
    b"struct",
    b"union",
    b"enum",
    b"template",
    b"typename",
    b"this",
    b"true",
    b"false",
    b"nullptr",
];

/// Builtin type keywords: a type before a declarator, never the declarator.
const BUILTIN_TYPES: &[&[u8]] = &[
    b"void",
    b"bool",
    b"char",
    b"wchar_t",
    b"char8_t",
    b"char16_t",
    b"char32_t",
    b"short",
    b"int",
    b"long",
    b"float",
    b"double",
    b"signed",
    b"unsigned",
    b"auto",
];

/// Names before a `(` whose parenthesized group is not a parameter list.
const NOT_FUNCTION_NAME: &[&[u8]] = &[
    b"if",
    b"while",
    b"for",
    b"switch",
    b"catch",
    b"constexpr",
    b"return",
    b"sizeof",
    b"alignof",
    b"alignas",
    b"decltype",
    b"typeid",
    b"static_assert",
    b"foreach",
    b"throw",
    b"co_await",
    b"delete",
    b"new",
    b"defined",
];

fn trails_declarator(bytes: &[u8], mut pos: usize, previous: Option<(usize, usize)>) -> bool {
    let mut qualified = false;
    loop {
        let Some(p) = prev_code_byte(bytes, pos) else {
            return false;
        };
        match bytes[p] {
            b')' => return follows_parameter_list(bytes, p, previous),
            b'&' => {
                qualified = true;
                pos = p;
            }
            b']' if !qualified && p > 0 && bytes[p - 1] != b']' => {
                return matching_open(bytes, p, b'[', b']')
                    .and_then(|open| prev_code_byte(bytes, open))
                    .is_some_and(|q| {
                        ident_before(bytes, q + 1).is_some_and(|s| declarator_name(bytes, s, q + 1))
                    });
            }
            b if is_ident_byte(b) => {
                let Some(s) = ident_before(bytes, p + 1) else {
                    return false;
                };
                if FUNCTION_QUALIFIERS.contains(&&bytes[s..=p]) {
                    qualified = true;
                    pos = s;
                } else {
                    return !qualified && declarator_name(bytes, s, p + 1);
                }
            }
            _ => return false,
        }
    }
}

/// Whether the `)` at `close` ends a parameter list: its `(` follows a
/// function name, or the annotation macro `previous` (a chain).
fn follows_parameter_list(bytes: &[u8], close: usize, previous: Option<(usize, usize)>) -> bool {
    let Some(name_end) = matching_open(bytes, close, b'(', b')')
        .and_then(|open| prev_code_byte(bytes, open))
        .map(|q| q + 1)
    else {
        return false;
    };
    let Some(s) = ident_before(bytes, name_end) else {
        return false;
    };
    let name = &bytes[s..name_end];
    if is_macro_name(name) {
        return previous == Some((s, close + 1));
    }
    !NOT_FUNCTION_NAME.contains(&name)
}

/// Whether `bytes[start..end]` is a declarator name with a type before it,
/// past specifiers and `*`/`&`.
fn declarator_name(bytes: &[u8], start: usize, end: usize) -> bool {
    let name = &bytes[start..end];
    if is_macro_name(name)
        || STATEMENT_KEYWORDS.contains(&name)
        || BUILTIN_TYPES.contains(&name)
        || DECL_SPECIFIERS.contains(&name)
    {
        return false;
    }
    let mut pos = start;
    loop {
        let Some(p) = prev_code_byte(bytes, pos) else {
            return false;
        };
        match bytes[p] {
            b'*' | b'&' => pos = p,
            b'>' => return p == 0 || bytes[p - 1] != b'-',
            b if is_ident_byte(b) => {
                let Some(s) = ident_before(bytes, p + 1) else {
                    return false;
                };
                let ty = &bytes[s..=p];
                if DECL_SPECIFIERS.contains(&ty) {
                    pos = s;
                } else {
                    return !STATEMENT_KEYWORDS.contains(&ty);
                }
            }
            _ => return false,
        }
    }
}

/// Whether what follows an annotation macro ending at `end` can follow a
/// declarator.
fn opens_declarator_tail(bytes: &[u8], end: usize) -> bool {
    let p = skip_ws(bytes, end);
    match bytes.get(p) {
        Some(b'{' | b';' | b'=' | b',') => true,
        Some(b':') => bytes.get(p + 1) != Some(&b':'),
        Some(&b) if is_ident_start(b) => {
            let e = ident_end(bytes, p);
            let word = &bytes[p..e];
            matches!(
                word,
                b"const" | b"volatile" | b"override" | b"final" | b"noexcept" | b"try"
            ) || (is_macro_name(word) && bytes.get(skip_ws(bytes, e)) == Some(&b'('))
        }
        _ => false,
    }
}

/// Whether `pos` is on a preprocessor directive line (`#define F(x) x G(y)`),
/// counting `\\`-continued lines as part of the directive.
fn in_directive_line(bytes: &[u8], pos: usize) -> bool {
    let mut start = line_start(bytes, pos);
    while start > 0 {
        let prev = line_start(bytes, start - 1);
        if !c::continues(bytes, prev, start - 1) {
            break;
        }
        start = prev;
    }
    let first = c::skip_blanks(bytes, start, pos);
    first < pos && bytes[first] == b'#'
}

fn line_start(bytes: &[u8], pos: usize) -> usize {
    bytes[..pos]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |n| n + 1)
}

/// Index of the last byte before `pos` that is neither whitespace nor in a
/// comment or directive line, so `#define SP CSharedPointer` and `// their
/// own inverse` are not read as a type and a name. A `//` inside a string
/// literal also cuts the line there, which only ever rejects a candidate.
fn prev_code_byte(bytes: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let p = bytes[..pos]
            .iter()
            .rposition(|b| !b.is_ascii_whitespace())?;
        if p > 0 && &bytes[p - 1..=p] == b"*/" {
            pos = bytes[..p - 1].windows(2).rposition(|w| w == b"/*")?;
            continue;
        }
        let line_start = line_start(bytes, p);
        if in_directive_line(bytes, p + 1) {
            pos = line_start;
            continue;
        }
        match bytes[line_start..=p].windows(2).position(|w| w == b"//") {
            Some(c) => pos = line_start + c,
            None => return Some(p),
        }
    }
}

/// Start of the identifier ending at `end`, if the bytes before `end` form
/// one.
fn ident_before(bytes: &[u8], end: usize) -> Option<usize> {
    let start = end
        - bytes[..end]
            .iter()
            .rev()
            .take_while(|&&b| is_ident_byte(b))
            .count();
    (start < end && is_ident_start(bytes[start])).then_some(start)
}

/// Index of the `close` byte matching the opening byte at `open` (`(` or a
/// template's `<`), or `None` if a byte in `stops` comes first.
fn matching_close(bytes: &[u8], open: usize, close: u8, stops: &[u8]) -> Option<usize> {
    let opener = bytes[open];
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        if b == opener {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        } else if stops.contains(&b) {
            return None;
        }
    }
    None
}

/// Index of the `open` byte matching the `close` byte at `at`.
fn matching_open(bytes: &[u8], at: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0usize;
    for i in (0..=at).rev() {
        if bytes[i] == close {
            depth += 1;
        } else if bytes[i] == open {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn ident_end(bytes: &[u8], start: usize) -> usize {
    start
        + bytes[start..]
            .iter()
            .take_while(|&&b| is_ident_byte(b))
            .count()
}

fn skip_ws(bytes: &[u8], start: usize) -> usize {
    start
        + bytes[start..]
            .iter()
            .take_while(|b| b.is_ascii_whitespace())
            .count()
}

fn find(bytes: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    bytes[start..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| start + p)
}

/// An ALL_CAPS identifier with at least one letter: `LEVELDB_EXPORT`,
/// `GTEST_API_`, not `_` or `Slice`.
fn is_macro_name(ident: &[u8]) -> bool {
    ident.iter().any(u8::is_ascii_uppercase)
        && ident
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether `path` is C++ test code: gtest's `*_test.cc` / `*_unittest.cc`
/// naming (any C++ extension, plus `.c` for a cpp-only workspace), the shared
/// `test_*` prefix, and `test/`/`tests/` directories, plus LLVM-style
/// `unittests/`.
pub fn is_test_path(path: &str) -> bool {
    c::is_test_path_for(path, Dialect::Cpp) || path_has_dir_segment(path, "unittests")
}

/// Line ranges of test-macro bodies ([`test_macro`]), so pattern rules skip
/// tests that share a file with production code.
pub fn test_line_ranges(ctx: &ParseContext) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    collect_test_ranges(ctx.tree.root_node(), ctx.source, &mut ranges);
    ranges
}

fn collect_test_ranges(node: Node, src: &[u8], out: &mut Vec<(u32, u32)>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match test_macro(child, src) {
            Some(test) => out.push((
                (test.head.start_position().row + 1) as u32,
                (test.body.end_position().row + 1) as u32,
            )),
            None => collect_test_ranges(child, src, out),
        }
    }
}

/// The C++ half of [`Dialect`]'s test-suffix check, on a lowercased file name.
pub(super) fn has_test_suffix(lower_file_name: &str) -> bool {
    let Some((stem, ext)) = lower_file_name.rsplit_once('.') else {
        return false;
    };
    (stem.ends_with("_test") || stem.ends_with("_unittest"))
        && (ext == "c" || EXTENSIONS.contains(&ext))
}

// ---------------------------------------------------------------------------
// Scoped symbol extraction
// ---------------------------------------------------------------------------
//
// Every extractor names its symbols relative to its own scope (`Foo::bar`
// inside class `Foo`), and each enclosing namespace or class prefixes its
// children with its own name on the way out. A nested symbol therefore ends
// up `ns::Outer::Inner::member` without a name-context stack threaded through
// the C extractors.

/// Top-level symbols of a C++ translation unit.
pub(super) fn collect_symbols(root: Node, src: &[u8], file_path: &str) -> Vec<ExtractedSymbol> {
    let mut symbols = Vec::new();
    collect_children(root, src, file_path, &mut symbols);
    adopt_out_of_line(&mut symbols);
    symbols
}

fn collect_children(node: Node, src: &[u8], file_path: &str, out: &mut Vec<ExtractedSymbol>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_node(child, src, file_path, out);
    }
}

/// One namespace-scope node. Anything without C++-specific handling goes to
/// the shared C dispatcher.
fn collect_node(node: Node, src: &[u8], file_path: &str, out: &mut Vec<ExtractedSymbol>) {
    if let Some(test) = test_macro(node, src) {
        out.push(extract_test(&test, src, file_path));
        return;
    }
    match node.kind() {
        "namespace_definition" => collect_namespace(node, src, file_path, out),
        "alias_declaration" => out.extend(extract_named_decl(node, src, SymbolKind::TypeAlias)),
        // A concept names requirements a type satisfies, the role a trait
        // bound plays; it is not a type, so TypeAlias would misdescribe it.
        "concept_definition" => out.extend(extract_named_decl(node, src, SymbolKind::Trait)),
        "function_definition" => collect_function(node, src, file_path, out),
        "declaration" => {
            c::collect_symbol(node, src, file_path, Dialect::Cpp, out);
            collect_prototypes(node, src, file_path, out);
        }
        "template_declaration" => collect_template(node, src, out, |inner, out| {
            collect_node(inner, src, file_path, out)
        }),
        // `extern "C" { ... }` and `extern "C" int f();` add no scope.
        "linkage_specification" => {
            let start = out.len();
            if let Some(body) = node.child_by_field_name("body") {
                if body.kind() == "declaration_list" {
                    collect_children(body, src, file_path, out);
                } else {
                    collect_node(body, src, file_path, out);
                }
            }
            if node
                .child_by_field_name("value")
                .is_some_and(|v| node_text(v, src) == "\"C\"")
            {
                out[start..].iter_mut().for_each(mark_ffi_entry);
            }
        }
        // Include guards wrap whole headers; conditional blocks add no scope.
        kind if c::is_preproc_block(kind) => collect_children(node, src, file_path, out),
        _ => c::collect_symbol(node, src, file_path, Dialect::Cpp, out),
    }
}

/// A namespace-scope function definition. A plain `f()` stays on the shared
/// C path; a qualified (`Foo::bar`), operator or specialized (`f<int>`) name
/// needs C++ naming, and a qualified one is an out-of-line member definition.
fn collect_function(node: Node, src: &[u8], file_path: &str, out: &mut Vec<ExtractedSymbol>) {
    let declarator = node.child_by_field_name("declarator");
    match declarator.zip(declarator.and_then(|d| callable_name(d, src))) {
        Some((declarator, name)) if !name.is_plain() => {
            out.push(extract_callable(
                node, declarator, name, src, file_path, false,
            ));
        }
        _ => c::collect_symbol(node, src, file_path, Dialect::Cpp, out),
    }
}

/// The function prototypes of a namespace-scope declaration, as
/// `declaration_only` symbols the way in-class declarations are, so an
/// out-of-line definition in another file pairs with its header prototype by
/// name (sutra/552). The C path skips them: in C a prototype would be a
/// second symbol for every function with nothing to pair it with.
fn collect_prototypes(node: Node, src: &[u8], file_path: &str, out: &mut Vec<ExtractedSymbol>) {
    for declarator in c::field_children(node, "declarator") {
        if !is_function_like(declarator) {
            continue;
        }
        if let Some(name) = callable_name(declarator, src) {
            out.push(extract_callable(
                node, declarator, name, src, file_path, false,
            ));
        }
    }
}

/// A C-linkage function is callable from outside C++. A `static` one keeps
/// internal linkage despite the block, so it is not an entry point.
fn mark_ffi_entry(sym: &mut ExtractedSymbol) {
    if sym.kind == SymbolKind::Function && sym.visibility.as_deref() != Some("private") {
        sym.flags |= c::FLAG_FFI_ENTRY;
    }
}

/// Test-registration macros whose use reads as a function definition
/// (sutra/525 § Test macros): gtest, Catch2, doctest. Catch2's `SECTION` and
/// doctest's `SUBCASE` live inside a test body and are not symbols.
const TEST_MACROS: &[&str] = &[
    "TEST",
    "TEST_F",
    "TEST_P",
    "TYPED_TEST",
    "TYPED_TEST_P",
    "TEST_CASE",
    "TEST_CASE_METHOD",
    "TEST_CASE_FIXTURE",
    "SCENARIO",
];

/// One test-macro use at namespace scope.
struct TestMacro<'t> {
    /// Where the symbol starts: the `function_definition`, or the
    /// `expression_statement` holding the macro call when the body parsed as
    /// its own sibling.
    head: Node<'t>,
    /// The macro call itself — `TEST(Suite, Name)` — which is the signature.
    call: Node<'t>,
    body: Node<'t>,
    /// The macro arguments joined with `.`, string quotes and Catch2 tags
    /// dropped: `Suite.Name`, `does x`, `Fixture.does y`.
    name: String,
}

/// Recognize a test macro in either of its parse shapes. Identifier
/// arguments (`TEST(Suite, Name) {`) parse as a `function_definition` with
/// the arguments as parameter types and possibly no return type. A string
/// argument (`TEST_CASE("does x") {`) can't be a parameter, so it parses as
/// a call statement missing its `;`, followed by a bare compound statement.
fn test_macro<'t>(node: Node<'t>, src: &[u8]) -> Option<TestMacro<'t>> {
    let (call, macro_name, args, body) = match node.kind() {
        "function_definition" => {
            let declarator = node.child_by_field_name("declarator")?;
            if declarator.kind() != "function_declarator" {
                return None;
            }
            (
                declarator,
                declarator.child_by_field_name("declarator")?,
                declarator.child_by_field_name("parameters")?,
                node.child_by_field_name("body")?,
            )
        }
        "expression_statement" => {
            let call = node
                .named_child(0)
                .filter(|n| n.kind() == "call_expression")?;
            let mut cursor = node.walk();
            if !node.children(&mut cursor).any(|n| n.is_missing()) {
                return None;
            }
            let mut body = node.next_sibling();
            while let Some(n) = body.filter(|n| n.kind() == "comment") {
                body = n.next_sibling();
            }
            (
                call,
                call.child_by_field_name("function")?,
                call.child_by_field_name("arguments")?,
                body.filter(|n| n.kind() == "compound_statement")?,
            )
        }
        _ => return None,
    };
    if macro_name.kind() != "identifier" || !TEST_MACROS.contains(&node_text(macro_name, src)) {
        return None;
    }
    let mut cursor = args.walk();
    let parts: Vec<&str> = args
        .named_children(&mut cursor)
        .filter(|a| a.kind() != "comment")
        .map(|a| {
            let text = node_text(a, src).trim();
            text.strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .unwrap_or(text)
        })
        .filter(|a| !a.starts_with('['))
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(TestMacro {
        head: node,
        call,
        body,
        name: parts.join("."),
    })
}

/// A test macro as a `FLAG_TEST` function. Named with `.`, not `::`, so the
/// suite doesn't read as a class qualifier to name resolution.
fn extract_test(test: &TestMacro, src: &[u8], file_path: &str) -> ExtractedSymbol {
    let mut sym = base_symbol(test.body, src, None, &test.name, SymbolKind::Function);
    sym.start_line = test.head.start_position().row + 1;
    sym.start_col = test.head.start_position().column;
    let signature = node_text(test.call, src).trim().to_string();
    set_signature(&mut sym, Some(signature));
    sym.docstring = c::extract_docstring(test.head, src);
    sym.flags = c::FLAG_TEST | c::extract_flags(file_path, &test.name, test.head, Dialect::Cpp);
    sym.visibility = Some("pub".to_string());
    score_body(&mut sym, test.body, src);
    sym
}

/// `template<...> X` → the symbols `X` declares, spanning the template header
/// and carrying its parameter list, the way Python's `decorated_definition`
/// wraps a def. `collect_inner` is the scope's own collector, so a member
/// template goes through the member rules and a namespace one through the
/// namespace rules.
fn collect_template<'t>(
    node: Node<'t>,
    src: &[u8],
    out: &mut Vec<ExtractedSymbol>,
    collect_inner: impl Fn(Node<'t>, &mut Vec<ExtractedSymbol>),
) {
    let Some(params) = node.child_by_field_name("parameters") else {
        return;
    };
    let mut cursor = node.walk();
    let Some(inner) = node
        .named_children(&mut cursor)
        .filter(|n| {
            !matches!(
                n.kind(),
                "template_parameter_list" | "requires_clause" | "comment"
            )
        })
        .last()
    else {
        return;
    };
    let start = out.len();
    collect_inner(inner, out);
    let params = normalize_ws(node_text(params, src));
    for sym in &mut out[start..] {
        apply_template(sym, node, &params, src);
    }
}

/// Mark `sym` as declared by template `node`. Nested headers
/// (`template<class T> template<class U>`) apply innermost first, so each
/// outer list is prepended.
fn apply_template(sym: &mut ExtractedSymbol, node: Node, params: &str, src: &[u8]) {
    sym.start_line = node.start_position().row + 1;
    sym.start_col = node.start_position().column;
    if sym.docstring.is_none() {
        sym.docstring = c::extract_docstring(node, src);
    }
    let mut class_key = None;
    update_attrs(sym, |attrs| {
        let joined = match attrs.get("template_params").and_then(|v| v.as_str()) {
            Some(inner) => format!("{params} {inner}"),
            None => params.to_string(),
        };
        attrs.insert("template_params".into(), joined.into());
        class_key = attrs
            .get("class_key")
            .and_then(|v| v.as_str())
            .map(str::to_string);
    });
    let signature = match (sym.signature.as_deref(), class_key) {
        (Some(sig), _) => Some(format!("template{params} {sig}")),
        (None, Some(key)) => Some(format!("template{params} {key} {}", sym.short_name)),
        (None, None) => None,
    };
    if signature.is_some() {
        set_signature(sym, signature);
    }
}

/// Attach each out-of-line member definition to its class when that class is
/// defined in the same file, so `parent_symbol_id` links it like an in-class
/// member, and give it the access of its in-class declaration. A definition
/// whose class lives in a header stays where it was written, `pub`.
fn adopt_out_of_line(symbols: &mut Vec<ExtractedSymbol>) {
    let mut paths = Vec::new();
    find_adoptable(symbols, symbols, &[], &mut paths);
    // Removing in reverse document order keeps every remaining path valid.
    paths.sort_unstable_by(|a, b| b.cmp(a));
    let mut defs: Vec<ExtractedSymbol> = paths.iter().map(|p| remove_at(symbols, p)).collect();
    defs.reverse();
    for mut def in defs {
        let class = member_scope(&def)
            .and_then(|scope| find_class_mut(symbols, scope))
            .expect(
                "invariant: find_adoptable only selects definitions whose class is in this file",
            );
        let declared_access = class
            .children
            .iter()
            .find(|m| m.kind == SymbolKind::Method && m.short_name == def.short_name)
            .and_then(member_access);
        if let Some(access) = declared_access {
            set_access(&mut def, access);
        }
        class.children.push(def);
    }
}

/// Paths (child indices from the root) of namespace-level Methods — the
/// out-of-line definitions — whose class is defined somewhere in `root`.
/// Class bodies are not searched: a Method there is already a member.
fn find_adoptable(
    root: &[ExtractedSymbol],
    level: &[ExtractedSymbol],
    path: &[usize],
    out: &mut Vec<Vec<usize>>,
) {
    for (i, sym) in level.iter().enumerate() {
        let here: Vec<usize> = path.iter().copied().chain([i]).collect();
        match sym.kind {
            SymbolKind::Method => {
                if member_scope(sym).is_some_and(|scope| find_class(root, scope).is_some()) {
                    out.push(here);
                }
            }
            SymbolKind::Struct => {}
            _ => find_adoptable(root, &sym.children, &here, out),
        }
    }
}

fn remove_at(symbols: &mut Vec<ExtractedSymbol>, path: &[usize]) -> ExtractedSymbol {
    let (&i, rest) = path
        .split_first()
        .expect("invariant: find_adoptable never records an empty path");
    if rest.is_empty() {
        symbols.remove(i)
    } else {
        remove_at(&mut symbols[i].children, rest)
    }
}

/// `ns::Foo` for `ns::Foo::bar`.
fn member_scope(sym: &ExtractedSymbol) -> Option<&str> {
    scope_of(&sym.qualified_name, &sym.short_name)
}

/// The scope a symbol is qualified by: `ns::Foo` for `ns::Foo::bar`, `None`
/// when it has none.
pub(crate) fn scope_of<'q>(qualified_name: &'q str, short_name: &str) -> Option<&'q str> {
    qualified_name.strip_suffix(short_name)?.strip_suffix("::")
}

fn find_class<'s>(symbols: &'s [ExtractedSymbol], qualified: &str) -> Option<&'s ExtractedSymbol> {
    symbols.iter().find_map(|s| {
        if s.kind == SymbolKind::Struct && s.qualified_name == qualified {
            Some(s)
        } else {
            find_class(&s.children, qualified)
        }
    })
}

fn find_class_mut<'s>(
    symbols: &'s mut [ExtractedSymbol],
    qualified: &str,
) -> Option<&'s mut ExtractedSymbol> {
    symbols.iter_mut().find_map(|s| {
        if s.kind == SymbolKind::Struct && s.qualified_name == qualified {
            Some(s)
        } else {
            find_class_mut(&mut s.children, qualified)
        }
    })
}

/// `namespace a { }` → Module `a`; `namespace a::b { }` → one Module `a::b`.
/// A reopened namespace is another Module with the same qualified name. An
/// anonymous namespace emits no symbol: its members join the enclosing scope
/// as private, since nothing outside the translation unit can name them.
fn collect_namespace(node: Node, src: &[u8], file_path: &str, out: &mut Vec<ExtractedSymbol>) {
    let mut children = Vec::new();
    if let Some(body) = node.child_by_field_name("body") {
        collect_children(body, src, file_path, &mut children);
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        for child in &mut children {
            make_private(child);
        }
        out.append(&mut children);
        return;
    };
    let qualified = node_text(name_node, src)
        .split_whitespace()
        .collect::<String>();
    for child in &mut children {
        prefix_qualified(child, &qualified);
    }
    let mut attrs = serde_json::Map::new();
    if node.child(0).is_some_and(|n| n.kind() == "inline") {
        attrs.insert("is_inline".into(), true.into());
    }
    let short_name = qualified.rsplit("::").next().unwrap_or(&qualified);
    let mut sym = base_symbol(node, src, Some(name_node), short_name, SymbolKind::Module);
    sym.qualified_name = qualified;
    sym.docstring = c::extract_docstring(node, src);
    sym.visibility = Some("pub".to_string());
    sym.children = children;
    sym.language_attrs = attrs_json(attrs);
    out.push(sym);
}

/// A bodied `class` / `struct` / `union` → Struct, with its members as
/// children. `language_attrs.class_key` records which keyword declared it.
pub(super) fn extract_class(
    node: Node,
    src: &[u8],
    file_path: &str,
    doc_anchor: Option<Node>,
) -> Option<ExtractedSymbol> {
    let name_node = node.child_by_field_name("name")?;
    // `template<> class Foo<int>` specializes `Foo`: same name, args in attrs.
    let (name, specialization) = match name_node.kind() {
        "template_type" => (
            node_text(name_node.child_by_field_name("name")?, src),
            name_node
                .child_by_field_name("arguments")
                .map(|a| normalize_ws(node_text(a, src))),
        ),
        _ => (node_text(name_node, src), None),
    };
    let class_key = match node.kind() {
        "class_specifier" => "class",
        "union_specifier" => "union",
        _ => "struct",
    };
    let mut members = Vec::new();
    if let Some(body) = node.child_by_field_name("body") {
        let mut access = if class_key == "class" {
            Access::Private
        } else {
            Access::Public
        };
        collect_members(body, src, file_path, &mut access, &mut members);
    }
    for member in &mut members {
        prefix_qualified(member, name);
    }
    let mut attrs = serde_json::Map::new();
    attrs.insert("class_key".into(), class_key.into());
    if let Some(args) = specialization {
        attrs.insert("specialization_args".into(), args.into());
    }

    let mut sym = base_symbol(node, src, Some(name_node), name, SymbolKind::Struct);
    sym.docstring = c::extract_docstring(doc_anchor.unwrap_or(node), src);
    sym.visibility = Some("pub".to_string());
    sym.children = members;
    sym.language_attrs = attrs_json(attrs);
    Some(sym)
}

/// Add enumerators to an enum the C extractor built, as Const children
/// `E::A`. Unscoped enumerators also leak into the enclosing scope, but C++11
/// accepts `E::A` for both forms, so one qualified name covers each.
pub(super) fn with_enumerators(
    mut sym: ExtractedSymbol,
    node: Node,
    src: &[u8],
) -> ExtractedSymbol {
    let scoped = has_token(node, "class") || has_token(node, "struct");
    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for e in body.children(&mut cursor) {
            if e.kind() != "enumerator" {
                continue;
            }
            let Some(name_node) = e.child_by_field_name("name") else {
                continue;
            };
            let name = node_text(name_node, src);
            let mut child = base_symbol(e, src, Some(name_node), name, SymbolKind::Const);
            prefix_qualified(&mut child, &sym.qualified_name);
            child.visibility = Some("pub".to_string());
            child.docstring = c::extract_docstring(e, src);
            sym.children.push(child);
        }
    }
    if scoped {
        let mut attrs = serde_json::Map::new();
        attrs.insert("is_scoped".into(), true.into());
        sym.language_attrs = attrs_json(attrs);
    }
    sym
}

/// The access section a class member falls in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Public,
    Protected,
    Private,
}

impl Access {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "public" => Some(Self::Public),
            "protected" => Some(Self::Protected),
            "private" => Some(Self::Private),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Protected => "protected",
            Self::Private => "private",
        }
    }

    /// sutra's two-valued visibility: only `public` members are API surface.
    fn visibility(self) -> &'static str {
        match self {
            Self::Public => "pub",
            Self::Protected | Self::Private => "private",
        }
    }
}

/// Walk a `field_declaration_list`. `access` carries across `access_specifier`
/// labels and through preprocessor blocks, which add no scope.
fn collect_members(
    body: Node,
    src: &[u8],
    file_path: &str,
    access: &mut Access,
    out: &mut Vec<ExtractedSymbol>,
) {
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        match child.kind() {
            "access_specifier" => {
                if let Some(a) = Access::parse(node_text(child, src)) {
                    *access = a;
                }
            }
            // Members inside set their own access; the block adds no scope.
            kind if c::is_preproc_block(kind) => {
                collect_members(child, src, file_path, access, out);
            }
            _ => {
                let start = out.len();
                collect_member(child, src, file_path, out);
                for sym in &mut out[start..] {
                    set_access(sym, *access);
                }
            }
        }
    }
}

/// The symbols one member-specification node declares, before access is
/// applied.
fn collect_member(child: Node, src: &[u8], file_path: &str, out: &mut Vec<ExtractedSymbol>) {
    match child.kind() {
        "field_declaration" => {
            if let Some(type_node) = child.child_by_field_name("type")
                && type_node.child_by_field_name("body").is_some()
                && let Some(sym) =
                    c::extract_type_specifier(type_node, src, file_path, Dialect::Cpp, Some(child))
            {
                out.push(sym);
            }
            for declarator in c::field_children(child, "declarator") {
                if is_function_like(declarator) {
                    out.extend(extract_member_fn(child, declarator, src, file_path));
                } else {
                    out.extend(extract_data_member(child, declarator, src));
                }
            }
        }
        // Constructor and destructor declarations have no type, so they parse
        // as `declaration` rather than `field_declaration`; so do member
        // function templates.
        "declaration" => {
            for declarator in c::field_children(child, "declarator") {
                if is_function_like(declarator) {
                    out.extend(extract_member_fn(child, declarator, src, file_path));
                }
            }
        }
        "function_definition" => {
            if let Some(declarator) = child.child_by_field_name("declarator") {
                out.extend(extract_member_fn(child, declarator, src, file_path));
            }
        }
        "alias_declaration" => out.extend(extract_named_decl(child, src, SymbolKind::TypeAlias)),
        "type_definition" => c::collect_symbol(child, src, file_path, Dialect::Cpp, out),
        "template_declaration" => collect_template(child, src, out, |inner, out| {
            collect_member(inner, src, file_path, out)
        }),
        _ => {}
    }
}

fn is_function_like(declarator: Node) -> bool {
    declarator.kind() == "operator_cast" || c::find_function_declarator(declarator).is_some()
}

fn extract_member_fn(
    node: Node,
    declarator: Node,
    src: &[u8],
    file_path: &str,
) -> Option<ExtractedSymbol> {
    let name = callable_name(declarator, src)?;
    Some(extract_callable(
        node, declarator, name, src, file_path, true,
    ))
}

/// A function's name as its declarator spells it.
struct CallableName<'a> {
    /// The qualifier written in the declarator — `ns::Foo` in
    /// `void ns::Foo::bar()`, template arguments dropped. Empty unless the
    /// definition is out of line.
    scope: String,
    /// Stable short name: `get`, `~Foo`, `operator==`, `operator bool`.
    name: String,
    /// The node the structural hash masks out.
    name_node: Node<'a>,
    /// Template arguments of an explicit specialization: `<int>` in `f<int>`.
    specialization: Option<String>,
}

impl CallableName<'_> {
    /// An unqualified identifier the C extractor names the same way.
    fn is_plain(&self) -> bool {
        self.scope.is_empty()
            && self.specialization.is_none()
            && matches!(self.name_node.kind(), "identifier" | "field_identifier")
    }
}

fn callable_name<'a>(declarator: Node<'a>, src: &[u8]) -> Option<CallableName<'a>> {
    let mut node = match declarator.kind() {
        // `operator bool()` in a class; `Foo::operator bool()` out of line.
        "operator_cast" | "qualified_identifier" => declarator,
        _ => c::find_function_declarator(declarator)?.child_by_field_name("declarator")?,
    };
    let mut scope = Vec::new();
    while node.kind() == "qualified_identifier" {
        // A leading `::` has no scope.
        if let Some(s) = node.child_by_field_name("scope") {
            scope.push(scope_name(s, src));
        }
        node = node.child_by_field_name("name")?;
    }
    let mut specialization = None;
    let name = match node.kind() {
        "identifier" | "field_identifier" => node_text(node, src).to_string(),
        "destructor_name" => node_text(node, src).split_whitespace().collect(),
        "operator_name" => normalize_operator(node_text(node, src)),
        "operator_cast" => {
            let ty = node.child_by_field_name("type")?;
            format!("operator {}", normalize_ws(node_text(ty, src)))
        }
        "template_function" | "template_method" => {
            specialization = node
                .child_by_field_name("arguments")
                .map(|a| normalize_ws(node_text(a, src)));
            node_text(node.child_by_field_name("name")?, src).to_string()
        }
        _ => return None,
    };
    Some(CallableName {
        scope: scope.join("::"),
        name,
        name_node: node,
        specialization,
    })
}

/// A qualifier segment, without template arguments: `Foo<T>` → `Foo`, so a
/// class template's out-of-line members qualify like its in-class ones.
fn scope_name(scope: Node, src: &[u8]) -> String {
    let named = match scope.kind() {
        "template_type" => scope.child_by_field_name("name").unwrap_or(scope),
        _ => scope,
    };
    normalize_ws(node_text(named, src))
}

/// The function-shaped declarator that carries parameters and trailing
/// qualifiers (`const`, `&`, `noexcept`, `override`).
fn function_declarator_of(declarator: Node) -> Option<Node> {
    match declarator.kind() {
        "operator_cast" => declarator.child_by_field_name("declarator"),
        "qualified_identifier" => declarator
            .child_by_field_name("name")
            .and_then(function_declarator_of),
        _ => c::find_function_declarator(declarator),
    }
}

/// A function: a member declared or defined in-class (`member`), an
/// out-of-line member definition (`Foo::bar`, a Method with `out_of_line`),
/// or a namespace-scope function the C path can't name. A bodiless
/// declaration carries `declaration_only` and no complexity, so it does not
/// show up as a complexity-0 twin of its definition (sutra/525).
fn extract_callable(
    node: Node,
    declarator: Node,
    name: CallableName,
    src: &[u8],
    file_path: &str,
    member: bool,
) -> ExtractedSymbol {
    let body = node.child_by_field_name("body");
    let mut cursor = node.walk();
    let clause = node
        .named_children(&mut cursor)
        .find(|n| matches!(n.kind(), "default_method_clause" | "delete_method_clause"));
    let mut cursor = node.walk();
    let initializers = node
        .children(&mut cursor)
        .find(|n| n.kind() == "field_initializer_list");

    let mut attrs = c::fn_language_attrs(node, src, declarator);
    insert_cpp_fn_attrs(&mut attrs, node, declarator, src);
    if body.is_none() && clause.is_none() {
        attrs.insert("declaration_only".into(), true.into());
    }
    match clause.map(|n| n.kind()) {
        Some("default_method_clause") => {
            attrs.insert("is_defaulted".into(), true.into());
        }
        Some("delete_method_clause") => {
            attrs.insert("is_deleted".into(), true.into());
        }
        _ => {}
    }
    if node.kind() == "field_declaration"
        && node
            .child_by_field_name("default_value")
            .is_some_and(|v| node_text(v, src).trim() == "0")
    {
        attrs.insert("is_pure_virtual".into(), true.into());
    }
    let out_of_line = !member && !name.scope.is_empty();
    if out_of_line {
        attrs.insert("out_of_line".into(), true.into());
    }
    if let Some(args) = name.specialization {
        attrs.insert("specialization_args".into(), args.into());
    }

    // The signature stops before a constructor's member initializers.
    let sig_end = initializers
        .or(body)
        .or(clause)
        .map_or(node.end_byte(), |n| n.start_byte());
    let signature = node_text(node, src)
        .get(..sig_end - node.start_byte())
        .map(|s| s.trim().trim_end_matches(';').trim_end().to_string());

    let kind = if member || out_of_line {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    };
    let mut sym = base_symbol(node, src, Some(name.name_node), &name.name, kind);
    if !name.scope.is_empty() {
        sym.qualified_name = format!("{}::{}", name.scope, name.name);
    }
    set_signature(&mut sym, signature);
    sym.docstring = c::extract_docstring(node, src);
    sym.flags = c::extract_flags(file_path, &sym.short_name, node, Dialect::Cpp);
    // Members get theirs from the access section; an out-of-line definition
    // is `pub` until `adopt_out_of_line` finds its declaration.
    if !member {
        sym.visibility = Some(
            if !out_of_line && c::has_specifier(node, src, "static") {
                "private"
            } else {
                "pub"
            }
            .to_string(),
        );
    }
    match body {
        Some(body) => score_body(&mut sym, body, src),
        // `= default` / `= delete` define the function with no body to score.
        None if clause.is_some() => {
            sym.cyclomatic = Some(1);
            sym.cognitive = Some(0);
        }
        None => {}
    }
    sym.language_attrs = attrs_json(attrs);
    sym
}

/// The C++ function specifiers and qualifiers the C attributes don't cover.
fn insert_cpp_fn_attrs(
    attrs: &mut serde_json::Map<String, serde_json::Value>,
    node: Node,
    declarator: Node,
    src: &[u8],
) {
    let mut set = |key: &str| {
        attrs.insert(key.into(), true.into());
    };
    if has_token(node, "virtual") {
        set("is_virtual");
    }
    if c::has_specifier(node, src, "constexpr") {
        set("is_constexpr");
    }
    if c::has_specifier(node, src, "consteval") {
        set("is_consteval");
    }
    if has_token(node, "explicit_function_specifier") {
        set("is_explicit");
    }
    let mut ref_qualifier = None;
    if let Some(func) = function_declarator_of(declarator) {
        let mut cursor = func.walk();
        for child in func.children(&mut cursor) {
            match (child.kind(), node_text(child, src).trim()) {
                ("virtual_specifier", "override") => set("is_override"),
                ("virtual_specifier", "final") => set("is_final"),
                ("type_qualifier", "const") => set("is_const"),
                ("noexcept", text) if normalize_ws(text) != "noexcept(false)" => set("is_noexcept"),
                ("ref_qualifier", text) => ref_qualifier = Some(text),
                _ => {}
            }
        }
    }
    if let Some(text) = ref_qualifier {
        attrs.insert("ref_qualifier".into(), text.into());
    }
}

/// `operator ==` → `operator==`; `operator new [ ]` → `operator new[]`.
fn normalize_operator(text: &str) -> String {
    let rest = normalize_ws(text.trim_start_matches("operator"));
    let rest = rest
        .replace(" [", "[")
        .replace("[ ", "[")
        .replace(" ]", "]");
    let rest = if rest.starts_with(|ch: char| ch.is_alphabetic()) {
        format!(" {rest}")
    } else {
        rest.replace(' ', "")
    };
    format!("operator{rest}")
}

/// A data member. Instance members are Fields; `static` members belong to the
/// class, so they follow the namespace-scope rule: Const when `const` or
/// `constexpr`, Static otherwise.
fn extract_data_member(node: Node, declarator: Node, src: &[u8]) -> Option<ExtractedSymbol> {
    let name_node = c::find_name_node_in_declarator(declarator)?;
    let name = node_text(name_node, src);
    let is_static = c::has_specifier(node, src, "static");
    let kind = if !is_static {
        SymbolKind::Field
    } else if c::has_specifier(node, src, "const") || c::has_specifier(node, src, "constexpr") {
        SymbolKind::Const
    } else {
        SymbolKind::Static
    };
    let signature = node
        .child_by_field_name("type")
        .map(|t| format!("{} {name}", node_text(t, src)));

    let mut sym = base_symbol(node, src, Some(name_node), name, kind);
    set_signature(&mut sym, signature);
    sym.docstring = c::extract_docstring(node, src);
    if is_static {
        let mut attrs = serde_json::Map::new();
        attrs.insert("is_static".into(), true.into());
        sym.language_attrs = attrs_json(attrs);
    }
    Some(sym)
}

/// `using X = Y;` → TypeAlias; `concept C = ...;` → Trait. The whole
/// declaration is the signature.
fn extract_named_decl(node: Node, src: &[u8], kind: SymbolKind) -> Option<ExtractedSymbol> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, src);
    let signature = Some(
        node_text(node, src)
            .trim_end_matches(';')
            .trim()
            .to_string(),
    );
    let mut sym = base_symbol(node, src, Some(name_node), name, kind);
    set_signature(&mut sym, signature);
    sym.docstring = c::extract_docstring(node, src);
    sym.visibility = Some("pub".to_string());
    Some(sym)
}

/// A symbol named `name` (unqualified — the enclosing scope prefixes it)
/// spanning `node`, hashed around `name_node`, with every optional field empty
/// for the caller to fill in.
fn base_symbol(
    node: Node,
    src: &[u8],
    name_node: Option<Node>,
    name: &str,
    kind: SymbolKind,
) -> ExtractedSymbol {
    ExtractedSymbol {
        qualified_name: name.to_string(),
        short_name: name.to_string(),
        kind,
        signature: None,
        signature_hash: None,
        structural_hash: Some(structural_hash::compute(
            node,
            src,
            name_node.map(|n| (n.start_byte(), n.end_byte())),
        )),
        visibility: None,
        start_line: node.start_position().row + 1,
        start_col: node.start_position().column,
        end_line: node.end_position().row + 1,
        end_col: node.end_position().column,
        children: vec![],
        parent_symbol_id: None,
        docstring: None,
        cyclomatic: None,
        cognitive: None,
        flags: 0,
        language_attrs: None,
    }
}

/// Score `sym`'s complexity over its function body.
fn score_body(sym: &mut ExtractedSymbol, body: Node, src: &[u8]) {
    sym.cyclomatic = Some(complexity::cyclomatic(
        body,
        src,
        Dialect::Cpp.language_id(),
    ));
    sym.cognitive = Some(complexity::cognitive(body, src, Dialect::Cpp.language_id()));
}

/// Set `sym`'s signature and the hash the shape diff compares.
fn set_signature(sym: &mut ExtractedSymbol, signature: Option<String>) {
    sym.signature_hash = signature
        .as_ref()
        .map(|s| blake3::hash(s.as_bytes()).to_hex().to_string());
    sym.signature = signature;
}

/// Qualify `sym` and its whole subtree by one enclosing scope.
fn prefix_qualified(sym: &mut ExtractedSymbol, scope: &str) {
    sym.qualified_name = format!("{scope}::{}", sym.qualified_name);
    for child in &mut sym.children {
        prefix_qualified(child, scope);
    }
}

/// Anonymous-namespace members are internal linkage all the way down.
fn make_private(sym: &mut ExtractedSymbol) {
    sym.visibility = Some("private".to_string());
    for child in &mut sym.children {
        make_private(child);
    }
}

/// Apply a member's access section: sutra visibility plus the exact
/// specifier in `language_attrs.access`. Only the member itself — a nested
/// class's own members keep their own access.
fn set_access(sym: &mut ExtractedSymbol, access: Access) {
    sym.visibility = Some(access.visibility().to_string());
    update_attrs(sym, |attrs| {
        attrs.insert("access".into(), access.as_str().into());
    });
}

/// The access section a member was declared in, from `language_attrs.access`.
fn member_access(sym: &ExtractedSymbol) -> Option<Access> {
    let attrs = parse_attrs(sym);
    Access::parse(attrs.get("access")?.as_str()?)
}

fn parse_attrs(sym: &ExtractedSymbol) -> serde_json::Map<String, serde_json::Value> {
    match sym.language_attrs.as_deref() {
        Some(json) => serde_json::from_str(json)
            .expect("invariant: language_attrs is a JSON map this parser serialized"),
        None => serde_json::Map::new(),
    }
}

/// Edit `sym`'s already-serialized `language_attrs` in place.
fn update_attrs(
    sym: &mut ExtractedSymbol,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) {
    let mut attrs = parse_attrs(sym);
    edit(&mut attrs);
    sym.language_attrs = attrs_json(attrs);
}

/// Collapse whitespace runs to one space: `< typename  T >` → `< typename T >`.
fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `node` has a direct child token of `kind` (`virtual` is an
/// anonymous keyword, not a specifier node).
fn has_token(node: Node, kind: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|n| n.kind() == kind)
}

fn attrs_json(attrs: serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if attrs.is_empty() {
        return None;
    }
    Some(
        serde_json::to_string(&attrs)
            .expect("invariant: a string-keyed JSON map always serializes"),
    )
}

// ---------------------------------------------------------------------------
// Reference extraction
// ---------------------------------------------------------------------------
//
// The C walker's positions (calls, field access, type uses, compound
// literals) plus what C++ adds on top: the last segment of a qualified name
// carries the path before it as `qualifier`, member access carries its
// `receiver`, and names bound by an enclosing scope (parameters, locals,
// template parameters, lambda captures) are marked as local bindings so the
// resolver never binds them globally.

/// Scopes that open a region of local bindings.
const SCOPE_KINDS: &[&str] = &[
    "function_definition",
    "lambda_expression",
    "template_declaration",
    "compound_statement",
    "for_statement",
    "for_range_loop",
    "catch_clause",
];

/// Scopes whose `parameter_declaration`s bind names for the scope's body. A
/// prototype's parameters (`void f(int g);`) are in none of them and bind
/// nothing.
const PARAM_SCOPES: &[&str] = &[
    "function_definition",
    "lambda_expression",
    "template_declaration",
    "catch_clause",
];

/// The named casts parse as template function calls; they call nothing.
const CAST_KEYWORDS: &[&str] = &[
    "static_cast",
    "dynamic_cast",
    "reinterpret_cast",
    "const_cast",
];

pub(super) fn collect_references(root: Node, src: &[u8]) -> Vec<ExtractedRef> {
    let mut walk = RefWalk {
        src,
        refs: Vec::new(),
        anc: Vec::new(),
        locals: Vec::new(),
        scopes: Vec::new(),
    };
    walk.visit(&mut root.walk());
    walk.refs
}

struct RefWalk<'t> {
    src: &'t [u8],
    refs: Vec<ExtractedRef>,
    /// Ancestors of the node being visited, root first. `Node::parent`
    /// re-descends from the root, which is too slow per identifier.
    anc: Vec<Node<'t>>,
    /// Names bound in the open scopes, innermost last.
    locals: Vec<&'t str>,
    /// Open scopes: the scope node's kind and `locals.len()` on entry.
    scopes: Vec<(&'static str, usize)>,
}

impl<'t> RefWalk<'t> {
    fn visit(&mut self, cursor: &mut TreeCursor<'t>) {
        let node = cursor.node();
        let kind = node.kind();
        let opens_scope = SCOPE_KINDS.contains(&kind);
        if opens_scope {
            self.scopes.push((kind, self.locals.len()));
        }
        self.bind(node);
        match kind {
            "identifier" | "type_identifier" => self.name_ref(node),
            "field_identifier" => self.member_ref(node),
            _ => {}
        }

        if cursor.goto_first_child() {
            self.anc.push(node);
            loop {
                self.visit(cursor);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
            self.anc.pop();
            cursor.goto_parent();
        }

        if opens_scope && let Some((_, mark)) = self.scopes.pop() {
            self.locals.truncate(mark);
        }
    }

    fn innermost_scope(&self) -> Option<&'static str> {
        self.scopes.last().map(|&(kind, _)| kind)
    }

    /// Record the names `node` binds in the innermost open scope.
    fn bind(&mut self, node: Node<'t>) {
        let scope = self.innermost_scope();
        match node.kind() {
            "parameter_declaration"
            | "optional_parameter_declaration"
            | "variadic_parameter_declaration"
                if scope.is_some_and(|s| PARAM_SCOPES.contains(&s)) =>
            {
                if let Some(d) = node.child_by_field_name("declarator") {
                    self.bind_declarator(d);
                }
            }
            "type_parameter_declaration" | "variadic_type_parameter_declaration" => {
                if let Some(name) = node
                    .named_children(&mut node.walk())
                    .find(|c| c.kind() == "type_identifier")
                {
                    self.locals.push(node_text(name, self.src));
                }
            }
            "optional_type_parameter_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.locals.push(node_text(name, self.src));
                }
            }
            // A declaration directly under a template is a variable
            // template, which is global.
            "declaration" if scope.is_some_and(|s| s != "template_declaration") => {
                for d in c::field_children(node, "declarator") {
                    self.bind_declarator(d);
                }
            }
            "for_range_loop" => {
                if let Some(d) = node.child_by_field_name("declarator") {
                    self.bind_declarator(d);
                }
            }
            "lambda_capture_specifier" => {
                let mut cursor = node.walk();
                for capture in node.named_children(&mut cursor) {
                    let name = match capture.kind() {
                        "identifier" => Some(capture),
                        // `[x = expr]` and `[&x = expr]`.
                        "lambda_capture_initializer" => capture.child_by_field_name("left"),
                        _ => None,
                    };
                    if let Some(name) = name {
                        self.locals.push(node_text(name, self.src));
                    }
                }
            }
            _ => {}
        }
    }

    /// Bind the name a declarator introduces, or every name of a structured
    /// binding (`auto [a, b] = ...`, `auto& [k, v] : m`).
    fn bind_declarator(&mut self, declarator: Node<'t>) {
        let mut d = declarator;
        loop {
            match d.kind() {
                "init_declarator" => match d.child_by_field_name("declarator") {
                    Some(inner) => d = inner,
                    None => return,
                },
                "reference_declarator" => match d.named_child(0) {
                    Some(inner) => d = inner,
                    None => return,
                },
                "structured_binding_declarator" => {
                    let mut cursor = d.walk();
                    for name in d.named_children(&mut cursor) {
                        if name.kind() == "identifier" {
                            self.locals.push(node_text(name, self.src));
                        }
                    }
                    return;
                }
                _ => break,
            }
        }
        if let Some(name) = c::find_name_node_in_declarator(d) {
            self.locals.push(node_text(name, self.src));
        }
    }

    fn parent(&self) -> Option<Node<'t>> {
        self.anc.last().copied()
    }

    /// An `identifier` or `type_identifier`: a call, construction or type use,
    /// with the qualified-name path before it.
    fn name_ref(&mut self, node: Node<'t>) {
        let parent = self.parent();
        if c::is_definition_name(node, parent) || is_template_param_name(node, parent) {
            return;
        }
        let name = node_text(node, self.src);
        let NameHead {
            head,
            parent: head_parent,
            qualified,
        } = self.name_head(node);
        let context_kind = if node.kind() == "identifier" {
            if CAST_KEYWORDS.contains(&name) || !is_callee(head, head_parent) {
                return;
            }
            RefContextKind::Call
        } else if is_construction_type(head, head_parent) {
            RefContextKind::Construction
        } else {
            RefContextKind::TypeUse
        };
        let qualifier = qualified.map(|q| qualifier_text(q, node, self.src));
        let resolved_local_target = (qualifier.is_none() && self.locals.contains(&name))
            .then(|| LOCAL_BINDING_SENTINEL.to_string());
        self.refs.push(ExtractedRef {
            name: name.to_string(),
            line: node.start_position().row + 1,
            col: node.start_position().column,
            context_kind,
            resolved_local_target,
            receiver: None,
            qualifier,
        });
    }

    /// The outermost node `node` names: climbs through template arguments
    /// (`make<int>`), dependent names (`T::template m`) and qualified names
    /// (`ns::f`) for which `node` is the final segment.
    fn name_head(&self, node: Node<'t>) -> NameHead<'t> {
        let mut head = node;
        let mut qualified = None;
        for &parent in self.anc.iter().rev() {
            let is_name = parent
                .child_by_field_name("name")
                .is_some_and(|n| n.id() == head.id());
            match parent.kind() {
                "qualified_identifier" if is_name => qualified = Some(parent),
                "template_function" | "template_type" if is_name => {}
                "dependent_name" | "dependent_type" => {}
                _ => {
                    return NameHead {
                        head,
                        parent: Some(parent),
                        qualified,
                    };
                }
            }
            head = parent;
        }
        NameHead {
            head,
            parent: None,
            qualified,
        }
    }

    /// A `field_identifier` of a member access: a method call or field
    /// access through its receiver (`obj.m()`, `p->m()`, `this->x`).
    fn member_ref(&mut self, node: Node<'t>) {
        let mut head = node;
        let mut levels = 0;
        for &parent in self.anc.iter().rev() {
            match parent.kind() {
                "template_method" | "dependent_name" => {
                    head = parent;
                    levels += 1;
                }
                _ => break,
            }
        }
        let Some(access) = self
            .anc
            .len()
            .checked_sub(levels + 1)
            .map(|i| self.anc[i])
            .filter(|p| p.kind() == "field_expression")
            .filter(|p| {
                p.child_by_field_name("field")
                    .is_some_and(|f| f.id() == head.id())
            })
        else {
            return;
        };
        let receiver = access
            .child_by_field_name("argument")
            .map(|r| match r.kind() {
                "identifier" | "this" => node_text(r, self.src).to_string(),
                _ => String::new(),
            });
        let access_parent = self.anc.len().checked_sub(levels + 2).map(|i| self.anc[i]);
        let context_kind = if is_callee(access, access_parent) {
            RefContextKind::Call
        } else {
            RefContextKind::FieldAccess
        };
        self.refs.push(ExtractedRef {
            name: node_text(node, self.src).to_string(),
            line: node.start_position().row + 1,
            col: node.start_position().column,
            context_kind,
            resolved_local_target: None,
            receiver,
            qualifier: None,
        });
    }
}

/// What a name segment names as a whole: see [`RefWalk::name_head`].
struct NameHead<'t> {
    head: Node<'t>,
    /// The node `head` sits in.
    parent: Option<Node<'t>>,
    /// The outermost `qualified_identifier` the name is the last segment of.
    qualified: Option<Node<'t>>,
}

/// The name a template type parameter declares (`T` in `template <class T>`).
fn is_template_param_name(node: Node, parent: Option<Node>) -> bool {
    parent.is_some_and(|p| {
        matches!(
            p.kind(),
            "type_parameter_declaration"
                | "variadic_type_parameter_declaration"
                | "optional_type_parameter_declaration"
        ) && p
            .child_by_field_name("default_type")
            .is_none_or(|d| d.id() != node.id())
    })
}

/// Whether `head` is the function a `call_expression` invokes.
fn is_callee(head: Node, parent: Option<Node>) -> bool {
    parent.is_some_and(|p| {
        p.kind() == "call_expression"
            && p.child_by_field_name("function")
                .is_some_and(|f| f.id() == head.id())
    })
}

/// Whether type `head` is instantiated where it is named: `new Foo(..)`,
/// `Foo{..}`, or a declaration initialized with arguments (`Foo a{1};`,
/// `Foo b(2);`). A bare `Foo c;` stays a type use.
fn is_construction_type(head: Node, parent: Option<Node>) -> bool {
    let Some(parent) = parent else {
        return false;
    };
    let is_type = parent
        .child_by_field_name("type")
        .is_some_and(|t| t.id() == head.id());
    if !is_type {
        return false;
    }
    match parent.kind() {
        "new_expression" | "compound_literal_expression" => true,
        "declaration" => c::field_children(parent, "declarator").iter().any(|d| {
            d.kind() == "init_declarator"
                && d.child_by_field_name("value")
                    .is_some_and(|v| matches!(v.kind(), "initializer_list" | "argument_list"))
        }),
        _ => false,
    }
}

/// [`ExtractedImport::kind`] of a `using` directive or declaration.
pub(crate) const USING_KIND: &str = "using";

/// `using namespace X;` and `using enum X;` as an import of `X::*`, and
/// `using X::f;` as one of `X::f`, the shapes of a Rust glob and item `use`
/// (sutra/544). The resolver searches them for an unqualified name written
/// after them inside the same function, class or namespace, or anywhere
/// after them at file scope. `using A = B;` is an alias, a symbol, not this.
pub(super) fn collect_usings(node: Node, src: &[u8], out: &mut Vec<ExtractedImport>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "using_declaration" {
            collect_usings(child, src, out);
            continue;
        }
        let mut inner = child.walk();
        let mut glob = false;
        let mut path = None;
        for part in child.children(&mut inner) {
            match part.kind() {
                "namespace" | "enum" => glob = true,
                "identifier" | "qualified_identifier" => path = Some(part),
                _ => {}
            }
        }
        let Some(path) = path else { continue };
        let path = normalize_path(node_text(path, src));
        out.push(ExtractedImport {
            raw_path: if glob { format!("{path}::*") } else { path },
            line: child.start_position().row + 1,
            kind: USING_KIND,
            alias: None,
            is_test: false,
        });
    }
}

/// The path before `name` in `qualified`, template arguments stripped:
/// `Foo<T>::make` → `Foo`, `T::template m` → `T`. A leading `::` (global
/// scope) is kept, so `::h()` has qualifier `::` and `::ns::g()` has `::ns`.
fn qualifier_text(qualified: Node, name: Node, src: &[u8]) -> String {
    let prefix = std::str::from_utf8(&src[qualified.start_byte()..name.start_byte()])
        .expect("invariant: node boundaries fall on char boundaries of UTF-8 source");
    normalize_path(prefix)
}

/// A written C++ path with template arguments, `template` keywords and
/// whitespace dropped, keeping a leading `::`.
fn normalize_path(path: &str) -> String {
    let global = path.trim_start().starts_with("::");
    let stripped = strip_generic_args(path);
    let segments: Vec<&str> = stripped
        .split("::")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "template")
        .collect();
    let path = segments.join("::");
    if global { format!("::{path}") } else { path }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::adapter::{CppAdapter, LanguageAdapter, ParserPool};
    use crate::parser::c::{FLAG_FFI_ENTRY, FLAG_TEST};
    use crate::parser::{RefContextKind, SymbolKind};
    use std::time::Duration;

    fn parse_cpp(code: &str) -> ParseResult {
        let mut pool = ParserPool::new(Duration::from_secs(5));
        pool.parse_with(&CppAdapter, code, "test.cpp").unwrap()
    }

    fn attrs(r: &ParseResult) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(r.symbols[0].language_attrs.as_deref().unwrap()).unwrap()
    }

    fn of_kind(r: &ParseResult, kind: SymbolKind) -> Vec<&crate::parser::ExtractedSymbol> {
        r.symbols.iter().filter(|s| s.kind == kind).collect()
    }

    fn refs_of(r: &ParseResult, kind: RefContextKind) -> Vec<&str> {
        r.references
            .iter()
            .filter(|x| x.context_kind == kind)
            .map(|x| x.name.as_str())
            .collect()
    }

    // --- C-subset parity: one twin per c.rs::tests scenario ---------------

    #[test]
    fn smoke_parse_function() {
        let r = parse_cpp("int main(void) { return 0; }");
        assert!(r.parsed_ok);
        assert_eq!(r.language, "cpp");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "main");
        assert_eq!(r.symbols[0].kind, SymbolKind::Function);
    }

    #[test]
    fn function_signature_extracted() {
        let r = parse_cpp("int add(int a, int b) { return a + b; }");
        let sig = r.symbols[0].signature.as_deref().unwrap();
        assert!(sig.contains("add"));
        assert!(sig.contains("int a"));
        assert!(sig.contains("int b"));
    }

    #[test]
    fn pointer_return_detected() {
        let r = parse_cpp("char *get_name(void) { return 0; }");
        assert_eq!(attrs(&r).get("returns_ptr"), Some(&true.into()));
    }

    #[test]
    fn void_return_detected() {
        let r = parse_cpp("void do_stuff(void) {}");
        assert_eq!(attrs(&r).get("returns_void"), Some(&true.into()));
    }

    #[test]
    fn static_function_is_private() {
        let r = parse_cpp("static int helper(void) { return 1; }");
        assert_eq!(r.symbols[0].visibility.as_deref(), Some("private"));
        assert_eq!(attrs(&r).get("is_static"), Some(&true.into()));
    }

    #[test]
    fn non_static_function_is_pub() {
        let r = parse_cpp("int foo(void) { return 0; }");
        assert_eq!(r.symbols[0].visibility.as_deref(), Some("pub"));
    }

    #[test]
    fn struct_with_body_extracted() {
        let r = parse_cpp("struct Point { int x; int y; };");
        let structs = of_kind(&r, SymbolKind::Struct);
        assert_eq!(structs.len(), 1);
        assert_eq!(structs[0].short_name, "Point");
    }

    #[test]
    fn enum_with_body_extracted() {
        let r = parse_cpp("enum Color { RED, GREEN, BLUE };");
        let enums = of_kind(&r, SymbolKind::Enum);
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].short_name, "Color");
    }

    #[test]
    fn typedef_extracted() {
        let r = parse_cpp("typedef unsigned long size_t;");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "size_t");
        assert_eq!(r.symbols[0].kind, SymbolKind::TypeAlias);
    }

    #[test]
    fn typedef_struct_extracts_both() {
        let r = parse_cpp("typedef struct Node { int val; } Node;");
        let kinds: Vec<_> = r.symbols.iter().map(|s| s.kind).collect();
        assert!(kinds.contains(&SymbolKind::Struct));
        assert!(kinds.contains(&SymbolKind::TypeAlias));
    }

    #[test]
    fn preproc_function_def_is_macro() {
        let r = parse_cpp("#define MAX(a, b) ((a) > (b) ? (a) : (b))");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "MAX");
        assert_eq!(r.symbols[0].kind, SymbolKind::Macro);
    }

    #[test]
    fn preproc_def_is_const() {
        let r = parse_cpp("#define BUFFER_SIZE 1024");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "BUFFER_SIZE");
        assert_eq!(r.symbols[0].kind, SymbolKind::Const);
    }

    #[test]
    fn header_guard_filtered() {
        let r = parse_cpp(
            "#define MY_HEADER_H\n#define MY_HEADER_H_\n#define MY_HEADER_INCLUDED\n#define MY_HEADER_INCLUDED_\n#define REAL_CONST 42",
        );
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "REAL_CONST");
    }

    #[test]
    fn global_static_var() {
        let r = parse_cpp("static int count = 0;");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].kind, SymbolKind::Static);
        assert_eq!(r.symbols[0].visibility.as_deref(), Some("private"));
    }

    #[test]
    fn global_const_var() {
        let r = parse_cpp("const int MAX = 100;");
        let consts = of_kind(&r, SymbolKind::Const);
        assert_eq!(consts.len(), 1);
        assert_eq!(consts[0].short_name, "MAX");
    }

    #[test]
    fn docstring_block_comment() {
        let r = parse_cpp("/** Adds two numbers */\nint add(int a, int b) { return a + b; }");
        assert_eq!(r.symbols[0].docstring.as_deref(), Some("Adds two numbers"));
    }

    #[test]
    fn docstring_line_comments() {
        let r = parse_cpp("// First line\n// Second line\nint foo(void) { return 0; }");
        let doc = r.symbols[0].docstring.as_deref().unwrap();
        assert!(doc.contains("First line"));
        assert!(doc.contains("Second line"));
    }

    #[test]
    fn docstring_doxygen_markers() {
        for src in [
            "/// Max.\nint max(int a, int b) { return a; }",
            "//! Max.\nint max(int a, int b) { return a; }",
            "/*! Max. */\nint max(int a, int b) { return a; }",
        ] {
            let r = parse_cpp(src);
            assert_eq!(r.symbols[0].docstring.as_deref(), Some("Max."), "{src}");
        }
    }

    #[test]
    fn call_expression_ref() {
        let r = parse_cpp("void f(void) { printf(\"hi\"); }");
        assert!(refs_of(&r, RefContextKind::Call).contains(&"printf"));
    }

    #[test]
    fn field_access_ref() {
        let r = parse_cpp("struct S { int x; };\nvoid f(void) { struct S s; s.x = 1; }");
        assert!(refs_of(&r, RefContextKind::FieldAccess).contains(&"x"));
    }

    #[test]
    fn type_use_ref() {
        let r = parse_cpp("typedef int MyInt;\nvoid f(MyInt x) {}");
        assert!(refs_of(&r, RefContextKind::TypeUse).contains(&"MyInt"));
    }

    #[test]
    fn usings_are_imports_of_their_path() {
        let r = parse_cpp(
            "#include \"a.h\"\nusing namespace std;\nnamespace n {\nusing ::ns :: f;\n}\n\
             void g() { using namespace a::b; using enum E; }\n\
             class C : B { using B::B; using V = int; };",
        );
        let usings: Vec<(&str, usize)> = r
            .imports
            .iter()
            .filter(|i| i.kind == USING_KIND)
            .map(|i| (i.raw_path.as_str(), i.line))
            .collect();
        assert_eq!(
            usings,
            [
                ("std::*", 2),
                ("::ns::f", 4),
                ("a::b::*", 6),
                ("E::*", 6),
                ("B::B", 7)
            ]
        );
        assert_eq!(r.imports.iter().filter(|i| i.kind == "import").count(), 1);
    }

    #[test]
    fn include_quotes_preserved() {
        let r = parse_cpp("#include <stdio.h>\n#include \"myheader.h\"\nvoid f(void) {}");
        assert_eq!(r.imports.len(), 2);
        assert!(r.imports.iter().any(|i| i.raw_path == "<stdio.h>"));
        assert!(r.imports.iter().any(|i| i.raw_path == "\"myheader.h\""));
    }

    #[test]
    fn test_file_heuristic() {
        assert!(is_test_path("foo_test.cc"));
        assert!(is_test_path("db/version_set_unittest.cc"));
        assert!(is_test_path("foo_test.cpp"));
        assert!(is_test_path("foo_test.c"));
        assert!(is_test_path("test_foo.cpp"));
        assert!(is_test_path("tests/bar.cpp"));
        assert!(is_test_path("test/bar.cpp"));
        assert!(is_test_path("llvm/unittests/ADT/APIntTest.cpp"));
        assert!(!is_test_path("main.cpp"));
        assert!(!is_test_path("db/version_set.cc"));
        // The suffix rule is scoped to C/C++ extensions: any_language_is_test_path
        // unions every adapter, so it must not claim other languages' files.
        assert!(!is_test_path("src/foo_test.py"));
    }

    #[test]
    fn test_function_flag() {
        let r = parse_cpp("void test_something(void) {}");
        assert_ne!(r.symbols[0].flags & FLAG_TEST, 0);
    }

    #[test]
    fn test_file_flags_symbols() {
        let mut pool = ParserPool::new(Duration::from_secs(5));
        let r = pool
            .parse_with(
                &CppAdapter,
                "int helper(void) { return 0; }",
                "db/db_test.cc",
            )
            .unwrap();
        assert_ne!(r.symbols[0].flags & FLAG_TEST, 0);
    }

    #[test]
    fn variadic_detected() {
        let r = parse_cpp("int my_printf(const char *fmt, ...) { return 0; }");
        let map = attrs(&r);
        assert_eq!(map.get("is_variadic"), Some(&true.into()));
        assert_eq!(map.get("takes_ptr"), Some(&true.into()));
        assert_eq!(map.get("has_const"), Some(&true.into()));
    }

    #[test]
    fn complexity_computed() {
        let r = parse_cpp("int f(int x) { if (x > 0) { return 1; } else { return 0; } }");
        assert!(r.symbols[0].cyclomatic.unwrap() > 1);
        assert!(r.symbols[0].cognitive.unwrap() > 0);
    }

    #[test]
    fn extern_declaration_skipped() {
        let r = parse_cpp("extern int global_var;");
        assert!(of_kind(&r, SymbolKind::Static).is_empty());
        assert!(of_kind(&r, SymbolKind::Const).is_empty());
    }

    #[test]
    fn inline_detected() {
        let r = parse_cpp("inline int fast(void) { return 1; }");
        assert_eq!(attrs(&r).get("is_inline"), Some(&true.into()));
    }

    #[test]
    fn struct_param_detected() {
        let r = parse_cpp("void f(struct Point p) {}");
        assert_eq!(attrs(&r).get("has_struct_param"), Some(&true.into()));
    }

    #[test]
    fn cyclomatic_counts_c_constructs() {
        let code = r#"
int f(int x) {
    if (x > 0) { return 1; }
    for (int i = 0; i < x; i++) {}
    while (x) { x--; }
    switch (x) {
        case 0: break;
        case 1: break;
    }
    if (x > 0 && x < 10) {}
    return 0;
}
"#;
        let r = parse_cpp(code);
        // base 1 + 2*if + for + while + 2*case - switch + && = 7
        assert_eq!(r.symbols[0].cyclomatic, Some(7));
    }

    #[test]
    fn cognitive_scores_nesting() {
        let code = "int f(int x) { if (x > 0) { if (x < 10) { return 1; } } return 0; }";
        let r = parse_cpp(code);
        // outer if: +1 (nesting 0), inner if: +1+1 (nesting 1) = 3
        assert_eq!(r.symbols[0].cognitive, Some(3));
    }

    #[test]
    fn pointer_var_not_in_refs() {
        let r = parse_cpp("int *ptr = 0;");
        assert!(!r.references.iter().any(|r| r.name == "ptr"));
    }

    #[test]
    fn array_var_not_in_refs() {
        let r = parse_cpp("int arr[10];");
        assert!(!r.references.iter().any(|r| r.name == "arr"));
    }

    #[test]
    fn docstring_on_typedef_struct() {
        let r = parse_cpp("/** A node */\ntypedef struct Node { int val; } Node;");
        let s = of_kind(&r, SymbolKind::Struct)[0];
        assert!(s.docstring.as_deref().unwrap().contains("A node"));
    }

    #[test]
    fn docstring_on_declaration_struct() {
        let r = parse_cpp("/** A point */\nstruct Point { int x; int y; } origin;");
        let s = of_kind(&r, SymbolKind::Struct)[0];
        assert!(s.docstring.as_deref().unwrap().contains("A point"));
    }

    #[test]
    fn comma_separated_vars() {
        let r = parse_cpp("static int a, b, c;");
        let names: Vec<_> = of_kind(&r, SymbolKind::Static)
            .iter()
            .map(|s| s.short_name.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn comma_separated_typedefs() {
        let r = parse_cpp("typedef int Int, Integer;");
        let names: Vec<_> = of_kind(&r, SymbolKind::TypeAlias)
            .iter()
            .map(|s| s.short_name.as_str())
            .collect();
        assert_eq!(names, ["Int", "Integer"]);
    }

    #[test]
    fn signature_includes_const_qualifier() {
        let r = parse_cpp("const int get_val(void) { return 0; }");
        let sig = r.symbols[0].signature.as_deref().unwrap();
        assert!(sig.starts_with("const"));
    }

    #[test]
    fn ternary_counted_in_cyclomatic() {
        let r = parse_cpp("int f(int x) { return x > 0 ? 1 : 0; }");
        // base 1 + ternary = 2
        assert_eq!(r.symbols[0].cyclomatic, Some(2));
    }

    #[test]
    fn ternary_counted_in_cognitive() {
        let r = parse_cpp("int f(int x) { return x > 0 ? 1 : 0; }");
        // ternary: +1
        assert_eq!(r.symbols[0].cognitive, Some(1));
    }

    #[test]
    fn struct_fields_extracted() {
        let r = parse_cpp("struct Point { int x; int y; };");
        let s = of_kind(&r, SymbolKind::Struct)[0];
        assert_eq!(s.children.len(), 2);
        assert_eq!(s.children[0].short_name, "x");
        assert_eq!(s.children[0].kind, SymbolKind::Field);
        assert_eq!(s.children[0].qualified_name, "Point::x");
        assert_eq!(s.children[0].signature.as_deref(), Some("int x"));
        assert_eq!(s.children[1].short_name, "y");
        assert_eq!(s.children[1].qualified_name, "Point::y");
    }

    #[test]
    fn struct_pointer_field_extracted() {
        let r = parse_cpp("struct Node { struct Node *next; int val; };");
        let s = of_kind(&r, SymbolKind::Struct)[0];
        assert_eq!(s.children.len(), 2);
        let next = s.children.iter().find(|f| f.short_name == "next").unwrap();
        assert_eq!(next.kind, SymbolKind::Field);
        assert_eq!(next.qualified_name, "Node::next");
    }

    #[test]
    fn typedef_struct_fields_extracted() {
        let r = parse_cpp("typedef struct Pair { int a; int b; } Pair;");
        let s = of_kind(&r, SymbolKind::Struct)[0];
        assert_eq!(s.children.len(), 2);
        assert_eq!(s.children[0].short_name, "a");
        assert_eq!(s.children[0].kind, SymbolKind::Field);
    }

    // --- C++-only complexity constructs ------------------------------------

    #[test]
    fn range_for_counted() {
        let r = parse_cpp("int f(int *v) { int s = 0; for (int x : v) { s += x; } return s; }");
        // base 1 + range-for = 2
        assert_eq!(r.symbols[0].cyclomatic, Some(2));
        // range-for: +1 at nesting 0
        assert_eq!(r.symbols[0].cognitive, Some(1));
    }

    #[test]
    fn try_catch_counted() {
        let code = "int f() { try { g(); } catch (const E &e) { return 1; } catch (...) { return 2; } return 0; }";
        let r = parse_cpp(code);
        // base 1 + 2*catch = 3; try itself is not a decision point
        assert_eq!(r.symbols[0].cyclomatic, Some(3));
        // try: +1 (nesting 0); each catch: +1 +1 (nesting 1 under try) = 5
        assert_eq!(r.symbols[0].cognitive, Some(5));
    }

    #[test]
    fn lambda_increments_nesting() {
        let code = "void f(int x) { auto g = [&](int y) { if (y > x) { h(); } }; }";
        let r = parse_cpp(code);
        // if inside the lambda: +1 + nesting 1
        assert_eq!(r.symbols[0].cognitive, Some(2));
        assert_eq!(r.symbols[0].cyclomatic, Some(2));
    }

    #[test]
    fn alternative_logical_tokens_counted() {
        let r = parse_cpp("bool f(bool a, bool b, bool c) { return a and b or c; }");
        // base 1 + and + or = 3
        assert_eq!(r.symbols[0].cyclomatic, Some(3));
        assert_eq!(r.symbols[0].cognitive, Some(2));
    }

    // --- Scopes, classes, members (sutra/528) -----------------------------

    fn flat(r: &ParseResult) -> Vec<&crate::parser::ExtractedSymbol> {
        crate::parser::flatten_symbols(&r.symbols)
    }

    fn sym<'a>(r: &'a ParseResult, qualified: &str) -> &'a crate::parser::ExtractedSymbol {
        flat(r)
            .into_iter()
            .find(|s| s.qualified_name == qualified)
            .unwrap_or_else(|| {
                let names: Vec<_> = flat(r).iter().map(|s| s.qualified_name.clone()).collect();
                panic!("no symbol {qualified}; have {names:?}")
            })
    }

    fn sym_attrs(s: &crate::parser::ExtractedSymbol) -> serde_json::Map<String, serde_json::Value> {
        s.language_attrs
            .as_deref()
            .map(|a| serde_json::from_str(a).unwrap())
            .unwrap_or_default()
    }

    #[test]
    fn nested_namespaces_qualify_members() {
        let r = parse_cpp("namespace a { namespace b { int f() { return 0; } } }");
        assert_eq!(sym(&r, "a").kind, SymbolKind::Module);
        assert_eq!(sym(&r, "a::b").kind, SymbolKind::Module);
        let f = sym(&r, "a::b::f");
        assert_eq!(f.kind, SymbolKind::Function);
        assert_eq!(f.short_name, "f");
    }

    #[test]
    fn nested_namespace_specifier_is_one_module() {
        let r = parse_cpp("namespace a::b { int g() { return 0; } }");
        let ns = sym(&r, "a::b");
        assert_eq!(ns.kind, SymbolKind::Module);
        assert_eq!(ns.short_name, "b");
        sym(&r, "a::b::g");
    }

    #[test]
    fn reopened_namespace_emits_both_modules() {
        let r = parse_cpp(
            "namespace n { int f() { return 0; } }\nnamespace n { int g() { return 1; } }",
        );
        let modules = of_kind(&r, SymbolKind::Module);
        assert_eq!(modules.len(), 2);
        assert!(modules.iter().all(|m| m.qualified_name == "n"));
        sym(&r, "n::f");
        sym(&r, "n::g");
    }

    #[test]
    fn inline_namespace_is_marked_and_qualifies() {
        let r = parse_cpp("namespace lib { inline namespace v1 { int f() { return 0; } } }");
        assert_eq!(
            sym_attrs(sym(&r, "lib::v1")).get("is_inline"),
            Some(&true.into())
        );
        sym(&r, "lib::v1::f");
    }

    #[test]
    fn anonymous_namespace_members_are_private_and_unqualified() {
        let r = parse_cpp("namespace { int helper() { return 0; } struct S { int x; }; }");
        assert!(of_kind(&r, SymbolKind::Module).is_empty());
        assert_eq!(sym(&r, "helper").visibility.as_deref(), Some("private"));
        assert_eq!(sym(&r, "S").visibility.as_deref(), Some("private"));
        assert_eq!(sym(&r, "S::x").visibility.as_deref(), Some("private"));
    }

    #[test]
    fn nested_class_qualified_through_namespace() {
        let r = parse_cpp("namespace ns { class Outer { public: struct Inner { int y; }; }; }");
        sym(&r, "ns::Outer");
        assert_eq!(sym(&r, "ns::Outer::Inner").kind, SymbolKind::Struct);
        assert_eq!(sym(&r, "ns::Outer::Inner::y").kind, SymbolKind::Field);
    }

    #[test]
    fn class_and_struct_record_class_key() {
        let r =
            parse_cpp("class A { int x; };\nstruct B { int y; };\nunion U { int i; float f; };");
        assert_eq!(
            sym_attrs(sym(&r, "A")).get("class_key"),
            Some(&"class".into())
        );
        assert_eq!(
            sym_attrs(sym(&r, "B")).get("class_key"),
            Some(&"struct".into())
        );
        let u = sym(&r, "U");
        assert_eq!(u.kind, SymbolKind::Struct);
        assert_eq!(sym_attrs(u).get("class_key"), Some(&"union".into()));
        assert_eq!(u.children.len(), 2);
    }

    // --- export macros in class heads (sutra/545) ---

    #[test]
    fn export_macro_class_extracts_with_members() {
        let src = "namespace leveldb {\n// A view of bytes.\nclass LEVELDB_EXPORT Slice {\n public:\n  size_t size() const { return n_; }\n private:\n  size_t n_;\n};\n}";
        let r = parse_cpp(src);
        let slice = sym(&r, "leveldb::Slice");
        assert_eq!(slice.kind, SymbolKind::Struct);
        assert_eq!(slice.start_line, 3);
        assert_eq!(slice.docstring.as_deref(), Some("A view of bytes."));
        assert_eq!(sym(&r, "leveldb::Slice::size").kind, SymbolKind::Method);
        assert_eq!(
            sym(&r, "leveldb::Slice::n_").visibility.as_deref(),
            Some("private")
        );
    }

    #[test]
    fn export_macro_heads_with_attribute_base_final() {
        let r = parse_cpp(concat!(
            "class GTEST_API_ [[nodiscard]] Test { public: virtual ~Test(); };\n",
            "struct LEVELDB_EXPORT Options { int a; };\n",
            "class A_EXPORT B_DEPRECATED Derived : public Test { int b; };\n",
            "class LEVELDB_EXPORT Leaf final { int c; };\n",
        ));
        sym(&r, "Test");
        sym(&r, "Options::a");
        sym(&r, "Derived::b");
        sym(&r, "Leaf::c");
    }

    #[test]
    fn blank_macros_leaves_non_heads_alone() {
        for src in [
            "struct STAT st;",
            "class LEVELDB_EXPORT Fwd;",
            "class Foo final : public Bar {};",
            "class Foo { };",
            "enum class Color : int { RED };",
            "struct FOO a::b;",
            "class MY_CLASS {};",
        ] {
            assert!(
                matches!(blank_macros(src), Cow::Borrowed(_)),
                "rewrote {src:?}"
            );
        }
        assert_eq!(blank_macros("class X_API Foo {};"), "class       Foo {};");
    }

    #[test]
    fn annotation_macros_after_declarators() {
        let r = parse_cpp(concat!(
            "class Mutex {\n",
            " public:\n",
            "  void Lock() EXCLUSIVE_LOCK_FUNCTION() { mu_.lock(); }\n",
            "  void AssertHeld() const ASSERT_EXCLUSIVE_LOCK() {}\n",
            "  explicit Mutex(int* mu) EXCLUSIVE_LOCK_FUNCTION(mu) : mu_(mu) {}\n",
            "  Status Recover(VersionEdit* edit)\n",
            "      EXCLUSIVE_LOCKS_REQUIRED(mutex_) LOCKS_EXCLUDED(other_);\n",
            "  VersionSet* const versions_ GUARDED_BY(mutex_);\n",
            "  std::deque<Writer*> writers_ GUARDED_BY(mutex_);\n",
            "  Stats stats_[config::kLevels] GUARDED_BY(mutex_);\n",
            "  int x_ GUARDED_BY(mu_) = 0;\n",
            "};\n",
        ));
        for name in [
            "Mutex::Lock",
            "Mutex::AssertHeld",
            "Mutex::Recover",
            "Mutex::versions_",
            "Mutex::writers_",
            "Mutex::stats_",
            "Mutex::x_",
        ] {
            sym(&r, name);
        }
        assert!(
            !flat(&r)
                .iter()
                .any(|s| is_macro_name(s.short_name.as_bytes())),
            "macro became a symbol: {:?}",
            r.symbols
                .iter()
                .map(|s| &s.qualified_name)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn blank_macros_leaves_macro_calls_in_code_alone() {
        for src in [
            "void f() { if (x) RETURN_IF_ERROR(s); }",
            "void f() { while (x) STEP(y); for (;;) STEP(z); }",
            "void f() { return CHECK(x); }",
            "void f() { else_ FOO(x); }",
            "void f() { (void) FOO(x); }",
            "static Status OK(1);",
            "const int MAX_SIZE(10);",
            "static const std::string NAME(\"x\");",
            "TEST(A, B) { EXPECT_EQ(a, b); }",
            "DEFINE_A(x) DEFINE_B(y);",
            "#define F(x) x G(y);",
            "void f() { x = a * b; FOO(c); }",
            "[[nodiscard]] FOO(x);",
            "void f() {\n  // their own inverse\n  EXPECT_EQ(a, b);\n}",
            "void f() {\n  /* a b */ EXPECT_EQ(a, b);\n}",
            "#define SP CSharedPointer\nTEST_CASE(groups) {}",
            "extern void InitColors P((void));",
            "#define A \\\n  B C\nTEST_CASE(groups) {}",
            "void f() {\n#endif\n  if UNLIKELY (!offer) {}\n}",
        ] {
            assert!(
                matches!(blank_macros(src), Cow::Borrowed(_)),
                "rewrote {src:?}: {:?}",
                blank_macros(src)
            );
        }
        assert_eq!(
            blank_macros("int a_ GUARDED_BY(m);"),
            "int a_              ;"
        );
    }

    #[test]
    fn leading_macros_before_return_type() {
        let r = parse_cpp(concat!(
            "#define APICALL extern \"C\"\n",
            "namespace HyprlandAPI {\n",
            "  APICALL CFunctionHook* createFunctionHook(int a);\n",
            "  APICALL bool unload(int a);\n",
            "}\n",
            "APICALL SP<HOOK_CALLBACK_FN> HyprlandAPI::registerCallbackDynamic(int a) {}\n",
            "APICALL std::string HyprlandAPI::invokeHyprctlCommand(int a) {}\n",
            "APICALL const char* const HyprlandAPI::name() {}\n",
            "APICALL EXPORT std::string PLUGIN_API_VERSION() {}\n",
            "namespace HyprlandAPI {\n",
            "  APICALL [[deprecated]] Hyprlang::CConfigValue* getConfigValue(int h);\n",
            "  APICALL [[deprecated]] [[nodiscard]] SP<FN> registerCallbackDynamic(int h);\n",
            "}\n",
            "class C {\n",
            " public:\n",
            "  Q_INVOKABLE unsigned long count();\n",
            "};\n",
        ));
        for name in [
            "HyprlandAPI::createFunctionHook",
            "HyprlandAPI::unload",
            "HyprlandAPI::registerCallbackDynamic",
            "HyprlandAPI::invokeHyprctlCommand",
            "HyprlandAPI::name",
            "PLUGIN_API_VERSION",
            "C::count",
            "HyprlandAPI::getConfigValue",
            "HyprlandAPI::registerCallbackDynamic",
        ] {
            sym(&r, name);
        }
    }

    #[test]
    fn blank_macros_leaves_caps_types_alone() {
        for src in [
            "HANDLE CreateFoo(int a);",
            "DWORD WINAPI Thread(void* p) {}",
            "void f() { FOO x = y; }",
            "SP<T> make(int a);",
            "NS::T NS::f() {}",
            "void f() { Q_EMIT changed(x); }",
            "int x = a ? b : FOO;",
            "#define APICALL EXPORT int f(int);",
            "f(A, B c(d));",
            "API T f();",
            "LRESULT CALLBACK WndProc(HWND h);",
        ] {
            assert!(
                matches!(blank_macros(src), Cow::Borrowed(_)),
                "rewrote {src:?}: {:?}",
                blank_macros(src)
            );
        }
        assert_eq!(
            blank_macros("API EXPORT std::string f();"),
            "           std::string f();"
        );
        assert_eq!(
            blank_macros("API [[deprecated]] Foo f();"),
            "    [[deprecated]] Foo f();"
        );
    }

    #[test]
    fn operator_argument_macro_calls_do_not_swallow_the_namespace() {
        // googletest gtest.h: the bare `<` reads as a template argument list
        // that never closes, and with the leading GTEST_API_ macros blanked,
        // error recovery turned the whole namespace into one ERROR (sutra/555).
        let r = parse_cpp(concat!(
            "namespace testing {\n",
            "namespace internal {\n",
            "GTEST_API_ AssertionResult CmpHelperEQ(const char* a);\n",
            "// {ASSERT|EXPECT}_NE\n",
            "GTEST_IMPL_CMP_HELPER_(NE, !=)\n",
            "GTEST_IMPL_CMP_HELPER_(LT, <)\n",
            "GTEST_IMPL_CMP_HELPER_(GT, >)\n",
            "GTEST_API_ AssertionResult CmpHelperSTREQ(const char* s1);\n",
            "}  // namespace internal\n",
            "GTEST_API_ AssertionResult IsSubstring(const char* n);\n",
            "class GTEST_API_ [[nodiscard]] Test {\n",
            " public:\n",
            "  void Run();\n",
            "};\n",
            "}  // namespace testing\n",
        ));
        for name in [
            "testing::internal::CmpHelperEQ",
            "testing::internal::CmpHelperSTREQ",
            "testing::IsSubstring",
            "testing::Test",
            "testing::Test::Run",
        ] {
            sym(&r, name);
        }
    }

    #[test]
    fn conditional_function_heads_do_not_swallow_the_namespace() {
        // googlemock gmock-matchers-comparisons_test.cc: each branch opens
        // the same body, so with both live one `{` is never closed and the
        // namespace became one ERROR with no symbols (sutra/556).
        let r = parse_cpp(concat!(
            "namespace testing {\n",
            "TEST(A, B) {}\n",
            "#if defined(_MSC_VER)\n",
            "TEST(Cmp, DISABLED_Move) {\n",
            "#else\n",
            "TEST(Cmp, Move) {\n",
            "#endif\n",
            "  int m{0};\n",
            "}\n",
            "void after() {}\n",
            "}  // namespace testing\n",
        ));
        sym(&r, "testing::A.B");
        sym(&r, "testing::Cmp.DISABLED_Move");
        sym(&r, "testing::after");
    }

    #[test]
    fn blank_macros_operator_argument_calls() {
        assert_eq!(blank_macros("F(LT, <)\nint x;"), "        \nint x;");
        assert_eq!(blank_macros("int a; F(NE, !=);"), "int a;          ;");
        assert_eq!(
            blank_macros("F(NE, !=)\nF(LT, <)\nAPI Result f();"),
            "         \n        \n    Result f();"
        );
        for src in [
            "F(a, b);",
            "TEST(A, B) {}",
            "void f() { g(a < b, c); }",
            "F(a, -1);",
            "#define F(op) G(LT, <)",
            "x = F(LT, <);",
        ] {
            assert!(
                matches!(blank_macros(src), Cow::Borrowed(_)),
                "rewrote {src:?}: {:?}",
                blank_macros(src)
            );
        }
    }

    #[test]
    fn class_members_default_private() {
        let r = parse_cpp("class A { int x; void f(); };");
        let x = sym(&r, "A::x");
        assert_eq!(x.visibility.as_deref(), Some("private"));
        assert_eq!(sym_attrs(x).get("access"), Some(&"private".into()));
        assert_eq!(sym(&r, "A::f").visibility.as_deref(), Some("private"));
    }

    #[test]
    fn struct_and_union_members_default_public() {
        let r = parse_cpp("struct S { int x; void f(); };\nunion U { int i; };");
        assert_eq!(sym(&r, "S::x").visibility.as_deref(), Some("pub"));
        assert_eq!(sym(&r, "S::f").visibility.as_deref(), Some("pub"));
        assert_eq!(
            sym_attrs(sym(&r, "U::i")).get("access"),
            Some(&"public".into())
        );
    }

    #[test]
    fn access_specifiers_flip_following_members() {
        let r = parse_cpp(
            "class A {\n int a;\npublic:\n int b;\n void pb();\nprotected:\n int c;\nprivate:\n int d;\n};",
        );
        assert_eq!(sym(&r, "A::a").visibility.as_deref(), Some("private"));
        assert_eq!(sym(&r, "A::b").visibility.as_deref(), Some("pub"));
        assert_eq!(sym(&r, "A::pb").visibility.as_deref(), Some("pub"));
        let c = sym(&r, "A::c");
        assert_eq!(c.visibility.as_deref(), Some("private"));
        assert_eq!(sym_attrs(c).get("access"), Some(&"protected".into()));
        assert_eq!(
            sym_attrs(sym(&r, "A::d")).get("access"),
            Some(&"private".into())
        );
    }

    #[test]
    fn struct_private_section_is_private() {
        let r = parse_cpp("struct S { int a; private: int b; };");
        assert_eq!(sym(&r, "S::a").visibility.as_deref(), Some("pub"));
        assert_eq!(sym(&r, "S::b").visibility.as_deref(), Some("private"));
    }

    #[test]
    fn nested_class_access_does_not_leak_into_its_members() {
        let r = parse_cpp("class A { struct In { int y; }; };");
        assert_eq!(sym(&r, "A::In").visibility.as_deref(), Some("private"));
        assert_eq!(sym(&r, "A::In::y").visibility.as_deref(), Some("pub"));
    }

    #[test]
    fn method_declaration_and_definition() {
        let r = parse_cpp("struct S { void decl(); int def() { if (1) return 1; return 0; } };");
        let decl = sym(&r, "S::decl");
        assert_eq!(decl.kind, SymbolKind::Method);
        assert_eq!(sym_attrs(decl).get("declaration_only"), Some(&true.into()));
        assert_eq!(decl.cyclomatic, None);
        let def = sym(&r, "S::def");
        assert_eq!(def.kind, SymbolKind::Method);
        assert_eq!(sym_attrs(def).get("declaration_only"), None);
        assert_eq!(def.cyclomatic, Some(2));
        assert_eq!(def.signature.as_deref(), Some("int def()"));
    }

    #[test]
    fn ctor_dtor_operator_names_are_stable() {
        let r = parse_cpp(
            "class Foo {\npublic:\n Foo();\n explicit Foo(int);\n ~Foo();\n \
             bool operator==(const Foo&) const;\n Foo& operator = (const Foo&);\n \
             operator bool() const { return true; }\n void* operator new[](unsigned long);\n};",
        );
        let names: Vec<_> = sym(&r, "Foo")
            .children
            .iter()
            .map(|s| s.qualified_name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Foo::Foo",
                "Foo::Foo",
                "Foo::~Foo",
                "Foo::operator==",
                "Foo::operator=",
                "Foo::operator bool",
                "Foo::operator new[]",
            ]
        );
        assert!(
            sym(&r, "Foo")
                .children
                .iter()
                .all(|s| s.kind == SymbolKind::Method)
        );
        assert_eq!(sym(&r, "Foo::operator bool").cyclomatic, Some(1));
    }

    #[test]
    fn defaulted_deleted_virtual_pure() {
        let r = parse_cpp(
            "class B {\npublic:\n virtual ~B() = default;\n B(const B&) = delete;\n virtual void run() = 0;\n};",
        );
        let dtor = sym_attrs(sym(&r, "B::~B"));
        assert_eq!(dtor.get("is_defaulted"), Some(&true.into()));
        assert_eq!(dtor.get("is_virtual"), Some(&true.into()));
        assert_eq!(dtor.get("declaration_only"), None);
        assert_eq!(
            sym_attrs(sym(&r, "B::B")).get("is_deleted"),
            Some(&true.into())
        );
        let run = sym_attrs(sym(&r, "B::run"));
        assert_eq!(run.get("is_pure_virtual"), Some(&true.into()));
        assert_eq!(run.get("declaration_only"), Some(&true.into()));
    }

    #[test]
    fn reference_returning_functions_and_methods_extracted() {
        let r = parse_cpp(
            "int& ref_fn(int& a) { return a; }\nstruct S { int x; int& get() { return x; } };\nint g; int &r = g;",
        );
        assert_eq!(sym(&r, "ref_fn").kind, SymbolKind::Function);
        assert_eq!(sym(&r, "S::get").kind, SymbolKind::Method);
        assert_eq!(sym(&r, "r").kind, SymbolKind::Static);
    }

    #[test]
    fn static_members_are_const_or_static() {
        let r = parse_cpp(
            "struct S { static int count; static constexpr int K = 3; static const int L = 1; int x; };",
        );
        let count = sym(&r, "S::count");
        assert_eq!(count.kind, SymbolKind::Static);
        assert_eq!(sym_attrs(count).get("is_static"), Some(&true.into()));
        assert_eq!(sym(&r, "S::K").kind, SymbolKind::Const);
        assert_eq!(sym(&r, "S::L").kind, SymbolKind::Const);
        assert_eq!(sym(&r, "S::x").kind, SymbolKind::Field);
    }

    #[test]
    fn multiple_member_declarators_each_emitted() {
        let r = parse_cpp("struct S { int a, b; };");
        sym(&r, "S::a");
        sym(&r, "S::b");
    }

    #[test]
    fn scoped_enum_with_qualified_enumerators() {
        let r = parse_cpp("namespace n { enum class Color : int { Red, Green }; }");
        let e = sym(&r, "n::Color");
        assert_eq!(e.kind, SymbolKind::Enum);
        assert_eq!(sym_attrs(e).get("is_scoped"), Some(&true.into()));
        assert_eq!(sym(&r, "n::Color::Red").kind, SymbolKind::Const);
        sym(&r, "n::Color::Green");
    }

    #[test]
    fn unscoped_enum_enumerators_and_nested_enum() {
        let r = parse_cpp("enum Dir { Up, Down };\nclass A { enum struct Mode { On }; };");
        assert_eq!(sym_attrs(sym(&r, "Dir")).get("is_scoped"), None);
        sym(&r, "Dir::Up");
        let mode = sym(&r, "A::Mode");
        assert_eq!(mode.visibility.as_deref(), Some("private"));
        assert_eq!(sym_attrs(mode).get("is_scoped"), Some(&true.into()));
        sym(&r, "A::Mode::On");
    }

    #[test]
    fn using_alias_and_typedef_in_scopes() {
        let r = parse_cpp(
            "namespace n { using Id = int; }\nclass A { using V = int; typedef long T; };",
        );
        assert_eq!(sym(&r, "n::Id").kind, SymbolKind::TypeAlias);
        let v = sym(&r, "A::V");
        assert_eq!(v.kind, SymbolKind::TypeAlias);
        assert_eq!(v.visibility.as_deref(), Some("private"));
        assert_eq!(sym(&r, "A::T").kind, SymbolKind::TypeAlias);
    }

    #[test]
    fn namespace_scope_static_is_private() {
        let r =
            parse_cpp("namespace n { static int helper() { return 0; } int api() { return 1; } }");
        assert_eq!(sym(&r, "n::helper").visibility.as_deref(), Some("private"));
        assert_eq!(sym(&r, "n::api").visibility.as_deref(), Some("pub"));
    }

    #[test]
    fn base_classes_emit_type_use_refs() {
        let r = parse_cpp("class Foo : public Base, private ns::Other { };");
        let types = refs_of(&r, RefContextKind::TypeUse);
        assert!(types.contains(&"Base"), "{types:?}");
        assert!(types.contains(&"Other"), "{types:?}");
        assert!(
            !types.contains(&"Foo"),
            "class name is a definition: {types:?}"
        );
    }

    #[test]
    fn header_guard_and_extern_c_blocks_are_transparent() {
        let r = parse_cpp(
            "#ifndef G_H\n#define G_H\nclass K { public: void m(); };\n\
             extern \"C\" { int cfn() { return 1; } }\n#endif",
        );
        sym(&r, "K::m");
        assert_eq!(sym(&r, "cfn").kind, SymbolKind::Function);
        assert!(flat(&r).iter().all(|s| s.short_name != "G_H"));
    }

    #[test]
    fn access_carries_through_preproc_in_class() {
        let r = parse_cpp("class A {\npublic:\n#ifdef X\n int a;\n#endif\n int b;\n};");
        assert_eq!(sym(&r, "A::a").visibility.as_deref(), Some("pub"));
        assert_eq!(sym(&r, "A::b").visibility.as_deref(), Some("pub"));
    }

    // --- templates, out-of-line definitions, overloads (sutra/529) ---

    fn all<'a>(r: &'a ParseResult, qualified: &str) -> Vec<&'a crate::parser::ExtractedSymbol> {
        flat(r)
            .into_iter()
            .filter(|s| s.qualified_name == qualified)
            .collect()
    }

    #[test]
    fn function_template_unwrapped_with_params() {
        let r = parse_cpp(
            "/** Max. */\ntemplate <typename T,  int N = 3>\nT max(T a, T b) { return a > b ? a : b; }",
        );
        let f = sym(&r, "max");
        assert_eq!(f.kind, SymbolKind::Function);
        assert_eq!(f.start_line, 2);
        assert_eq!(f.docstring.as_deref(), Some("Max."));
        assert_eq!(
            f.signature.as_deref(),
            Some("template<typename T, int N = 3> T max(T a, T b)")
        );
        assert_eq!(
            sym_attrs(f).get("template_params"),
            Some(&"<typename T, int N = 3>".into())
        );
        assert_eq!(f.cyclomatic, Some(2));
    }

    #[test]
    fn class_template_and_member_template() {
        let r = parse_cpp(
            "template<class T> class Box {\npublic:\n template<class U> void put(U u);\n T get() const { return t; }\n T t;\n};",
        );
        let class = sym(&r, "Box");
        assert_eq!(class.kind, SymbolKind::Struct);
        assert_eq!(
            class.signature.as_deref(),
            Some("template<class T> class Box")
        );
        assert_eq!(
            sym_attrs(class).get("template_params"),
            Some(&"<class T>".into())
        );
        let put = sym(&r, "Box::put");
        assert_eq!(put.kind, SymbolKind::Method);
        assert_eq!(put.visibility.as_deref(), Some("pub"));
        let attrs = sym_attrs(put);
        assert_eq!(attrs.get("template_params"), Some(&"<class U>".into()));
        assert_eq!(attrs.get("declaration_only"), Some(&true.into()));
        assert_eq!(
            put.signature.as_deref(),
            Some("template<class U> void put(U u)")
        );
        // Only the template itself carries the header, not its members.
        assert_eq!(sym_attrs(sym(&r, "Box::get")).get("template_params"), None);
    }

    #[test]
    fn specializations_keep_the_primary_name() {
        let r = parse_cpp(
            "template<class T> struct Traits { };\ntemplate<> struct Traits<int> { int x; };\n\
             template<class T> struct Traits<T*> { };\ntemplate<> void f<int>(int) {}",
        );
        let traits = all(&r, "Traits");
        assert_eq!(traits.len(), 3);
        assert_eq!(sym_attrs(traits[0]).get("specialization_args"), None);
        let full = sym_attrs(traits[1]);
        assert_eq!(full.get("specialization_args"), Some(&"<int>".into()));
        assert_eq!(full.get("template_params"), Some(&"<>".into()));
        assert_eq!(
            sym_attrs(traits[2]).get("specialization_args"),
            Some(&"<T*>".into())
        );
        assert_eq!(sym(&r, "Traits::x").kind, SymbolKind::Field);
        let f = sym(&r, "f");
        assert_eq!(f.kind, SymbolKind::Function);
        assert_eq!(
            sym_attrs(f).get("specialization_args"),
            Some(&"<int>".into())
        );
    }

    #[test]
    fn alias_variable_and_concept_templates() {
        let r = parse_cpp(
            "template<class T> using Vec = std::vector<T>;\n\
             template<class T> constexpr T pi = T(3.14);\n\
             template<class T> concept Sized = requires(T t) { t.size(); };",
        );
        let alias = sym(&r, "Vec");
        assert_eq!(alias.kind, SymbolKind::TypeAlias);
        assert_eq!(
            alias.signature.as_deref(),
            Some("template<class T> using Vec = std::vector<T>")
        );
        assert_eq!(sym(&r, "pi").kind, SymbolKind::Const);
        let concept = sym(&r, "Sized");
        assert_eq!(concept.kind, SymbolKind::Trait);
        assert_eq!(
            sym_attrs(concept).get("template_params"),
            Some(&"<class T>".into())
        );
    }

    #[test]
    fn out_of_line_definitions_qualify_and_attach_to_their_class() {
        let r = parse_cpp(
            "namespace ns {\nclass Foo {\n Foo();\n ~Foo();\n int get() const;\n \
             bool operator==(const Foo&) const;\n operator bool() const;\npublic:\n void run();\n};\n\
             Foo::Foo() : n(0) {}\nFoo::~Foo() {}\nint Foo::get() const { if (n) return n; return 0; }\n\
             bool Foo::operator==(const Foo& o) const { return true; }\nFoo::operator bool() const { return true; }\n}\n\
             void ns::Foo::run() {}",
        );
        let class = sym(&r, "ns::Foo");
        for name in [
            "ns::Foo::Foo",
            "ns::Foo::~Foo",
            "ns::Foo::get",
            "ns::Foo::operator==",
            "ns::Foo::operator bool",
            "ns::Foo::run",
        ] {
            let defs: Vec<_> = class
                .children
                .iter()
                .filter(|m| m.qualified_name == name)
                .collect();
            assert_eq!(defs.len(), 2, "{name}: declaration and definition");
            let def = defs[1];
            assert_eq!(def.kind, SymbolKind::Method, "{name}");
            let attrs = sym_attrs(def);
            assert_eq!(attrs.get("out_of_line"), Some(&true.into()), "{name}");
            assert_eq!(attrs.get("declaration_only"), None, "{name}");
        }
        // Access mirrors the in-class declaration.
        let get = &class
            .children
            .iter()
            .filter(|m| m.short_name == "get")
            .collect::<Vec<_>>()[1];
        assert_eq!(get.visibility.as_deref(), Some("private"));
        assert_eq!(get.cyclomatic, Some(2));
        assert_eq!(get.signature.as_deref(), Some("int Foo::get() const"));
        let run = class.children.iter().rfind(|m| m.short_name == "run");
        assert_eq!(run.and_then(|m| m.visibility.as_deref()), Some("pub"));
        // Member initializers are not part of the signature.
        let ctor = class.children.iter().rfind(|m| m.short_name == "Foo");
        assert_eq!(
            ctor.and_then(|m| m.signature.as_deref()),
            Some("Foo::Foo()")
        );
        // Nothing stays behind at namespace level.
        let module = sym(&r, "ns");
        assert!(module.children.iter().all(|s| s.kind != SymbolKind::Method));
        assert!(r.symbols.iter().all(|s| s.kind != SymbolKind::Method));
    }

    #[test]
    fn out_of_line_definition_of_a_header_class_stays_put() {
        let r = parse_cpp("namespace db {\nint Table::size() const { return n; }\n}");
        let def = sym(&r, "db::Table::size");
        assert_eq!(def.kind, SymbolKind::Method);
        assert_eq!(def.short_name, "size");
        assert_eq!(def.visibility.as_deref(), Some("pub"));
        let attrs = sym_attrs(def);
        assert_eq!(attrs.get("out_of_line"), Some(&true.into()));
        assert_eq!(attrs.get("is_const"), Some(&true.into()));
        assert!(
            sym(&r, "db")
                .children
                .iter()
                .any(|s| s.short_name == "size")
        );
    }

    #[test]
    fn class_template_member_defined_out_of_line() {
        let r = parse_cpp(
            "template<class T> struct Box { template<class U> void put(U u); };\n\
             template<class T> template<class U> void Box<T>::put(U u) {}",
        );
        let puts: Vec<_> = sym(&r, "Box")
            .children
            .iter()
            .filter(|m| m.qualified_name == "Box::put")
            .collect();
        assert_eq!(puts.len(), 2);
        let attrs = sym_attrs(puts[1]);
        assert_eq!(attrs.get("out_of_line"), Some(&true.into()));
        assert_eq!(
            attrs.get("template_params"),
            Some(&"<class T> <class U>".into())
        );
        assert_eq!(puts[1].start_line, 2);
        assert_eq!(
            puts[1].signature.as_deref(),
            Some("template<class T> template<class U> void Box<T>::put(U u)")
        );
    }

    #[test]
    fn overloads_share_a_name_with_distinct_signatures() {
        let r = parse_cpp(
            "void log(int x) {}\nvoid log(const char* s) {}\n\
             struct S { int at(int i); int at(int i) const; int at(int i) &&; void f() noexcept; void f(); };\n\
             std::ostream& operator<<(std::ostream& o, const S& s) { return o; }\n\
             std::ostream& operator<<(std::ostream& o, int s) { return o; }",
        );
        for (name, n) in [("log", 2), ("S::at", 3), ("S::f", 2), ("operator<<", 2)] {
            let overloads = all(&r, name);
            assert_eq!(overloads.len(), n, "{name}");
            let mut sigs: Vec<_> = overloads.iter().map(|s| s.signature.as_deref()).collect();
            sigs.sort();
            sigs.dedup();
            assert_eq!(sigs.len(), n, "{name} signatures must differ: {sigs:?}");
        }
        let op = all(&r, "operator<<")[0];
        assert_eq!(op.kind, SymbolKind::Function);
        assert_eq!(op.visibility.as_deref(), Some("pub"));
        let ats = all(&r, "S::at");
        assert_eq!(sym_attrs(ats[1]).get("is_const"), Some(&true.into()));
        assert_eq!(sym_attrs(ats[2]).get("ref_qualifier"), Some(&"&&".into()));
    }

    #[test]
    fn method_specifier_attrs() {
        let r = parse_cpp(
            "class D : public B {\npublic:\n explicit D(int);\n void run() override;\n \
             virtual void stop() final;\n static inline int count();\n \
             constexpr int c() const noexcept { return 1; }\n consteval int e() { return 2; }\n \
             void g() noexcept(false);\n D& operator=(const D&) & = default;\n D(D&&) = delete;\n \
             virtual void p() const = 0;\n};",
        );
        let a = |name: &str| sym_attrs(sym(&r, name));
        assert_eq!(a("D::D").get("is_explicit"), Some(&true.into()));
        assert_eq!(a("D::run").get("is_override"), Some(&true.into()));
        assert_eq!(a("D::run").get("is_virtual"), None);
        let stop = a("D::stop");
        assert_eq!(stop.get("is_virtual"), Some(&true.into()));
        assert_eq!(stop.get("is_final"), Some(&true.into()));
        let count = a("D::count");
        assert_eq!(count.get("is_static"), Some(&true.into()));
        assert_eq!(count.get("is_inline"), Some(&true.into()));
        let c = a("D::c");
        assert_eq!(c.get("is_constexpr"), Some(&true.into()));
        assert_eq!(c.get("is_const"), Some(&true.into()));
        assert_eq!(c.get("is_noexcept"), Some(&true.into()));
        assert_eq!(a("D::e").get("is_consteval"), Some(&true.into()));
        assert_eq!(a("D::g").get("is_noexcept"), None);
        let assign = a("D::operator=");
        assert_eq!(assign.get("is_defaulted"), Some(&true.into()));
        assert_eq!(assign.get("ref_qualifier"), Some(&"&".into()));
        let deleted: Vec<_> = all(&r, "D::D").into_iter().map(sym_attrs).collect();
        assert_eq!(deleted[1].get("is_deleted"), Some(&true.into()));
        let p = a("D::p");
        assert_eq!(p.get("is_pure_virtual"), Some(&true.into()));
        assert_eq!(p.get("is_const"), Some(&true.into()));
    }

    #[test]
    fn trailing_return_type_in_signature() {
        let r = parse_cpp("auto f() -> int { return 1; }\nstruct S { auto g() const -> int; };");
        assert_eq!(sym(&r, "f").signature.as_deref(), Some("auto f() -> int"));
        assert_eq!(
            sym(&r, "S::g").signature.as_deref(),
            Some("auto g() const -> int")
        );
    }

    #[test]
    fn lambdas_are_not_symbols() {
        let r = parse_cpp(
            "auto add = [](int a, int b) { struct L { int x; }; return a + b; };\n\
             void run() { auto f = [&]() { return 1; }; f(); }",
        );
        let names: Vec<_> = flat(&r).iter().map(|s| s.qualified_name.as_str()).collect();
        assert_eq!(names, ["add", "run"]);
    }

    // --- References: qualifiers, receivers, construction, locals ----------

    fn the_ref<'a>(r: &'a ParseResult, name: &str) -> &'a crate::parser::ExtractedRef {
        let found: Vec<_> = r.references.iter().filter(|x| x.name == name).collect();
        assert_eq!(
            found.len(),
            1,
            "expected one ref named {name}: {:?}",
            r.references
        );
        found[0]
    }

    #[test]
    fn qualified_call_splits_name_and_qualifier() {
        let r = parse_cpp(
            "void f() { ns::g(); ::h(); ::top::k(); a::b::c(); Foo::make<int>(); Bar<int>::build(); }",
        );
        for (name, qualifier) in [
            ("g", "ns"),
            ("h", "::"),
            ("k", "::top"),
            ("c", "a::b"),
            ("make", "Foo"),
            ("build", "Bar"),
        ] {
            let x = the_ref(&r, name);
            assert_eq!(x.context_kind, RefContextKind::Call, "{name}");
            assert_eq!(x.qualifier.as_deref(), Some(qualifier), "{name}");
            assert_eq!(x.receiver, None, "{name}");
        }
        // Namespace segments are the qualifier, never refs of their own.
        assert!(
            r.references
                .iter()
                .all(|x| !["ns", "a", "b", "Foo", "top"].contains(&x.name.as_str()))
        );
    }

    #[test]
    fn qualified_type_carries_qualifier() {
        let r = parse_cpp("void f(std::vector<Item> v, ::Glob g) {}");
        let vector = the_ref(&r, "vector");
        assert_eq!(vector.context_kind, RefContextKind::TypeUse);
        assert_eq!(vector.qualifier.as_deref(), Some("std"));
        assert_eq!(the_ref(&r, "Glob").qualifier.as_deref(), Some("::"));
        let item = the_ref(&r, "Item");
        assert_eq!(item.context_kind, RefContextKind::TypeUse);
        assert_eq!(item.qualifier, None);
    }

    #[test]
    fn member_calls_record_receiver() {
        let r = parse_cpp(
            "void f() { obj.m(); p->n(); this->x = 1; a.b().c(); obj.template get<0>(); }",
        );
        for (name, kind, receiver) in [
            ("m", RefContextKind::Call, "obj"),
            ("n", RefContextKind::Call, "p"),
            ("x", RefContextKind::FieldAccess, "this"),
            ("b", RefContextKind::Call, "a"),
            ("c", RefContextKind::Call, ""),
            ("get", RefContextKind::Call, "obj"),
        ] {
            let x = the_ref(&r, name);
            assert_eq!(x.context_kind, kind, "{name}");
            assert_eq!(x.receiver.as_deref(), Some(receiver), "{name}");
            assert_eq!(x.qualifier, None, "{name}");
        }
    }

    #[test]
    fn construction_forms() {
        let r = parse_cpp(
            "void f() { auto q = new Heap(1); Braced a{1}; Parens b(2); auto c = Literal{3}; \
             ns::Widget w{4}; Plain d; }",
        );
        for name in ["Heap", "Braced", "Parens", "Literal", "Widget"] {
            assert_eq!(
                the_ref(&r, name).context_kind,
                RefContextKind::Construction,
                "{name}"
            );
        }
        assert_eq!(the_ref(&r, "Widget").qualifier.as_deref(), Some("ns"));
        assert_eq!(the_ref(&r, "Plain").context_kind, RefContextKind::TypeUse);
    }

    #[test]
    fn template_arguments_and_casts_are_type_uses() {
        let r = parse_cpp(
            "void f() { auto e = std::make_unique<Made>(5); auto s = static_cast<Cast>(e); \
             auto t = (CStyle)e; }",
        );
        for name in ["Made", "Cast", "CStyle"] {
            assert_eq!(
                the_ref(&r, name).context_kind,
                RefContextKind::TypeUse,
                "{name}"
            );
        }
        assert_eq!(the_ref(&r, "make_unique").qualifier.as_deref(), Some("std"));
        assert!(r.references.iter().all(|x| x.name != "static_cast"));
    }

    #[test]
    fn definition_names_are_not_refs() {
        let r = parse_cpp(
            "template <typename T, class U = int> class Box : public Base { \
             public: Box(int a); ~Box(); Box& operator=(const Box&); T val; };\n\
             Box::~Box() {}\nusing Alias = Box;\nnamespace ns { void free_fn(); }",
        );
        let names: Vec<&str> = r.references.iter().map(|x| x.name.as_str()).collect();
        for def in ["Alias", "U", "free_fn", "operator=", "a", "val"] {
            assert!(!names.contains(&def), "{def} in {names:?}");
        }
        // Uses remain: the base class, `Box&`/`const Box&`, `Alias = Box`.
        assert!(refs_of(&r, RefContextKind::TypeUse).contains(&"Base"));
        assert_eq!(
            names.iter().filter(|n| **n == "Box").count(),
            3,
            "{names:?}"
        );
        // `T` is declared once (not a ref) and used once (a local ref).
        assert_eq!(names.iter().filter(|n| **n == "T").count(), 1);
    }

    #[test]
    fn scoped_bindings_are_local() {
        let r = parse_cpp(
            "template <typename T> T apply(T x, Fn cb) {\n\
               cb();\n\
               auto lam = [cb, n = 1](int z) { cb(); return z; };\n\
               lam();\n\
               auto [first, second] = pair();\n\
               first();\n\
               for (auto& each : all) { each(); }\n\
               global();\n\
               return T{};\n\
             }",
        );
        let local = |name: &str| {
            r.references
                .iter()
                .filter(|x| x.name == name)
                .all(|x| x.resolved_local_target.as_deref() == Some(LOCAL_BINDING_SENTINEL))
        };
        for name in ["cb", "lam", "first", "each", "T"] {
            assert!(
                r.references.iter().any(|x| x.name == name),
                "{name} missing"
            );
            assert!(local(name), "{name} not local: {:?}", r.references);
        }
        for name in ["global", "pair", "Fn"] {
            assert_eq!(the_ref(&r, name).resolved_local_target, None, "{name}");
        }
    }

    #[test]
    fn bindings_do_not_leak_out_of_scope() {
        let r = parse_cpp(
            "void proto(int g);\nvoid a(int h) {}\nvoid b() { { auto k = 1; } g(); h(); k(); }\n\
             template <typename V> struct S {};\nV make();",
        );
        for name in ["g", "h", "k", "V"] {
            assert_eq!(the_ref(&r, name).resolved_local_target, None, "{name}");
        }
    }

    #[test]
    fn qualified_name_is_never_local() {
        let r = parse_cpp("void f(int g) { ns::g(); obj.g(); }");
        assert!(
            r.references
                .iter()
                .all(|x| x.resolved_local_target.is_none())
        );
    }

    // --- test macros and FFI flags (sutra/531) ---

    #[test]
    fn gtest_macros_named_suite_dot_test() {
        let r = parse_cpp(
            "TEST(Suite, Name) { int x = 1; }\n\
             TEST_F(Fix, Runs) {}\n\
             TEST_P(Param, Each) {}\n\
             TYPED_TEST(Typed, Works) {}\n\
             TYPED_TEST_P(TypedP, Works) {}",
        );
        for name in [
            "Suite.Name",
            "Fix.Runs",
            "Param.Each",
            "Typed.Works",
            "TypedP.Works",
        ] {
            let s = sym(&r, name);
            assert_eq!(s.kind, SymbolKind::Function, "{name}");
            assert_ne!(s.flags & FLAG_TEST, 0, "{name}");
        }
        assert!(flat(&r).iter().all(|s| !s.short_name.starts_with("TEST")));
        assert_eq!(
            sym(&r, "Suite.Name").signature.as_deref(),
            Some("TEST(Suite, Name)")
        );
    }

    #[test]
    fn catch2_and_doctest_string_names() {
        let src = "// leads\nTEST_CASE(\"does x\", \"[tag][slow]\") {\n  SECTION(\"s\") { if (a) {} }\n}\n\
                   TEST_CASE_METHOD(Fix, \"does y\") {}\n\
                   TEST_CASE_FIXTURE(Fix, \"does z\") { SUBCASE(\"sub\") {} }\n\
                   SCENARIO(\"story\") {}\n\
                   int after() { return 0; }";
        let r = parse_cpp(src);
        let x = sym(&r, "does x");
        assert_ne!(x.flags & FLAG_TEST, 0);
        // The span runs from the macro call through the separately-parsed body.
        assert_eq!((x.start_line, x.end_line), (2, 4));
        assert_eq!(
            x.signature.as_deref(),
            Some("TEST_CASE(\"does x\", \"[tag][slow]\")")
        );
        assert_eq!(x.docstring.as_deref(), Some("leads"));
        assert_eq!(x.cyclomatic, Some(2));
        for name in ["Fix.does y", "Fix.does z", "story"] {
            assert_ne!(sym(&r, name).flags & FLAG_TEST, 0, "{name}");
        }
        assert_eq!(sym(&r, "after").flags & FLAG_TEST, 0);
        // SECTION / SUBCASE are not symbols.
        assert!(
            flat(&r)
                .iter()
                .all(|s| s.short_name != "s" && s.short_name != "sub")
        );
    }

    #[test]
    fn test_case_without_return_type_or_strings() {
        // Hyprland's `TEST_CASE(name) {` — no type node at all.
        let r = parse_cpp("TEST_CASE(name) { }");
        assert_ne!(sym(&r, "name").flags & FLAG_TEST, 0);
    }

    #[test]
    fn test_macros_inside_namespaces_qualify() {
        let r = parse_cpp("namespace leveldb { TEST(Env, Read) {} TEST_CASE(\"str\") {} }");
        sym(&r, "leveldb::Env.Read");
        sym(&r, "leveldb::str");
    }

    #[test]
    fn non_macro_call_statement_is_not_a_test() {
        let r = parse_cpp("void f() { TEST_CASE(\"x\"); { } }\nFOO(\"y\") { }");
        assert_eq!(flat(&r).len(), 1);
        sym(&r, "f");
    }

    #[test]
    fn test_line_ranges_cover_test_macros_only() {
        let src = "int prod() { return 1; }\nTEST(A, B) {\n}\nTEST_CASE(\"c\")\n{\n}\nint more() { return 2; }\n";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&CppAdapter.grammar()).unwrap();
        let tree = parser.parse(src, None).unwrap();
        let ctx = ParseContext {
            source: src.as_bytes(),
            tree: &tree,
            file_path: "src/a.cpp",
        };
        assert_eq!(CppAdapter.test_line_ranges(&ctx), vec![(2, 3), (4, 6)]);
    }

    #[test]
    fn extern_c_flags_ffi_entry() {
        let r = parse_cpp(
            "extern \"C\" void single() {}\n\
             extern \"C\" {\n void block() {}\n static void hidden() {}\n}\n\
             extern \"C++\" { void cxx() {} }\n\
             void plain() {}",
        );
        assert_ne!(sym(&r, "single").flags & FLAG_FFI_ENTRY, 0);
        assert_ne!(sym(&r, "block").flags & FLAG_FFI_ENTRY, 0);
        assert_eq!(sym(&r, "block").visibility.as_deref(), Some("pub"));
        assert_eq!(sym(&r, "hidden").flags & FLAG_FFI_ENTRY, 0);
        assert_eq!(sym(&r, "cxx").flags & FLAG_FFI_ENTRY, 0);
        assert_eq!(sym(&r, "plain").flags & FLAG_FFI_ENTRY, 0);
    }

    #[test]
    fn namespace_scope_prototypes_are_declaration_only() {
        let r = parse_cpp(
            "namespace Config::Actions {\n\
             ActionResult focus(PHLWINDOW window);\n\
             static int hidden();\n\
             int a(), b = 2;\n\
             template<class T> T pick(T t);\n\
             }\n\
             extern int g;\n\
             void top();",
        );
        let focus = sym(&r, "Config::Actions::focus");
        assert_eq!(focus.kind, SymbolKind::Function);
        assert_eq!(focus.visibility.as_deref(), Some("pub"));
        assert_eq!(focus.cyclomatic, None);
        assert_eq!(
            focus.signature.as_deref(),
            Some("ActionResult focus(PHLWINDOW window)")
        );
        let attrs = sym_attrs(focus);
        assert_eq!(attrs.get("declaration_only"), Some(&true.into()));
        assert_eq!(attrs.get("out_of_line"), None);
        assert_eq!(
            sym(&r, "Config::Actions::hidden").visibility.as_deref(),
            Some("private")
        );
        assert_eq!(sym(&r, "Config::Actions::a").kind, SymbolKind::Function);
        assert_eq!(sym(&r, "Config::Actions::b").kind, SymbolKind::Static);
        let pick = sym_attrs(sym(&r, "Config::Actions::pick"));
        assert_eq!(pick.get("template_params"), Some(&"<class T>".into()));
        assert_eq!(pick.get("declaration_only"), Some(&true.into()));
        assert_eq!(sym(&r, "top").kind, SymbolKind::Function);
        assert!(flat(&r).iter().all(|s| s.short_name != "g"));
    }

    #[test]
    fn extern_c_prototype_is_ffi_entry() {
        let r = parse_cpp("extern \"C\" int api(void);");
        let api = sym(&r, "api");
        assert_ne!(api.flags & FLAG_FFI_ENTRY, 0);
        assert_eq!(sym_attrs(api).get("declaration_only"), Some(&true.into()));
    }
}
