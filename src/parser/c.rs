use crate::error::Result;
use crate::parser::adapter::{ParseContext, node_text};
use crate::parser::{
    ExtractedImport, ExtractedRef, ExtractedSymbol, ParseResult, RefContextKind, SymbolKind,
    complexity, structural_hash,
};
use tree_sitter::{Node, TreeCursor};

pub fn parse(ctx: &ParseContext) -> Result<ParseResult> {
    parse_dialect(ctx, Dialect::C)
}

/// Parse a tree from either grammar through the shared C extractors.
pub(super) fn parse_dialect(ctx: &ParseContext, dialect: Dialect) -> Result<ParseResult> {
    let root = ctx.tree.root_node();
    let parsed_ok = !root.has_error();
    let src = ctx.source;
    let file_path = ctx.file_path;

    let symbols = collect_symbols(root, src, file_path, dialect);

    let references = match dialect {
        Dialect::C => {
            let mut references = Vec::new();
            collect_references(&mut references, root, src);
            references
        }
        Dialect::Cpp => super::cpp::collect_references(root, src),
    };

    let mut imports = collect_includes(root, src);
    if dialect == Dialect::Cpp {
        super::cpp::collect_usings(root, src, &mut imports);
    }

    Ok(ParseResult {
        file_path: file_path.to_string(),
        language: dialect.language_id().to_string(),
        symbols,
        references,
        imports,
        parsed_ok,
        line_count: std::str::from_utf8(src)
            .map(|s| s.lines().count())
            .unwrap_or(0),
    })
}

/// Which grammar produced the tree. The C++ adapter reuses this module's
/// extraction for the C subset (sutra/525 "Layering"); the dialect carries the
/// few things that differ — the language id handed to complexity scoring and
/// the test-file naming conventions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dialect {
    C,
    Cpp,
}

impl Dialect {
    pub(super) fn language_id(self) -> &'static str {
        match self {
            Dialect::C => "c",
            Dialect::Cpp => "cpp",
        }
    }

    /// Whether a lowercased file name carries this dialect's test-file suffix.
    fn has_test_suffix(self, lower_file_name: &str) -> bool {
        match self {
            Dialect::C => lower_file_name.ends_with("_test.c"),
            Dialect::Cpp => super::cpp::has_test_suffix(lower_file_name),
        }
    }
}

// ---------------------------------------------------------------------------
// Conditional-directive fallback
// ---------------------------------------------------------------------------

/// `source` with every conditional directive line (`#if`, `#ifdef`, `#ifndef`,
/// `#elif`, `#elifdef`, `#elifndef`, `#else`, `#endif`, continuations
/// included) overwritten by spaces, or `None` when it has none.
///
/// tree-sitter parses a conditional as a block of whole declarations or
/// statements, so one that splits a construct — `#if` inside a constructor's
/// mem-initializer list (leveldb `env_posix.cc`) — wraps everything after it
/// in an ERROR node and the file yields no symbols (sutra/551). With the
/// directives gone every branch reads as live code, which is valid far more
/// often than the conditional itself. It is also wrong sometimes, so it is a
/// fallback the parser pool takes only when it yields more symbols, never the
/// primary parse.
///
/// One way it is wrong is handled here: alternative branches that each open
/// (or close) a brace, like two function heads sharing one body
/// (`#if A\nTEST(T, DISABLED_X) {\n#else\nTEST(T, X) {\n#endif`, googlemock
/// `gmock-matchers-comparisons_test.cc`). Both live leaves a `{` unmatched,
/// and the enclosing namespace becomes one ERROR (sutra/556). Of the branches
/// in a conditional whose braces do not balance, only the first stays live;
/// the others are blanked whole, nested conditionals included. Balanced
/// branches all stay live.
///
/// Length-preserving and ASCII-only, like `cpp::blank_macros`, so
/// node offsets stay valid against the original source.
pub(super) fn blank_conditional_directives(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut out: Option<Vec<u8>> = None;
    // Per open conditional: the finished branch bodies, and where the
    // current one starts.
    let mut groups: Vec<(Vec<(usize, usize)>, usize)> = Vec::new();
    let mut line_start = 0;
    while line_start < bytes.len() {
        let mut end = line_end(bytes, line_start);
        let hash = skip_blanks(bytes, line_start, end);
        let directive = (bytes.get(hash) == Some(&b'#'))
            .then(|| conditional_directive(bytes, hash + 1, end))
            .flatten();
        if let Some(directive) = directive {
            // A trailing backslash continues the directive onto the next line.
            while end < bytes.len() && continues(bytes, hash, end) {
                end = line_end(bytes, end + 1);
            }
            let buf = out.get_or_insert_with(|| bytes.to_vec());
            blank(&mut buf[hash..end]);
            let body = (end + 1).min(bytes.len());
            match directive {
                Conditional::Open => groups.push((Vec::new(), body)),
                Conditional::Alternative => {
                    if let Some((branches, current)) = groups.last_mut() {
                        branches.push((*current, line_start));
                        *current = body;
                    }
                }
                Conditional::Close => {
                    if let Some((mut branches, current)) = groups.pop() {
                        branches.push((current, line_start));
                        blank_unbalanced_alternatives(buf, &branches);
                    }
                }
            }
        }
        line_start = end + 1;
    }
    out.map(|buf| {
        // Every byte overwritten was part of a line or branch we blanked
        // whole, so any multi-byte character went with it entirely.
        String::from_utf8(buf).expect("invariant: whole lines were blanked")
    })
}

/// Blank every branch body in `branches` whose braces do not balance, except
/// the first such branch.
fn blank_unbalanced_alternatives(buf: &mut [u8], branches: &[(usize, usize)]) {
    let unbalanced: Vec<(usize, usize)> = branches
        .iter()
        .copied()
        .filter(|&(start, end)| brace_delta(&buf[start..end]) != 0)
        .collect();
    for &(start, end) in unbalanced.iter().skip(1) {
        blank(&mut buf[start..end]);
    }
}

/// Overwrite `bytes` with spaces, keeping line breaks.
fn blank(bytes: &mut [u8]) {
    bytes
        .iter_mut()
        .filter(|b| !matches!(b, b'\n' | b'\r'))
        .for_each(|b| *b = b' ');
}

/// Count of `{` minus count of `}` in `code`, skipping comments, string and
/// character literals, and directive lines. Raw strings and digit separators
/// (`1'000`) are recognized; an unterminated literal runs to the line end.
fn brace_delta(code: &[u8]) -> isize {
    let mut delta = 0;
    let mut i = 0;
    let mut line_begin = true;
    while i < code.len() {
        let b = code[i];
        let next = code.get(i + 1).copied();
        match b {
            b'\n' => line_begin = true,
            b' ' | b'\t' | b'\r' => {}
            b'#' if line_begin => {
                let mut end = line_end(code, i);
                while end < code.len() && continues(code, i, end) {
                    end = line_end(code, end + 1);
                }
                i = end;
                continue;
            }
            b'/' if next == Some(b'/') => {
                i = line_end(code, i);
                continue;
            }
            b'/' if next == Some(b'*') => {
                i = code[i + 2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map_or(code.len(), |p| i + 2 + p + 2);
                line_begin = false;
                continue;
            }
            b'"' if i > 0 && code[i - 1] == b'R' => {
                i = raw_string_end(code, i);
                line_begin = false;
                continue;
            }
            b'"' | b'\'' if !(b == b'\'' && i > 0 && code[i - 1].is_ascii_digit()) => {
                i = quoted_end(code, i);
                line_begin = false;
                continue;
            }
            b'{' => delta += 1,
            b'}' => delta -= 1,
            _ => {}
        }
        if !matches!(b, b'\n' | b' ' | b'\t' | b'\r') {
            line_begin = false;
        }
        i += 1;
    }
    delta
}

/// Index just past the literal quoted by `code[open]`, honouring `\`
/// escapes, or the line end when it is unterminated.
fn quoted_end(code: &[u8], open: usize) -> usize {
    let quote = code[open];
    let mut i = open + 1;
    while i < code.len() {
        match code[i] {
            b'\\' => i += 2,
            b'\n' => return i,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    code.len()
}

/// Index just past the raw string `R"delim(...)delim"` whose `"` is at
/// `open`, or `code.len()` when it is unterminated.
fn raw_string_end(code: &[u8], open: usize) -> usize {
    let Some(paren) = code[open..].iter().position(|&b| b == b'(') else {
        return code.len();
    };
    let delim = &code[open + 1..open + paren];
    let mut closing = Vec::with_capacity(delim.len() + 2);
    closing.push(b')');
    closing.extend_from_slice(delim);
    closing.push(b'"');
    code[open + paren..]
        .windows(closing.len())
        .position(|w| w == closing.as_slice())
        .map_or(code.len(), |p| open + paren + p + closing.len())
}

/// Index of the `\n` ending the line that starts at `start`, or `len`.
fn line_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |p| start + p)
}

/// Whether the line `start..end` ends in a backslash (before any `\r`).
pub(super) fn continues(bytes: &[u8], start: usize, end: usize) -> bool {
    let line = bytes[start..end]
        .strip_suffix(b"\r")
        .unwrap_or(&bytes[start..end]);
    line.last() == Some(&b'\\')
}

pub(super) fn skip_blanks(bytes: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

/// A conditional directive's role in its group.
#[derive(Clone, Copy)]
enum Conditional {
    /// `#if`, `#ifdef`, `#ifndef`.
    Open,
    /// `#elif`, `#elifdef`, `#elifndef`, `#else`.
    Alternative,
    /// `#endif`.
    Close,
}

/// The role of the directive named after a `#` at `start`, if it opens,
/// continues or closes a conditional.
fn conditional_directive(bytes: &[u8], start: usize, end: usize) -> Option<Conditional> {
    let name_start = skip_blanks(bytes, start, end);
    let name_end = bytes[name_start..end]
        .iter()
        .position(|b| !b.is_ascii_alphabetic())
        .map_or(end, |p| name_start + p);
    match &bytes[name_start..name_end] {
        b"if" | b"ifdef" | b"ifndef" => Some(Conditional::Open),
        b"elif" | b"elifdef" | b"elifndef" | b"else" => Some(Conditional::Alternative),
        b"endif" => Some(Conditional::Close),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Symbol flags
// ---------------------------------------------------------------------------

pub const FLAG_TEST: u32 = 0x01;
pub const FLAG_FFI_ENTRY: u32 = 0x04;

pub(super) fn extract_flags(file_path: &str, name: &str, node: Node, dialect: Dialect) -> u32 {
    let mut flags = 0u32;

    if is_test_file(file_path, dialect) {
        flags |= FLAG_TEST;
    }

    if name.starts_with("test_") {
        flags |= FLAG_TEST;
    }

    let mut sib = node.prev_sibling();
    while let Some(s) = sib {
        match s.kind() {
            "attribute_specifier" | "attribute_declaration" => {
                flags |= FLAG_FFI_ENTRY;
            }
            "comment" => {}
            _ => break,
        }
        sib = s.prev_sibling();
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "attribute_specifier" || child.kind() == "attribute_declaration" {
            flags |= FLAG_FFI_ENTRY;
        }
    }

    flags
}

/// Whether `path` is C test code for constraint purposes: the unity/check-style
/// file-naming conventions [`is_test_file`] knows, plus any `test/` or `tests/`
/// directory. Split for the same reason as Python's — `is_test_file` drives
/// symbol `FLAG_TEST`, and a directory is a weaker claim than a file name
/// (sutra/295).
pub fn is_test_path(path: &str) -> bool {
    is_test_path_for(path, Dialect::C)
}

pub(super) fn is_test_path_for(path: &str, dialect: Dialect) -> bool {
    is_test_file(path, dialect) || crate::parser::adapter::path_in_test_dir(path)
}

fn is_test_file(path: &str, dialect: Dialect) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let lower = file_name.to_ascii_lowercase();
    dialect.has_test_suffix(&lower)
        || lower.starts_with("test_")
        || path.contains("/tests/")
        || path.starts_with("tests/")
}

fn is_header_guard(name: &str) -> bool {
    name.ends_with("_H")
        || name.ends_with("_H_")
        || name.ends_with("_INCLUDED")
        || name.ends_with("_INCLUDED_")
}

// ---------------------------------------------------------------------------
// Symbol extraction
// ---------------------------------------------------------------------------

fn collect_symbols(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
) -> Vec<ExtractedSymbol> {
    if dialect == Dialect::Cpp {
        return super::cpp::collect_symbols(node, src, file_path);
    }
    let mut symbols = Vec::new();
    collect_children(node, src, file_path, dialect, &mut symbols);
    symbols
}

fn collect_children(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
    symbols: &mut Vec<ExtractedSymbol>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        // Include guards wrap whole headers; conditional blocks add no scope.
        if is_preproc_block(child.kind()) {
            collect_children(child, src, file_path, dialect, symbols);
        } else {
            collect_symbol(child, src, file_path, dialect, symbols);
        }
    }
}

/// `#if`/`#ifdef`/`#else`/`#elif` blocks, whose children are top-level
/// declarations of the enclosing scope.
pub(super) fn is_preproc_block(kind: &str) -> bool {
    matches!(
        kind,
        "preproc_ifdef" | "preproc_if" | "preproc_else" | "preproc_elif" | "preproc_elifdef"
    )
}

/// Extract the symbols one top-level C-subset node defines. The C++ walker
/// calls this for every node it has no C++-specific handling for, so shared
/// syntax goes through one code path in both dialects.
pub(super) fn collect_symbol(
    child: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
    symbols: &mut Vec<ExtractedSymbol>,
) {
    match child.kind() {
        "function_definition" => {
            if let Some(sym) = extract_function(child, src, file_path, dialect) {
                symbols.push(sym);
            }
        }
        "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier"
            if child.child_by_field_name("body").is_some() =>
        {
            if let Some(sym) = extract_type_specifier(child, src, file_path, dialect, None) {
                symbols.push(sym);
            }
        }
        "type_definition" => {
            if let Some(type_node) = child.child_by_field_name("type") {
                let has_name = type_node.child_by_field_name("name").is_some();
                let has_body = type_node.child_by_field_name("body").is_some();
                if has_name
                    && has_body
                    && let Some(sym) =
                        extract_type_specifier(type_node, src, file_path, dialect, Some(child))
                {
                    symbols.push(sym);
                }
            }
            collect_typedef_declarators(child, src, symbols);
        }
        "declaration" => {
            if let Some(type_node) = child.child_by_field_name("type")
                && type_node.child_by_field_name("body").is_some()
                && let Some(sym) =
                    extract_type_specifier(type_node, src, file_path, dialect, Some(child))
            {
                symbols.push(sym);
            }
            if !has_specifier(child, src, "extern") {
                collect_var_declarators(child, src, file_path, dialect, symbols);
            }
        }
        "preproc_function_def" => {
            if let Some(sym) = extract_macro(child, src, file_path, dialect) {
                symbols.push(sym);
            }
        }
        "preproc_def" => {
            if let Some(sym) = extract_const_define(child, src, file_path, dialect) {
                symbols.push(sym);
            }
        }
        _ => {}
    }
}

/// A bodied struct/class/union/enum specifier. C keeps its field-only struct
/// and bare enum (and, as before, ignores unions); C++ routes records through
/// the class extractor so members, methods and access sections come along.
pub(super) fn extract_type_specifier(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
    doc_anchor: Option<Node>,
) -> Option<ExtractedSymbol> {
    match (dialect, node.kind()) {
        (_, "enum_specifier") => {
            let sym = extract_enum(node, src, doc_anchor)?;
            Some(match dialect {
                Dialect::C => sym,
                Dialect::Cpp => super::cpp::with_enumerators(sym, node, src),
            })
        }
        (Dialect::C, "struct_specifier") => extract_struct(node, src, doc_anchor),
        (Dialect::Cpp, "struct_specifier" | "class_specifier" | "union_specifier") => {
            super::cpp::extract_class(node, src, file_path, doc_anchor)
        }
        _ => None,
    }
}

fn extract_function(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
) -> Option<ExtractedSymbol> {
    let declarator = node.child_by_field_name("declarator")?;
    let func_decl = find_function_declarator(declarator)?;
    let name_decl = func_decl.child_by_field_name("declarator")?;
    let name = find_name_in_declarator(name_decl, src)?;
    let name_ident = find_name_node_in_declarator(name_decl);
    let sh = Some(structural_hash::compute(
        node,
        src,
        name_ident.map(|n| (n.start_byte(), n.end_byte())),
    ));

    let visibility = extract_visibility(node, src);
    let docstring = extract_docstring(node, src);
    let signature = build_fn_signature(node, src);
    let signature_hash = signature
        .as_ref()
        .map(|s| blake3::hash(s.as_bytes()).to_hex().to_string());
    let language_attrs = extract_fn_language_attrs(node, src, declarator);
    let flags = extract_flags(file_path, &name, node, dialect);

    let (cyclomatic, cognitive) = if let Some(body) = node.child_by_field_name("body") {
        (
            Some(complexity::cyclomatic(body, src, dialect.language_id())),
            Some(complexity::cognitive(body, src, dialect.language_id())),
        )
    } else {
        (Some(1), Some(0))
    };

    Some(ExtractedSymbol {
        qualified_name: name.clone(),
        short_name: name,
        kind: SymbolKind::Function,
        signature,
        signature_hash,
        structural_hash: sh,
        visibility,
        start_line: node.start_position().row + 1,
        start_col: node.start_position().column,
        end_line: node.end_position().row + 1,
        end_col: node.end_position().column,
        children: vec![],
        parent_symbol_id: None,
        docstring,
        cyclomatic,
        cognitive,
        flags,
        language_attrs,
    })
}

fn extract_struct(node: Node, src: &[u8], doc_anchor: Option<Node>) -> Option<ExtractedSymbol> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, src).to_string();
    let docstring = extract_docstring(doc_anchor.unwrap_or(node), src);
    let sh = Some(structural_hash::compute(
        node,
        src,
        Some((name_node.start_byte(), name_node.end_byte())),
    ));

    let children = node
        .child_by_field_name("body")
        .map(|body| extract_struct_fields(body, src, &name))
        .unwrap_or_default();

    Some(ExtractedSymbol {
        qualified_name: name.clone(),
        short_name: name,
        kind: SymbolKind::Struct,
        signature: None,
        signature_hash: None,
        structural_hash: sh,
        visibility: Some("pub".to_string()),
        start_line: node.start_position().row + 1,
        start_col: node.start_position().column,
        end_line: node.end_position().row + 1,
        end_col: node.end_position().column,
        children,
        parent_symbol_id: None,
        docstring,
        cyclomatic: None,
        cognitive: None,
        flags: 0,
        language_attrs: None,
    })
}

fn extract_struct_fields(body: Node, src: &[u8], struct_name: &str) -> Vec<ExtractedSymbol> {
    let mut fields = Vec::new();
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if child.kind() != "field_declaration" {
            continue;
        }
        let Some(field_name) = find_field_identifier(child, src) else {
            continue;
        };
        let type_text = child.child_by_field_name("type").map(|t| node_text(t, src));
        let signature = type_text.map(|t| format!("{t} {field_name}"));
        let signature_hash = signature
            .as_ref()
            .map(|s| blake3::hash(s.as_bytes()).to_hex().to_string());
        let docstring = extract_docstring(child, src);

        let field_ident = find_field_identifier_node(child);
        let sh = Some(structural_hash::compute(
            child,
            src,
            field_ident.map(|n| (n.start_byte(), n.end_byte())),
        ));

        fields.push(ExtractedSymbol {
            qualified_name: format!("{struct_name}::{field_name}"),
            short_name: field_name,
            kind: SymbolKind::Field,
            signature,
            signature_hash,
            structural_hash: sh,
            visibility: Some("pub".to_string()),
            start_line: child.start_position().row + 1,
            start_col: child.start_position().column,
            end_line: child.end_position().row + 1,
            end_col: child.end_position().column,
            children: vec![],
            parent_symbol_id: None,
            docstring,
            cyclomatic: None,
            cognitive: None,
            flags: 0,
            language_attrs: None,
        });
    }
    fields
}

fn find_field_identifier(node: Node, src: &[u8]) -> Option<String> {
    find_field_identifier_node(node).map(|n| node_text(n, src).to_string())
}

fn find_field_identifier_node(node: Node) -> Option<Node> {
    if node.kind() == "field_identifier" {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(n) = find_field_identifier_node(child) {
            return Some(n);
        }
    }
    None
}

fn extract_enum(node: Node, src: &[u8], doc_anchor: Option<Node>) -> Option<ExtractedSymbol> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, src).to_string();
    let docstring = extract_docstring(doc_anchor.unwrap_or(node), src);
    let sh = Some(structural_hash::compute(
        node,
        src,
        Some((name_node.start_byte(), name_node.end_byte())),
    ));

    Some(ExtractedSymbol {
        qualified_name: name.clone(),
        short_name: name,
        kind: SymbolKind::Enum,
        signature: None,
        signature_hash: None,
        structural_hash: sh,
        visibility: Some("pub".to_string()),
        start_line: node.start_position().row + 1,
        start_col: node.start_position().column,
        end_line: node.end_position().row + 1,
        end_col: node.end_position().column,
        children: vec![],
        parent_symbol_id: None,
        docstring,
        cyclomatic: None,
        cognitive: None,
        flags: 0,
        language_attrs: None,
    })
}

pub(super) fn collect_typedef_declarators(
    node: Node,
    src: &[u8],
    symbols: &mut Vec<ExtractedSymbol>,
) {
    let docstring = extract_docstring(node, src);
    let signature = Some(
        node_text(node, src)
            .trim_end_matches(';')
            .trim()
            .to_string(),
    );
    let signature_hash = signature
        .as_ref()
        .map(|s| blake3::hash(s.as_bytes()).to_hex().to_string());

    for declarator in field_children(node, "declarator") {
        if let Some(name) = find_name_in_declarator(declarator, src) {
            let name_ident = find_name_node_in_declarator(declarator);
            let sh = Some(structural_hash::compute(
                node,
                src,
                name_ident.map(|n| (n.start_byte(), n.end_byte())),
            ));
            symbols.push(ExtractedSymbol {
                qualified_name: name.clone(),
                short_name: name,
                kind: SymbolKind::TypeAlias,
                signature: signature.clone(),
                signature_hash: signature_hash.clone(),
                structural_hash: sh,
                visibility: Some("pub".to_string()),
                start_line: node.start_position().row + 1,
                start_col: node.start_position().column,
                end_line: node.end_position().row + 1,
                end_col: node.end_position().column,
                children: vec![],
                parent_symbol_id: None,
                docstring: docstring.clone(),
                cyclomatic: None,
                cognitive: None,
                flags: 0,
                language_attrs: None,
            });
        }
    }
}

fn extract_macro(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
) -> Option<ExtractedSymbol> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, src).to_string();
    let flags = extract_flags(file_path, &name, node, dialect);
    let docstring = extract_docstring(node, src);
    let sh = Some(structural_hash::compute(
        node,
        src,
        Some((name_node.start_byte(), name_node.end_byte())),
    ));

    Some(ExtractedSymbol {
        qualified_name: name.clone(),
        short_name: name,
        kind: SymbolKind::Macro,
        signature: None,
        signature_hash: None,
        structural_hash: sh,
        visibility: Some("pub".to_string()),
        start_line: node.start_position().row + 1,
        start_col: node.start_position().column,
        end_line: node.end_position().row + 1,
        end_col: node.end_position().column,
        children: vec![],
        parent_symbol_id: None,
        docstring,
        cyclomatic: None,
        cognitive: None,
        flags,
        language_attrs: None,
    })
}

fn extract_const_define(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
) -> Option<ExtractedSymbol> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, src).to_string();

    if is_header_guard(&name) {
        return None;
    }

    let flags = extract_flags(file_path, &name, node, dialect);
    let docstring = extract_docstring(node, src);
    let sh = Some(structural_hash::compute(
        node,
        src,
        Some((name_node.start_byte(), name_node.end_byte())),
    ));

    Some(ExtractedSymbol {
        qualified_name: name.clone(),
        short_name: name,
        kind: SymbolKind::Const,
        signature: None,
        signature_hash: None,
        structural_hash: sh,
        visibility: Some("pub".to_string()),
        start_line: node.start_position().row + 1,
        start_col: node.start_position().column,
        end_line: node.end_position().row + 1,
        end_col: node.end_position().column,
        children: vec![],
        parent_symbol_id: None,
        docstring,
        cyclomatic: None,
        cognitive: None,
        flags,
        language_attrs: None,
    })
}

fn collect_var_declarators(
    node: Node,
    src: &[u8],
    file_path: &str,
    dialect: Dialect,
    symbols: &mut Vec<ExtractedSymbol>,
) {
    // `constexpr` (C++, C23) implies `const`.
    let has_const = has_specifier(node, src, "const") || has_specifier(node, src, "constexpr");
    let kind = if has_const {
        SymbolKind::Const
    } else {
        SymbolKind::Static
    };
    let visibility = extract_visibility(node, src);
    let docstring = extract_docstring(node, src);

    for declarator in field_children(node, "declarator") {
        if find_function_declarator(declarator).is_some() {
            continue;
        }
        if let Some(name) = find_name_in_declarator(declarator, src) {
            let name_ident = find_name_node_in_declarator(declarator);
            let sh = Some(structural_hash::compute(
                node,
                src,
                name_ident.map(|n| (n.start_byte(), n.end_byte())),
            ));
            let flags = extract_flags(file_path, &name, node, dialect);
            symbols.push(ExtractedSymbol {
                qualified_name: name.clone(),
                short_name: name,
                kind,
                signature: None,
                signature_hash: None,
                structural_hash: sh,
                visibility: visibility.clone(),
                start_line: node.start_position().row + 1,
                start_col: node.start_position().column,
                end_line: node.end_position().row + 1,
                end_col: node.end_position().column,
                children: vec![],
                parent_symbol_id: None,
                docstring: docstring.clone(),
                cyclomatic: None,
                cognitive: None,
                flags,
                language_attrs: None,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Declarator navigation
// ---------------------------------------------------------------------------

pub(super) fn field_children<'a>(node: Node<'a>, field: &str) -> Vec<Node<'a>> {
    let mut result = Vec::new();
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            if cursor.field_name() == Some(field) {
                result.push(cursor.node());
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    result
}

pub(super) fn find_name_in_declarator(node: Node, src: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "type_identifier" | "field_identifier" | "primitive_type" => {
            Some(node_text(node, src).to_string())
        }
        "pointer_declarator"
        | "array_declarator"
        | "init_declarator"
        | "parenthesized_declarator"
        | "function_declarator" => node
            .child_by_field_name("declarator")
            .and_then(|d| find_name_in_declarator(d, src)),
        "reference_declarator" => {
            reference_inner(node).and_then(|d| find_name_in_declarator(d, src))
        }
        _ => None,
    }
}

pub(super) fn find_name_node_in_declarator(node: Node) -> Option<Node> {
    match node.kind() {
        "identifier" | "type_identifier" | "field_identifier" | "primitive_type" => Some(node),
        "pointer_declarator"
        | "array_declarator"
        | "init_declarator"
        | "parenthesized_declarator"
        | "function_declarator" => node
            .child_by_field_name("declarator")
            .and_then(find_name_node_in_declarator),
        "reference_declarator" => reference_inner(node).and_then(find_name_node_in_declarator),
        _ => None,
    }
}

pub(super) fn find_function_declarator(node: Node) -> Option<Node> {
    match node.kind() {
        "function_declarator" => Some(node),
        "pointer_declarator" | "parenthesized_declarator" => node
            .child_by_field_name("declarator")
            .and_then(find_function_declarator),
        "reference_declarator" => reference_inner(node).and_then(find_function_declarator),
        _ => None,
    }
}

/// The declarator wrapped by a tree-sitter-cpp `reference_declarator`
/// (`&x`, `&&f()`). It has no `declarator` field — the wrapped declarator is
/// its only named child.
fn reference_inner(node: Node) -> Option<Node> {
    node.named_child(0)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn extract_visibility(node: Node, src: &[u8]) -> Option<String> {
    Some(
        if has_specifier(node, src, "static") {
            "private"
        } else {
            "pub"
        }
        .to_string(),
    )
}

pub(super) fn has_specifier(node: Node, src: &[u8], keyword: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "storage_class_specifier" | "type_qualifier" if node_text(child, src) == keyword => {
                return true;
            }
            _ => {}
        }
    }
    false
}

pub(super) fn extract_docstring(node: Node, src: &[u8]) -> Option<String> {
    let mut doc_lines: Vec<String> = Vec::new();
    let mut sibling = node.prev_sibling();
    while let Some(sib) = sibling {
        if sib.kind() != "comment" {
            break;
        }
        let text = node_text(sib, src);
        // Doxygen markers (`/**`, `/*!`, `///`, `//!`) are tried before the
        // plain `/*` / `//` forms so their extra character is not kept.
        if let Some(inner) = ["/**", "/*!", "/*"]
            .iter()
            .find_map(|p| text.strip_prefix(p))
        {
            let inner = inner.strip_suffix("*/").unwrap_or(inner).trim();
            doc_lines.push(inner.to_string());
        } else {
            let content = ["///", "//!", "//"]
                .iter()
                .find_map(|p| text.strip_prefix(p))
                .unwrap_or(text);
            let content = content.strip_prefix(' ').unwrap_or(content);
            doc_lines.push(content.to_string());
        }
        sibling = sib.prev_sibling();
    }

    crate::parser::join_doc_lines(doc_lines)
}

fn build_fn_signature(node: Node, src: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let mut sig_start = node.child_by_field_name("type")?.start_byte();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.start_byte() >= sig_start {
            break;
        }
        if child.kind() == "type_qualifier" {
            sig_start = sig_start.min(child.start_byte());
        }
    }
    let sig_bytes = &src[sig_start..body.start_byte()];
    let sig = std::str::from_utf8(sig_bytes).ok()?.trim();
    Some(sig.to_string())
}

fn extract_fn_language_attrs(node: Node, src: &[u8], declarator: Node) -> Option<String> {
    let attrs = fn_language_attrs(node, src, declarator);
    Some(
        serde_json::to_string(&attrs)
            .expect("invariant: a string-keyed JSON map always serializes"),
    )
}

/// The C function attributes (`returns_ptr`, `is_static`, `is_variadic`, …)
/// as a map, so the C++ method extractor can add its own keys before
/// serializing.
pub(super) fn fn_language_attrs(
    node: Node,
    src: &[u8],
    declarator: Node,
) -> serde_json::Map<String, serde_json::Value> {
    let mut attrs = serde_json::Map::new();

    if has_pointer_return(declarator) {
        attrs.insert("returns_ptr".into(), true.into());
    }

    if let Some(type_node) = node.child_by_field_name("type")
        && node_text(type_node, src) == "void"
        && !has_pointer_return(declarator)
    {
        attrs.insert("returns_void".into(), true.into());
    }

    if has_specifier(node, src, "static") {
        attrs.insert("is_static".into(), true.into());
    }
    if has_specifier(node, src, "inline") {
        attrs.insert("is_inline".into(), true.into());
    }
    if has_specifier(node, src, "const") {
        attrs.insert("has_const".into(), true.into());
    }

    if let Some(func_decl) = find_function_declarator(declarator)
        && let Some(params) = func_decl.child_by_field_name("parameters")
    {
        let mut pcursor = params.walk();
        for child in params.children(&mut pcursor) {
            // C wraps `...` in `variadic_parameter`; tree-sitter-cpp leaves it
            // a bare `...` token.
            if matches!(child.kind(), "variadic_parameter" | "...") {
                attrs.insert("is_variadic".into(), true.into());
            }
        }

        let params_text = node_text(params, src);
        if params_text.contains('*') {
            attrs.insert("takes_ptr".into(), true.into());
        }
        if params_text.contains("struct ") {
            attrs.insert("has_struct_param".into(), true.into());
        }
        if !attrs.contains_key("has_const") && params_text.contains("const ") {
            attrs.insert("has_const".into(), true.into());
        }
    }

    attrs
}

fn has_pointer_return(declarator: Node) -> bool {
    if declarator.kind() == "pointer_declarator" {
        return declarator
            .child_by_field_name("declarator")
            .is_some_and(|d| find_function_declarator(d).is_some());
    }
    false
}

// ---------------------------------------------------------------------------
// Reference extraction
// ---------------------------------------------------------------------------

fn collect_references(refs: &mut Vec<ExtractedRef>, node: Node, src: &[u8]) {
    let mut cursor = node.walk();
    walk_refs_recursive(refs, &mut cursor, src);
}

fn walk_refs_recursive(refs: &mut Vec<ExtractedRef>, cursor: &mut TreeCursor, src: &[u8]) {
    let node = cursor.node();
    let kind = node.kind();

    match kind {
        "identifier" if !is_definition_name(node, node.parent()) => {
            let name = node_text(node, src);
            let context_kind = classify_ref_context(node);
            if context_kind != RefContextKind::Other {
                refs.push(ExtractedRef {
                    name: name.to_string(),
                    line: node.start_position().row + 1,
                    col: node.start_position().column,
                    context_kind,
                    resolved_local_target: None,
                    receiver: None,
                    qualifier: None,
                });
            }
        }
        "type_identifier" if !is_definition_name(node, node.parent()) => {
            let name = node_text(node, src);
            let context_kind = classify_ref_context(node);
            if context_kind != RefContextKind::Other {
                refs.push(ExtractedRef {
                    name: name.to_string(),
                    line: node.start_position().row + 1,
                    col: node.start_position().column,
                    context_kind,
                    resolved_local_target: None,
                    receiver: None,
                    qualifier: None,
                });
            }
        }
        "field_identifier" => {
            if let Some(parent) = node.parent()
                && parent.kind() == "field_expression"
            {
                let name = node_text(node, src);
                let context_kind = if parent
                    .parent()
                    .is_some_and(|gp| gp.kind() == "call_expression")
                {
                    RefContextKind::Call
                } else {
                    RefContextKind::FieldAccess
                };
                refs.push(ExtractedRef {
                    name: name.to_string(),
                    line: node.start_position().row + 1,
                    col: node.start_position().column,
                    context_kind,
                    resolved_local_target: None,
                    receiver: None,
                    qualifier: None,
                });
            }
        }
        _ => {}
    }

    if cursor.goto_first_child() {
        loop {
            walk_refs_recursive(refs, cursor, src);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        cursor.goto_parent();
    }
}

/// Whether `node`, whose parent is `parent`, is the name a declaration
/// introduces rather than a use. The parent is passed in so the C++ walker can
/// supply it from its ancestor stack.
pub(super) fn is_definition_name(node: Node, parent: Option<Node>) -> bool {
    let Some(parent) = parent else {
        return false;
    };
    match parent.kind() {
        "function_declarator" | "init_declarator" => parent
            .child_by_field_name("declarator")
            .is_some_and(|d| d.id() == node.id()),
        "preproc_function_def"
        | "preproc_def"
        | "struct_specifier"
        | "class_specifier"
        | "union_specifier"
        | "enum_specifier"
        | "enumerator"
        | "alias_declaration" => parent
            .child_by_field_name("name")
            .is_some_and(|n| n.id() == node.id()),
        "type_definition" | "parameter_declaration" | "field_declaration" | "declaration" => parent
            .child_by_field_name("declarator")
            .is_some_and(|d| d.id() == node.id()),
        "pointer_declarator" | "array_declarator" | "parenthesized_declarator" => parent
            .child_by_field_name("declarator")
            .is_some_and(|d| d.id() == node.id()),
        "labeled_statement" => parent
            .child_by_field_name("label")
            .is_some_and(|l| l.id() == node.id()),
        _ => false,
    }
}

fn classify_ref_context(node: Node) -> RefContextKind {
    let Some(parent) = node.parent() else {
        return RefContextKind::Other;
    };

    match parent.kind() {
        "call_expression" => {
            if parent
                .child_by_field_name("function")
                .is_some_and(|f| f.id() == node.id())
            {
                return RefContextKind::Call;
            }
        }
        "field_expression" if node.kind() == "field_identifier" => {
            return RefContextKind::FieldAccess;
        }
        _ => {}
    }

    if node.kind() == "type_identifier" {
        if is_compound_literal_type(node) {
            return RefContextKind::Construction;
        }
        return RefContextKind::TypeUse;
    }

    if matches!(
        parent.kind(),
        "type_descriptor" | "sized_type_specifier" | "struct_specifier" | "enum_specifier"
    ) {
        return RefContextKind::TypeUse;
    }

    RefContextKind::Other
}

fn is_compound_literal_type(node: Node) -> bool {
    let mut current = node;
    while let Some(parent) = current.parent() {
        match parent.kind() {
            "compound_literal_expression" => return true,
            "type_descriptor" | "struct_specifier" => {
                current = parent;
            }
            _ => return false,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Import extraction (#include)
// ---------------------------------------------------------------------------

fn collect_includes(node: Node, src: &[u8]) -> Vec<ExtractedImport> {
    let mut imports = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "preproc_include"
            && let Some(path_node) = child.child_by_field_name("path")
        {
            let raw_path = node_text(path_node, src);
            imports.push(ExtractedImport {
                raw_path: raw_path.to_string(),
                line: child.start_position().row + 1,
                kind: "import",
                alias: None,
                is_test: false,
            });
        }
    }
    imports
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::adapter::{LanguageAdapter, ParserPool};
    use std::time::Duration;

    struct CTestAdapter;
    impl LanguageAdapter for CTestAdapter {
        fn language_id(&self) -> &str {
            "c"
        }
        fn extensions(&self) -> &[&str] {
            &["c", "h"]
        }
        fn grammar(&self) -> tree_sitter::Language {
            tree_sitter_c::LANGUAGE.into()
        }
        fn parse(&self, ctx: &ParseContext) -> Result<ParseResult> {
            super::parse(ctx)
        }
    }

    fn parse_c(code: &str) -> ParseResult {
        let adapter = CTestAdapter;
        let mut pool = ParserPool::new(Duration::from_secs(5));
        pool.parse_with(&adapter, code, "test.c").unwrap()
    }

    #[test]
    fn smoke_parse_function() {
        let r = parse_c("int main(void) { return 0; }");
        assert!(r.parsed_ok);
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "main");
        assert_eq!(r.symbols[0].kind, SymbolKind::Function);
    }

    #[test]
    fn function_signature_extracted() {
        let r = parse_c("int add(int a, int b) { return a + b; }");
        let sig = r.symbols[0].signature.as_deref().unwrap();
        assert!(sig.contains("add"));
        assert!(sig.contains("int a"));
        assert!(sig.contains("int b"));
    }

    #[test]
    fn pointer_return_detected() {
        let r = parse_c("char *get_name(void) { return 0; }");
        let attrs = r.symbols[0].language_attrs.as_deref().unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(attrs).unwrap();
        assert_eq!(map.get("returns_ptr"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn void_return_detected() {
        let r = parse_c("void do_stuff(void) {}");
        let attrs = r.symbols[0].language_attrs.as_deref().unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(attrs).unwrap();
        assert_eq!(
            map.get("returns_void"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn static_function_is_private() {
        let r = parse_c("static int helper(void) { return 1; }");
        assert_eq!(r.symbols[0].visibility.as_deref(), Some("private"));
        let attrs = r.symbols[0].language_attrs.as_deref().unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(attrs).unwrap();
        assert_eq!(map.get("is_static"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn non_static_function_is_pub() {
        let r = parse_c("int foo(void) { return 0; }");
        assert_eq!(r.symbols[0].visibility.as_deref(), Some("pub"));
    }

    #[test]
    fn struct_with_body_extracted() {
        let r = parse_c("struct Point { int x; int y; };");
        let structs: Vec<_> = r
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Struct)
            .collect();
        assert_eq!(structs.len(), 1);
        assert_eq!(structs[0].short_name, "Point");
    }

    #[test]
    fn enum_with_body_extracted() {
        let r = parse_c("enum Color { RED, GREEN, BLUE };");
        let enums: Vec<_> = r
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Enum)
            .collect();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].short_name, "Color");
    }

    #[test]
    fn typedef_extracted() {
        let r = parse_c("typedef unsigned long size_t;");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "size_t");
        assert_eq!(r.symbols[0].kind, SymbolKind::TypeAlias);
    }

    #[test]
    fn typedef_struct_extracts_both() {
        let r = parse_c("typedef struct Node { int val; } Node;");
        let kinds: Vec<_> = r.symbols.iter().map(|s| s.kind).collect();
        assert!(kinds.contains(&SymbolKind::Struct));
        assert!(kinds.contains(&SymbolKind::TypeAlias));
    }

    #[test]
    fn preproc_function_def_is_macro() {
        let r = parse_c("#define MAX(a, b) ((a) > (b) ? (a) : (b))");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "MAX");
        assert_eq!(r.symbols[0].kind, SymbolKind::Macro);
    }

    #[test]
    fn preproc_def_is_const() {
        let r = parse_c("#define BUFFER_SIZE 1024");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "BUFFER_SIZE");
        assert_eq!(r.symbols[0].kind, SymbolKind::Const);
    }

    #[test]
    fn header_guard_filtered() {
        let r = parse_c(
            "#define MY_HEADER_H\n#define MY_HEADER_H_\n#define MY_HEADER_INCLUDED\n#define MY_HEADER_INCLUDED_\n#define REAL_CONST 42",
        );
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].short_name, "REAL_CONST");
    }

    #[test]
    fn symbols_inside_include_guard_and_conditionals() {
        let r = parse_c(
            "#ifndef G_H\n#define G_H\nint f(void) { return 0; }\n#ifdef FAST\nint g(void) { return 1; }\n#elif defined(SLOW)\nint h(void) { return 2; }\n#else\nint k(void) { return 3; }\n#endif\n#if 0\nstruct s { int x; };\n#endif\n#endif",
        );
        let mut names: Vec<&str> = r.symbols.iter().map(|s| s.short_name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["f", "g", "h", "k", "s"]);
        assert!(
            r.symbols
                .iter()
                .find(|s| s.short_name == "f")
                .is_some_and(|s| s.kind == SymbolKind::Function)
        );
    }

    #[test]
    fn global_static_var() {
        let r = parse_c("static int count = 0;");
        assert_eq!(r.symbols.len(), 1);
        assert_eq!(r.symbols[0].kind, SymbolKind::Static);
        assert_eq!(r.symbols[0].visibility.as_deref(), Some("private"));
    }

    #[test]
    fn global_const_var() {
        let r = parse_c("const int MAX = 100;");
        let consts: Vec<_> = r
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Const)
            .collect();
        assert_eq!(consts.len(), 1);
        assert_eq!(consts[0].short_name, "MAX");
    }

    #[test]
    fn docstring_block_comment() {
        let r = parse_c("/** Adds two numbers */\nint add(int a, int b) { return a + b; }");
        assert_eq!(r.symbols[0].docstring.as_deref(), Some("Adds two numbers"));
    }

    #[test]
    fn docstring_line_comments() {
        let r = parse_c("// First line\n// Second line\nint foo(void) { return 0; }");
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
            let r = parse_c(src);
            assert_eq!(r.symbols[0].docstring.as_deref(), Some("Max."), "{src}");
        }
    }

    #[test]
    fn call_expression_ref() {
        let r = parse_c("void f(void) { printf(\"hi\"); }");
        let calls: Vec<_> = r
            .references
            .iter()
            .filter(|r| r.context_kind == RefContextKind::Call)
            .collect();
        assert!(calls.iter().any(|c| c.name == "printf"));
    }

    #[test]
    fn field_access_ref() {
        let r = parse_c("struct S { int x; };\nvoid f(void) { struct S s; s.x = 1; }");
        let fields: Vec<_> = r
            .references
            .iter()
            .filter(|r| r.context_kind == RefContextKind::FieldAccess)
            .collect();
        assert!(fields.iter().any(|f| f.name == "x"));
    }

    #[test]
    fn type_use_ref() {
        let r = parse_c("typedef int MyInt;\nvoid f(MyInt x) {}");
        let types: Vec<_> = r
            .references
            .iter()
            .filter(|r| r.context_kind == RefContextKind::TypeUse)
            .collect();
        assert!(types.iter().any(|t| t.name == "MyInt"));
    }

    #[test]
    fn include_quotes_preserved() {
        let r = parse_c("#include <stdio.h>\n#include \"myheader.h\"\nvoid f(void) {}");
        assert_eq!(r.imports.len(), 2);
        assert!(r.imports.iter().any(|i| i.raw_path == "<stdio.h>"));
        assert!(r.imports.iter().any(|i| i.raw_path == "\"myheader.h\""));
    }

    #[test]
    fn test_file_heuristic() {
        assert!(is_test_file("foo_test.c", Dialect::C));
        assert!(is_test_file("test_foo.c", Dialect::C));
        assert!(is_test_file("tests/bar.c", Dialect::C));
        assert!(!is_test_file("main.c", Dialect::C));
    }

    #[test]
    fn test_function_flag() {
        let r = parse_c("void test_something(void) {}");
        assert_ne!(r.symbols[0].flags & FLAG_TEST, 0);
    }

    #[test]
    fn variadic_detected() {
        let r = parse_c("int my_printf(const char *fmt, ...) { return 0; }");
        let attrs = r.symbols[0].language_attrs.as_deref().unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(attrs).unwrap();
        assert_eq!(map.get("is_variadic"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(map.get("takes_ptr"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(map.get("has_const"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn complexity_computed() {
        let r = parse_c("int f(int x) { if (x > 0) { return 1; } else { return 0; } }");
        assert!(r.symbols[0].cyclomatic.unwrap() > 1);
        assert!(r.symbols[0].cognitive.unwrap() > 0);
    }

    #[test]
    fn extern_declaration_skipped() {
        let r = parse_c("extern int global_var;");
        let vars: Vec<_> = r
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Static || s.kind == SymbolKind::Const)
            .collect();
        assert!(vars.is_empty());
    }

    #[test]
    fn inline_detected() {
        let r = parse_c("inline int fast(void) { return 1; }");
        let attrs = r.symbols[0].language_attrs.as_deref().unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(attrs).unwrap();
        assert_eq!(map.get("is_inline"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn struct_param_detected() {
        let r = parse_c("void f(struct Point p) {}");
        let attrs = r.symbols[0].language_attrs.as_deref().unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(attrs).unwrap();
        assert_eq!(
            map.get("has_struct_param"),
            Some(&serde_json::Value::Bool(true))
        );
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
        let r = parse_c(code);
        // base 1 + 2*if + for + while + 2*case - switch + && = 7
        assert_eq!(r.symbols[0].cyclomatic, Some(7));
    }

    #[test]
    fn cognitive_scores_nesting() {
        let code = "int f(int x) { if (x > 0) { if (x < 10) { return 1; } } return 0; }";
        let r = parse_c(code);
        // outer if: +1 (nesting 0), inner if: +1+1 (nesting 1) = 3
        assert_eq!(r.symbols[0].cognitive, Some(3));
    }

    #[test]
    fn pointer_var_not_in_refs() {
        let r = parse_c("int *ptr = 0;");
        assert!(!r.references.iter().any(|r| r.name == "ptr"));
    }

    #[test]
    fn array_var_not_in_refs() {
        let r = parse_c("int arr[10];");
        assert!(!r.references.iter().any(|r| r.name == "arr"));
    }

    #[test]
    fn docstring_on_typedef_struct() {
        let r = parse_c("/** A node */\ntypedef struct Node { int val; } Node;");
        let s = r
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Struct)
            .unwrap();
        assert!(s.docstring.as_deref().unwrap().contains("A node"));
    }

    #[test]
    fn docstring_on_declaration_struct() {
        let r = parse_c("/** A point */\nstruct Point { int x; int y; } origin;");
        let s = r
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Struct)
            .unwrap();
        assert!(s.docstring.as_deref().unwrap().contains("A point"));
    }

    #[test]
    fn comma_separated_vars() {
        let r = parse_c("static int a, b, c;");
        let statics: Vec<_> = r
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Static)
            .collect();
        assert_eq!(statics.len(), 3);
        let names: Vec<_> = statics.iter().map(|s| s.short_name.as_str()).collect();
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
        assert!(names.contains(&"c"));
    }

    #[test]
    fn comma_separated_typedefs() {
        let r = parse_c("typedef int Int, Integer;");
        let aliases: Vec<_> = r
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::TypeAlias)
            .collect();
        assert_eq!(aliases.len(), 2);
        let names: Vec<_> = aliases.iter().map(|s| s.short_name.as_str()).collect();
        assert!(names.contains(&"Int"));
        assert!(names.contains(&"Integer"));
    }

    #[test]
    fn signature_includes_const_qualifier() {
        let r = parse_c("const int get_val(void) { return 0; }");
        let sig = r.symbols[0].signature.as_deref().unwrap();
        assert!(sig.starts_with("const"));
    }

    #[test]
    fn ternary_counted_in_cyclomatic() {
        let r = parse_c("int f(int x) { return x > 0 ? 1 : 0; }");
        // base 1 + ternary = 2
        assert_eq!(r.symbols[0].cyclomatic, Some(2));
    }

    #[test]
    fn ternary_counted_in_cognitive() {
        let r = parse_c("int f(int x) { return x > 0 ? 1 : 0; }");
        // ternary: +1
        assert_eq!(r.symbols[0].cognitive, Some(1));
    }

    #[test]
    fn struct_fields_extracted() {
        let r = parse_c("struct Point { int x; int y; };");
        let s = r
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Struct)
            .unwrap();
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
        let r = parse_c("struct Node { struct Node *next; int val; };");
        let s = r
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Struct)
            .unwrap();
        assert_eq!(s.children.len(), 2);
        let next = s.children.iter().find(|f| f.short_name == "next").unwrap();
        assert_eq!(next.kind, SymbolKind::Field);
        assert_eq!(next.qualified_name, "Node::next");
    }

    #[test]
    fn typedef_struct_fields_extracted() {
        let r = parse_c("typedef struct Pair { int a; int b; } Pair;");
        let s = r
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Struct)
            .unwrap();
        assert_eq!(s.children.len(), 2);
        assert_eq!(s.children[0].short_name, "a");
        assert_eq!(s.children[0].kind, SymbolKind::Field);
    }

    #[test]
    fn conditional_directives_blanked_length_preserving() {
        let src = "#ifndef X_H\n#define X_H\nint f(int a,\n  # if defined(A) && \\\r\n    B\nint b,\n#endif // déjà\nint c);\n#include <x.h>\n";
        let out = blank_conditional_directives(src).expect("has directives");
        assert_eq!(out.len(), src.len());
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[0].trim(), "");
        assert_eq!(lines[1], "#define X_H");
        assert_eq!(lines[3].trim(), "", "indented `# if` blanked");
        assert_eq!(lines[4].trim(), "", "backslash continuation (CRLF) blanked");
        assert_eq!(lines[5], "int b,");
        assert_eq!(
            lines[6].trim(),
            "",
            "trailing multi-byte comment blanked whole"
        );
        assert_eq!(lines[8], "#include <x.h>");
    }

    #[test]
    fn unbalanced_alternative_branches_keep_only_the_first() {
        let src = "#if A\nf(1) {\n#elif B\n#if C\ng() {\n#endif\n#else\nh() {\n#endif\nint x;\n}\n";
        let out = blank_conditional_directives(src).expect("has directives");
        assert_eq!(out.len(), src.len());
        let code: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(code, ["f(1) {", "int x;", "}"]);
    }

    #[test]
    fn balanced_alternative_branches_all_stay_live() {
        let src = "#ifdef A\nvoid a() {}\n#else\nvoid b() { if (x) {} }\n#endif\n";
        let out = blank_conditional_directives(src).expect("has directives");
        let code: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(code, ["void a() {}", "void b() { if (x) {} }"]);
    }

    #[test]
    fn brace_delta_skips_literals_comments_and_directives() {
        assert_eq!(brace_delta(b"f() {"), 1);
        assert_eq!(brace_delta(b"s = \"{\\\"{\"; c = '{'; n = 1'000; }"), -1);
        assert_eq!(
            brace_delta(b"// {\n/* { */ r = R\"x({\")x\";\n#define O {\n"),
            0
        );
        assert_eq!(brace_delta(b"#define O \\\n  {\n{"), 1);
    }

    #[test]
    fn no_conditional_directives_is_none() {
        let src = "#define IFX 1\n#include \"ifdef.h\"\n#pragma once\nint x;\n";
        assert!(blank_conditional_directives(src).is_none());
    }
}
