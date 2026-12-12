//! Compact unified diffs (imara-diff histogram algorithm).

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::Path;
use std::process::Command;

use imara_diff::{Algorithm, Diff, InternedInput};
use tree_sitter::{Node, Tree};
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

use crate::lang::LangId;
use crate::outline::{Kind, Outline, SpanKind, Symbol};
use crate::render::push_text;
use crate::source::Source;

pub struct DiffText {
    pub groups: Vec<Group>,
    pub added: u32,
    pub removed: u32,
    pub hunks: u32,
}

/// One `@@` hunk (nearby changes merged, with context).
pub struct Group {
    /// `@@ -a,b +c,d @@` without a trailing newline.
    pub header: String,
    /// Context/removed/added lines, each ending in `\n`.
    pub body: String,
    /// Changed line ranges (0-based, half-open) in the old and new text.
    pub before: Vec<Range<u32>>,
    pub after: Vec<Range<u32>>,
}

impl DiffText {
    /// The diff with an optional label after each `@@ … @@` header (git's
    /// "function context").
    pub fn render(&self, label: impl Fn(&Group) -> Option<String>) -> String {
        let mut out = String::new();
        for g in &self.groups {
            out.push_str(&g.header);
            if let Some(l) = label(g) {
                out.push(' ');
                out.push_str(&l);
            }
            out.push('\n');
            out.push_str(&g.body);
        }
        out
    }

    pub fn text(&self) -> String {
        self.render(|_| None)
    }

    pub fn len_estimate(&self) -> usize {
        self.groups
            .iter()
            .map(|g| g.header.len() + g.body.len() + 40)
            .sum()
    }
}

fn strip_nl(b: &[u8]) -> &[u8] {
    let mut e = b.len();
    if e > 0 && b[e - 1] == b'\n' {
        e -= 1;
    }
    if e > 0 && b[e - 1] == b'\r' {
        e -= 1;
    }
    &b[..e]
}

/// Unified diff of `old` → `new` with `ctx` lines of context.
pub fn unified(old: &[u8], new: &[u8], ctx: u32) -> DiffText {
    let input = InternedInput::new(old, new);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let hunks: Vec<_> = diff.hunks().collect();
    let nb = input.before.len() as u32;
    let line = |t: imara_diff::Token| -> &[u8] { strip_nl(input.interner[t]) };
    let mut groups = Vec::new();
    let mut i = 0;
    while i < hunks.len() {
        let mut j = i;
        while j + 1 < hunks.len() && hunks[j + 1].before.start <= hunks[j].before.end + 2 * ctx {
            j += 1;
        }
        let first = &hunks[i];
        let last = &hunks[j];
        let bstart = first.before.start.saturating_sub(ctx);
        let astart = first.after.start - (first.before.start - bstart);
        let bend = (last.before.end + ctx).min(nb);
        let aend = last.after.end + (bend - last.before.end);
        let header = format!(
            "@@ -{},{} +{},{} @@",
            bstart + 1,
            bend - bstart,
            astart + 1,
            aend - astart
        );
        let mut body = String::new();
        let mut pos = bstart;
        let mut before = Vec::new();
        let mut after = Vec::new();
        for h in &hunks[i..=j] {
            for k in pos..h.before.start {
                body.push(' ');
                push_text(&mut body, line(input.before[k as usize]), 500);
                body.push('\n');
            }
            for k in h.before.clone() {
                body.push('-');
                push_text(&mut body, line(input.before[k as usize]), 500);
                body.push('\n');
            }
            for k in h.after.clone() {
                body.push('+');
                push_text(&mut body, line(input.after[k as usize]), 500);
                body.push('\n');
            }
            before.push(h.before.clone());
            after.push(h.after.clone());
            pos = h.before.end;
        }
        for k in pos..bend {
            body.push(' ');
            push_text(&mut body, line(input.before[k as usize]), 500);
            body.push('\n');
        }
        groups.push(Group {
            header,
            body,
            before,
            after,
        });
        i = j + 1;
    }
    DiffText {
        hunks: groups.len() as u32,
        groups,
        added: diff.count_additions(),
        removed: diff.count_removals(),
    }
}

/// Inputs for semantic diff analysis of one version of a file.
pub struct DiffVersion<'a> {
    pub src: &'a Source,
    pub outline: &'a Outline,
    pub tree: Option<&'a Tree>,
}

impl<'a> DiffVersion<'a> {
    pub fn new(src: &'a Source, outline: &'a Outline, tree: Option<&'a Tree>) -> Self {
        Self { src, outline, tree }
    }
}

/// How a symbol changed between two versions of a file.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// Lines inside the symbol changed; its signature line did not.
    Body,
    /// The one-line signature changed (holds the old signature).
    Signature(String),
    /// Only formatting or non-directive comments changed.
    Cosmetic,
    /// Matched an unmatched removal with an unmatched addition.
    Renamed {
        from: String,
        body_changed: bool,
    },
    /// Orphan (non-symbol) lines such as imports or top-level code changed.
    Orphan,
    Added,
    Removed,
}

#[derive(Debug)]
pub struct SymbolChange {
    /// Qualified name (`Parser.parse`).
    pub name: String,
    pub change: Change,
    /// 1-based inclusive lines in the new version (`None` when removed).
    pub lines: Option<(u32, u32)>,
    /// Signature in the new version (old version when removed).
    pub label: String,
}

const TAG_ENTER: u8 = 1;
const TAG_LEAVE: u8 = 2;
const TAG_LEAF: u8 = 3;
const TAG_MISSING: u8 = 4;
const TAG_ERROR: u8 = 5;
const TAG_DIRECTIVE: u8 = 6;
const TAG_PY_LINE: u8 = 7;
const TAG_NAME_PLACEHOLDER: u8 = 8;

const MAX_JACCARD_SIDE: usize = 64;

fn is_comment_kind(k: &str) -> bool {
    matches!(
        k,
        "comment"
            | "line_comment"
            | "block_comment"
            | "multiline_comment"
            | "html_comment"
            | "hash_bang_line"
            | "shebang"
    )
}

fn slice_clamped(src: &[u8], start: usize, end: usize) -> &[u8] {
    let s = start.min(src.len());
    let e = end.min(src.len()).max(s);
    &src[s..e]
}

fn trim_ascii_bytes(b: &[u8]) -> &[u8] {
    let start = b
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(start, |i| i + 1);
    &b[start..end]
}

fn line_byte_range(src: &Source, start_line: u32, end_line: u32) -> Range<usize> {
    let s = src.offset_of_line(start_line as usize);
    let e = src.offset_of_line(end_line as usize + 1);
    s..e.max(s)
}

fn should_skip_ws_leaf(node: Node<'_>, raw: &[u8], outline: &Outline, lang: LangId) -> bool {
    if raw.is_empty() || !raw.iter().all(|b| b.is_ascii_whitespace()) {
        return false;
    }
    if outline.span_kind_at(node.start_byte() as u32) == Some(SpanKind::String) {
        return false;
    }
    if lang == LangId::Python && matches!(node.kind(), "indent" | "dedent") {
        return false;
    }
    !node.is_named()
        || matches!(
            node.kind(),
            "newline" | "_newline" | "nl" | "whitespace" | "line_continuation"
        )
}

fn hash_py_indent(
    hasher: &mut Xxh3,
    lang: LangId,
    src: &[u8],
    lines: &[u32],
    node: Node<'_>,
    last_py_row: &mut Option<usize>,
) {
    if lang != LangId::Python {
        return;
    }
    let row = node.start_position().row;
    if *last_py_row == Some(row) {
        return;
    }
    *last_py_row = Some(row);
    let line_start = lines.get(row).map_or(src.len(), |&o| o as usize);
    let line_end = lines.get(row + 1).map_or(src.len(), |&o| o as usize);
    let line = slice_clamped(src, line_start, line_end);
    let indent_len = line
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    let indent = &line[..indent_len];
    hasher.update(&[TAG_PY_LINE]);
    hasher.update(&(indent.len() as u32).to_le_bytes());
    hasher.update(indent);
}

fn hash_directive_comment(
    hasher: &mut Xxh3,
    lang: LangId,
    src: &[u8],
    lines: &[u32],
    node: Node<'_>,
    last_py_row: &mut Option<usize>,
) {
    hash_py_indent(hasher, lang, src, lines, node, last_py_row);
    let trimmed = trim_ascii_bytes(slice_clamped(src, node.start_byte(), node.end_byte()));
    hasher.update(&[TAG_DIRECTIVE]);
    hasher.update(&node.kind_id().to_le_bytes());
    hasher.update(&(trimmed.len() as u32).to_le_bytes());
    hasher.update(trimmed);
}

fn hash_tree_range(
    ver: &DiffVersion<'_>,
    tree: &Tree,
    lang: LangId,
    byte_range: Range<usize>,
    skip_name_byte: Option<Range<usize>>,
) -> u64 {
    let src = &ver.src.data;
    let lines = &ver.src.lines;
    let outline = ver.outline;
    let mut hasher = Xxh3::new();
    let mut cursor = tree.root_node().walk();
    let mut entered_depth = 0usize;
    let mut last_py_row = None;

    loop {
        let node = cursor.node();
        let start = node.start_byte();
        let end = node.end_byte();

        let contained = if start == end {
            start >= byte_range.start
                && (start < byte_range.end
                    || (start == byte_range.end && byte_range.end == src.len()))
        } else {
            start >= byte_range.start && end <= byte_range.end
        };
        let disjoint = if start == end {
            !contained
        } else {
            end <= byte_range.start || start >= byte_range.end
        };

        let mut descend = false;
        if !disjoint {
            if contained {
                if let Some(skip) = &skip_name_byte
                    && start == skip.start
                    && end == skip.end
                {
                    hash_py_indent(&mut hasher, lang, src, lines, node, &mut last_py_row);
                    hasher.update(&[TAG_NAME_PLACEHOLDER]);
                } else if is_comment_kind(node.kind()) {
                    if !matches!(outline.span_kind_at(start as u32), Some(SpanKind::Comment)) {
                        hash_directive_comment(
                            &mut hasher,
                            lang,
                            src,
                            lines,
                            node,
                            &mut last_py_row,
                        );
                    }
                } else if node.is_error() {
                    hash_py_indent(&mut hasher, lang, src, lines, node, &mut last_py_row);
                    let raw = slice_clamped(src, start, end);
                    hasher.update(&[TAG_ERROR]);
                    hasher.update(&(raw.len() as u32).to_le_bytes());
                    hasher.update(raw);
                } else if node.is_missing() {
                    hasher.update(&[TAG_MISSING]);
                    hasher.update(&node.kind_id().to_le_bytes());
                } else if node.child_count() == 0 {
                    let raw = slice_clamped(src, start, end);
                    if !should_skip_ws_leaf(node, raw, outline, lang) {
                        hash_py_indent(&mut hasher, lang, src, lines, node, &mut last_py_row);
                        hasher.update(&[TAG_LEAF]);
                        hasher.update(&node.kind_id().to_le_bytes());
                        hasher.update(&(raw.len() as u32).to_le_bytes());
                        hasher.update(raw);
                    }
                } else {
                    hasher.update(&[TAG_ENTER]);
                    hasher.update(&node.kind_id().to_le_bytes());
                    entered_depth += 1;
                    descend = true;
                }
            } else if is_comment_kind(node.kind()) {
                if !matches!(outline.span_kind_at(start as u32), Some(SpanKind::Comment)) {
                    hash_directive_comment(&mut hasher, lang, src, lines, node, &mut last_py_row);
                }
            } else if node.child_count() > 0 {
                descend = true;
            } else if !node.is_missing() {
                let raw = slice_clamped(src, start, end);
                if !should_skip_ws_leaf(node, raw, outline, lang) {
                    hash_py_indent(&mut hasher, lang, src, lines, node, &mut last_py_row);
                    hasher.update(&[TAG_LEAF]);
                    hasher.update(&node.kind_id().to_le_bytes());
                    hasher.update(&(raw.len() as u32).to_le_bytes());
                    hasher.update(raw);
                }
            }
        }

        if descend && cursor.goto_first_child() {
            continue;
        }
        if descend && entered_depth > 0 {
            hasher.update(&[TAG_LEAVE]);
            entered_depth -= 1;
        }

        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return hasher.digest();
            }
            if entered_depth > 0 {
                hasher.update(&[TAG_LEAVE]);
                entered_depth -= 1;
            }
        }
    }
}

fn comparable_trees<'a>(
    old: &'a DiffVersion<'a>,
    new: &'a DiffVersion<'a>,
) -> Option<(&'a Tree, &'a Tree, LangId)> {
    let lang = old.src.lang?;
    if new.src.lang != Some(lang)
        || lang.is_structured_data()
        || old.outline.luau != new.outline.luau
    {
        return None;
    }
    Some((old.tree?, new.tree?, lang))
}

/// Returns true when two parsed tree-sitter versions differ only in formatting or
/// non-directive comments (preserving directive comments and Python indentation).
pub fn is_cosmetic_only(old: &DiffVersion<'_>, new: &DiffVersion<'_>) -> bool {
    let Some((old_tree, new_tree, lang)) = comparable_trees(old, new) else {
        return false;
    };
    let h_old = hash_tree_range(old, old_tree, lang, 0..old.src.data.len(), None);
    let h_new = hash_tree_range(new, new_tree, lang, 0..new.src.data.len(), None);
    h_old == h_new
}

fn is_def_wrapper_kind(k: &str) -> bool {
    matches!(
        k,
        "decorated_definition"
            | "template_declaration"
            | "export_statement"
            | "ambient_declaration"
            | "lexical_declaration"
            | "variable_declaration"
    )
}

fn is_body_kind(k: &str) -> bool {
    matches!(
        k,
        "block"
            | "compound_statement"
            | "statement_block"
            | "declaration_list"
            | "field_declaration_list"
            | "class_body"
            | "enum_variant_list"
            | "function_body"
            | "body"
    )
}

fn find_symbol_name_byte_range(tree: &Tree, src: &Source, sym: &Symbol) -> Option<Range<usize>> {
    let def_start = src.offset_of_line(sym.def as usize);
    let def_end = src.offset_of_line(sym.def as usize + 1);
    let sym_end = src.offset_of_line(sym.end as usize + 1);
    let header_end = sym.collapse.map_or(sym_end, |(c, _)| {
        src.offset_of_line(c as usize).min(sym_end)
    });
    let want = sym.name.as_bytes();
    if want.is_empty() {
        return None;
    }
    let mut cursor = tree.root_node().walk();
    let mut fallback: Option<Range<usize>> = None;
    let mut depth = 0usize;
    let mut wrapper_depth: Option<usize> = None;

    loop {
        let node = cursor.node();
        let start = node.start_byte();
        let end = node.end_byte();
        let overlaps = end > def_start && start < sym_end;
        let mut descend = false;

        if overlaps {
            let at_def = node.start_position().row == sym.def as usize;
            if wrapper_depth.is_none() && at_def && is_def_wrapper_kind(node.kind()) {
                wrapper_depth = Some(depth);
            }
            let in_header = at_def || wrapper_depth.is_some();
            if in_header
                && let Some(name_node) = node.child_by_field_name("name")
                && slice_clamped(&src.data, name_node.start_byte(), name_node.end_byte()) == want
            {
                return Some(name_node.start_byte()..name_node.end_byte());
            }
            let own_body = node.parent().is_some_and(|p| p.start_byte() >= def_start)
                && (cursor.field_name() == Some("body") || is_body_kind(node.kind()));
            let skip_wrapper_meta = wrapper_depth.is_some()
                && matches!(node.kind(), "decorator" | "template_parameter_list");
            if !own_body && !skip_wrapper_meta {
                let leaf_limit = if wrapper_depth.is_some() {
                    header_end
                } else {
                    def_end
                };
                if fallback.is_none()
                    && node.child_count() == 0
                    && node.is_named()
                    && start >= def_start
                    && end <= leaf_limit
                    && slice_clamped(&src.data, start, end) == want
                {
                    fallback = Some(start..end);
                }
                if node.child_count() > 0 && (start < def_end || wrapper_depth.is_some()) {
                    descend = true;
                }
            }
        }

        if descend && cursor.goto_first_child() {
            depth += 1;
            continue;
        }
        loop {
            if wrapper_depth == Some(depth) {
                wrapper_depth = None;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return fallback;
            }
            depth -= 1;
        }
    }
}

fn find_word_in_slice(haystack: &[u8], needle: &[u8]) -> Option<Range<usize>> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut off = 0;
    while off + needle.len() <= haystack.len() {
        if let Some(rel) = memchr::memmem::find(&haystack[off..], needle) {
            let pos = off + rel;
            let end = pos + needle.len();
            let before_ok = pos == 0 || !is_ident(haystack[pos - 1]);
            let after_ok = end == haystack.len() || !is_ident(haystack[end]);
            if before_ok && after_ok {
                return Some(pos..end);
            }
            off = pos + 1;
        } else {
            break;
        }
    }
    None
}

fn symbol_name_range(ver: &DiffVersion<'_>, sym: &Symbol) -> Option<Range<usize>> {
    if let Some(tree) = ver.tree
        && let Some(r) = find_symbol_name_byte_range(tree, ver.src, sym)
    {
        return Some(r);
    }
    let last_header = sym
        .collapse
        .map_or(sym.end, |(c, _)| c.saturating_sub(1))
        .min(sym.def.saturating_add(16))
        .min(sym.end);
    for row in sym.def..=last_header {
        let idx = row as usize;
        if idx >= ver.src.line_count() {
            break;
        }
        let raw = ver.src.line(idx);
        let trimmed = trim_ascii_bytes(raw);
        if trimmed.is_empty()
            || trimmed.starts_with(b"@")
            || trimmed.starts_with(b"#[")
            || (trimmed.starts_with(b"template") && !trimmed.contains(&b'('))
        {
            continue;
        }
        let line_start = ver.src.offset_of_line(idx);
        if let Some(r) = find_word_in_slice(raw, sym.name.as_bytes()) {
            return Some((line_start + r.start)..(line_start + r.end));
        }
    }
    None
}

fn normalized_symbol_tokens(ver: &DiffVersion<'_>, sym: &Symbol) -> Vec<u64> {
    let range = line_byte_range(ver.src, sym.def, sym.end);
    let name_range = symbol_name_range(ver, sym);
    let bytes = slice_clamped(&ver.src.data, range.start, range.end);
    let mut buf = Vec::with_capacity(bytes.len());
    let mut pos = range.start;
    while pos < range.end {
        if let Some(nr) = &name_range
            && pos == nr.start
            && nr.end <= range.end
        {
            buf.push(0);
            pos = nr.end.max(pos + 1);
            continue;
        }
        if matches!(
            ver.outline.span_kind_at(pos as u32),
            Some(SpanKind::Comment)
        ) {
            let next = advance_past_span_abs(ver.outline, pos as u32, range.end);
            buf.push(b' ');
            pos = next.max(pos + 1);
            continue;
        }
        buf.push(ver.src.data[pos]);
        pos += 1;
    }
    let mut tokens = Vec::new();
    for tok in buf.split(|b| b.is_ascii_whitespace()) {
        if !tok.is_empty() {
            tokens.push(xxh3_64(tok));
        }
    }
    tokens
}

fn rename_exact_hash(ver: &DiffVersion<'_>, sym: &Symbol, lang: Option<LangId>) -> u64 {
    if let (Some(tree), Some(l)) = (ver.tree, lang)
        && !l.is_structured_data()
    {
        let range = line_byte_range(ver.src, sym.start, sym.end);
        let skip = find_symbol_name_byte_range(tree, ver.src, sym);
        return hash_tree_range(ver, tree, l, range, skip);
    }
    let tokens = normalized_symbol_tokens(ver, sym);
    let mut hasher = Xxh3::new();
    for tok in tokens {
        hasher.update(&tok.to_le_bytes());
    }
    hasher.digest()
}

fn compatible_kind(a: Kind, b: Kind) -> bool {
    a == b
        || matches!(
            (a, b),
            (Kind::Function, Kind::Method) | (Kind::Method, Kind::Function)
        )
}

fn multiset_jaccard_passes(a: &[u64], b: &[u64]) -> Option<(usize, usize)> {
    let (lo, hi) = if a.len() <= b.len() {
        (a.len(), b.len())
    } else {
        (b.len(), a.len())
    };
    if lo == 0 || lo * 2 < hi {
        return None;
    }
    let (mut i, mut j, mut inter) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    let union = a.len() + b.len() - inter;
    if union > 0 && inter * 5 >= union * 4 {
        Some((inter, union))
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OrphanKind {
    Blank,
    Import,
    Comment,
    Code,
}

fn advance_past_span_abs(outline: &Outline, abs: u32, limit: usize) -> usize {
    let idx = outline.spans.partition_point(|s| s.start <= abs);
    if idx > 0 {
        let span = outline.spans[idx - 1];
        if abs < span.end {
            return (span.end as usize).min(limit);
        }
    }
    (abs as usize + 1).min(limit)
}

fn classify_orphan_line(outline: &Outline, src: &Source, line_idx: u32) -> OrphanKind {
    let idx = line_idx as usize;
    if idx >= src.line_count() {
        return OrphanKind::Blank;
    }
    let raw = src.line(idx);
    let line_start = src.offset_of_line(idx);
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        if matches!(
            outline.span_kind_at(line_start as u32),
            Some(SpanKind::Import | SpanKind::ReExport)
        ) {
            return OrphanKind::Import;
        }
        return OrphanKind::Blank;
    }
    let mut saw_import = false;
    let mut saw_code = false;
    let mut saw_directive = false;
    let mut saw_comment = false;
    let line_end = line_start + raw.len();
    let mut pos = 0usize;
    while pos < raw.len() {
        if raw[pos].is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        let abs = (line_start + pos) as u32;
        match outline.span_kind_at(abs) {
            Some(SpanKind::Import | SpanKind::ReExport) => {
                saw_import = true;
                pos = advance_past_span_abs(outline, abs, line_end) - line_start;
            }
            Some(SpanKind::Comment) => {
                saw_comment = true;
                pos = advance_past_span_abs(outline, abs, line_end) - line_start;
            }
            Some(SpanKind::DirectiveComment) => {
                saw_directive = true;
                pos = advance_past_span_abs(outline, abs, line_end) - line_start;
            }
            Some(SpanKind::String) | None => {
                saw_code = true;
                break;
            }
        }
    }
    if saw_code {
        OrphanKind::Code
    } else if saw_import {
        OrphanKind::Import
    } else if saw_directive {
        OrphanKind::Code
    } else if saw_comment {
        OrphanKind::Comment
    } else {
        OrphanKind::Blank
    }
}

fn line_of_byte(lines: &[u32], byte: usize) -> u32 {
    lines
        .partition_point(|&o| (o as usize) <= byte)
        .saturating_sub(1) as u32
}

fn remaining_import_lines(
    outline: &Outline,
    src: &Source,
    near: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let mut blocks: Vec<(u32, u32)> = Vec::new();
    for s in &outline.spans {
        if matches!(s.kind, SpanKind::Import | SpanKind::ReExport) && s.end > s.start {
            let a = line_of_byte(&src.lines, s.start as usize);
            let b = line_of_byte(&src.lines, (s.end - 1) as usize);
            if outline.innermost_at(a).is_some() {
                continue;
            }
            if let Some(last) = blocks.last_mut()
                && !has_symbol_between(outline, last.1, a)
            {
                last.0 = last.0.min(a);
                last.1 = last.1.max(b);
            } else {
                blocks.push((a, b));
            }
        }
    }
    let best = match near {
        Some((oa, ob)) => blocks
            .into_iter()
            .min_by_key(|&(a, b)| oa.saturating_sub(b).max(a.saturating_sub(ob)))?,
        None => *blocks.first()?,
    };
    Some(best)
}

/// Enclosing symbol or orphan region (`imports` / `(top-level)`) for a hunk header.
pub fn hunk_label(
    g: &Group,
    old: Option<(&Outline, &Source)>,
    new: Option<(&Outline, &Source)>,
) -> Option<String> {
    if let Some((o, src)) = new {
        for r in g.after.iter().filter(|r| !r.is_empty()) {
            if let Some(i) = o.innermost_at(r.start) {
                return Some(o.qualified_name(i));
            }
        }
        let mut saw_import = false;
        let mut saw_non_blank = false;
        for r in &g.after {
            for l in r.clone() {
                if let Some(i) = o.innermost_at(l) {
                    return Some(o.qualified_name(i));
                }
                match classify_orphan_line(o, src, l) {
                    OrphanKind::Import => {
                        saw_import = true;
                        saw_non_blank = true;
                    }
                    OrphanKind::Code | OrphanKind::Comment => saw_non_blank = true,
                    OrphanKind::Blank => {}
                }
            }
        }
        if saw_import {
            return Some("imports".to_string());
        }
        if saw_non_blank {
            return Some("(top-level)".to_string());
        }
    }
    if let Some((o, src)) = old {
        for r in g.before.iter().filter(|r| !r.is_empty()) {
            if let Some(i) = o.innermost_at(r.start) {
                return Some(o.qualified_name(i));
            }
        }
        let mut saw_import = false;
        let mut saw_non_blank = false;
        for r in &g.before {
            for l in r.clone() {
                if let Some(i) = o.innermost_at(l) {
                    return Some(o.qualified_name(i));
                }
                match classify_orphan_line(o, src, l) {
                    OrphanKind::Import => {
                        saw_import = true;
                        saw_non_blank = true;
                    }
                    OrphanKind::Code | OrphanKind::Comment => saw_non_blank = true,
                    OrphanKind::Blank => {}
                }
            }
        }
        if saw_import {
            return Some("imports".to_string());
        }
        if saw_non_blank {
            return Some("(top-level)".to_string());
        }
    }
    if new.is_some() || old.is_some() {
        Some("(top-level)".to_string())
    } else {
        None
    }
}

/// `(qualified name, occurrence)` keys so overloads pair up in order.
fn keys(o: &Outline) -> Vec<(String, u32)> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    (0..o.symbols.len())
        .map(|i| {
            let q = o.qualified_name(i);
            let n = seen.entry(q.clone()).or_default();
            *n += 1;
            (q, *n)
        })
        .collect()
}

struct OrphanBucket {
    name: &'static str,
    new_lines: Option<(u32, u32)>,
    old_lines: Option<(u32, u32)>,
    comment_only: bool,
}

fn push_line_bounds(bounds: &mut Option<(u32, u32)>, line: u32) {
    *bounds = Some(match *bounds {
        Some((lo, hi)) => (lo.min(line), hi.max(line)),
        None => (line, line),
    });
}

fn has_symbol_between(outline: &Outline, end_a: u32, start_b: u32) -> bool {
    outline
        .symbols
        .iter()
        .any(|s| s.start > end_a && s.start < start_b)
}

/// Innermost symbols touched by the diff, classified by matching qualified
/// names, lazy AST structural equivalence, rename pairing, and orphan
/// (`imports` / `(top-level)`) attribution. Ordered by position in the new
/// file, removed symbols last.
pub fn symbol_changes(
    old: &DiffVersion<'_>,
    new: &DiffVersion<'_>,
    d: &DiffText,
) -> Vec<SymbolChange> {
    let (ok, nk) = (keys(old.outline), keys(new.outline));
    let old_idx: HashMap<&(String, u32), usize> =
        ok.iter().enumerate().map(|(i, k)| (k, i)).collect();
    let new_idx: HashMap<&(String, u32), usize> =
        nk.iter().enumerate().map(|(i, k)| (k, i)).collect();
    let mut touched_new = BTreeSet::new();
    let mut touched_old = BTreeSet::new();
    let mut orphan_imports: Vec<OrphanBucket> = Vec::new();
    let mut orphan_top: Vec<OrphanBucket> = Vec::new();

    for g in &d.groups {
        let mut new_imp = None;
        let mut old_imp = None;
        let mut new_code = None;
        let mut old_code = None;
        let mut new_comment = None;
        let mut old_comment = None;

        for r in &g.after {
            for l in r.clone() {
                if let Some(j) = new.outline.innermost_at(l) {
                    touched_new.insert(j);
                } else {
                    match classify_orphan_line(new.outline, new.src, l) {
                        OrphanKind::Import => push_line_bounds(&mut new_imp, l),
                        OrphanKind::Code => push_line_bounds(&mut new_code, l),
                        OrphanKind::Comment => push_line_bounds(&mut new_comment, l),
                        OrphanKind::Blank => {}
                    }
                }
            }
        }
        for r in &g.before {
            for l in r.clone() {
                if let Some(i) = old.outline.innermost_at(l) {
                    touched_old.insert(i);
                } else {
                    match classify_orphan_line(old.outline, old.src, l) {
                        OrphanKind::Import => push_line_bounds(&mut old_imp, l),
                        OrphanKind::Code => push_line_bounds(&mut old_code, l),
                        OrphanKind::Comment => push_line_bounds(&mut old_comment, l),
                        OrphanKind::Blank => {}
                    }
                }
            }
        }

        if new_imp.is_some() || old_imp.is_some() {
            orphan_imports.push(OrphanBucket {
                name: "imports",
                new_lines: new_imp,
                old_lines: old_imp,
                comment_only: false,
            });
        }

        if new_code.is_some() || old_code.is_some() {
            orphan_top.push(OrphanBucket {
                name: "(top-level)",
                new_lines: new_code,
                old_lines: old_code,
                comment_only: false,
            });
        } else if new_comment.is_some() || old_comment.is_some() {
            orphan_top.push(OrphanBucket {
                name: "(top-level)",
                new_lines: new_comment,
                old_lines: old_comment,
                comment_only: true,
            });
        }
    }

    for &i in &touched_old {
        if let Some(&j) = new_idx.get(&ok[i]) {
            touched_new.insert(j);
        }
    }

    let trees = comparable_trees(old, new);
    let mut out = Vec::new();
    let mut unmatched_added: Vec<usize> = Vec::new();
    let mut unmatched_removed: Vec<usize> = Vec::new();

    for &j in &touched_new {
        let s = &new.outline.symbols[j];
        match old_idx.get(&nk[j]) {
            None => unmatched_added.push(j),
            Some(&i) => {
                let old_s = &old.outline.symbols[i];
                let cosmetic = trees.is_some_and(|(ot, nt, lang)| {
                    let h_old = hash_tree_range(
                        old,
                        ot,
                        lang,
                        line_byte_range(old.src, old_s.start, old_s.end),
                        None,
                    );
                    let h_new = hash_tree_range(
                        new,
                        nt,
                        lang,
                        line_byte_range(new.src, s.start, s.end),
                        None,
                    );
                    h_old == h_new
                });
                let change = if cosmetic {
                    Change::Cosmetic
                } else if old_s.label != s.label {
                    Change::Signature(old_s.label.clone())
                } else {
                    Change::Body
                };
                out.push(SymbolChange {
                    name: nk[j].0.clone(),
                    change,
                    lines: Some((s.start + 1, s.end + 1)),
                    label: s.label.clone(),
                });
            }
        }
    }
    for &i in &touched_old {
        if !new_idx.contains_key(&ok[i]) {
            unmatched_removed.push(i);
        }
    }

    let mut paired_old = vec![false; unmatched_removed.len()];
    let mut paired_new = vec![false; unmatched_added.len()];

    if !unmatched_added.is_empty() && !unmatched_removed.is_empty() {
        let shared_lang = trees.map(|(_, _, l)| l);
        let old_hashes: Vec<u64> = unmatched_removed
            .iter()
            .map(|&i| rename_exact_hash(old, &old.outline.symbols[i], shared_lang))
            .collect();
        let new_hashes: Vec<u64> = unmatched_added
            .iter()
            .map(|&j| rename_exact_hash(new, &new.outline.symbols[j], shared_lang))
            .collect();

        let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
        for (ri, &h) in old_hashes.iter().enumerate() {
            by_hash.entry(h).or_default().push(ri);
        }

        let mut exact_candidates: Vec<(u32, usize, usize)> = Vec::new();
        for (ai, &h) in new_hashes.iter().enumerate() {
            if let Some(ris) = by_hash.get(&h) {
                let ns = &new.outline.symbols[unmatched_added[ai]];
                for &ri in ris {
                    let os = &old.outline.symbols[unmatched_removed[ri]];
                    if compatible_kind(os.kind, ns.kind) {
                        let dist = os.start.abs_diff(ns.start);
                        exact_candidates.push((dist, ri, ai));
                    }
                }
            }
        }
        exact_candidates.sort_unstable();
        for (_, ri, ai) in exact_candidates {
            if paired_old[ri] || paired_new[ai] {
                continue;
            }
            paired_old[ri] = true;
            paired_new[ai] = true;
            let i = unmatched_removed[ri];
            let j = unmatched_added[ai];
            let s = &new.outline.symbols[j];
            out.push(SymbolChange {
                name: nk[j].0.clone(),
                change: Change::Renamed {
                    from: ok[i].0.clone(),
                    body_changed: false,
                },
                lines: Some((s.start + 1, s.end + 1)),
                label: s.label.clone(),
            });
        }

        let rem_old: Vec<usize> = (0..unmatched_removed.len())
            .filter(|&ri| !paired_old[ri])
            .collect();
        let rem_new: Vec<usize> = (0..unmatched_added.len())
            .filter(|&ai| !paired_new[ai])
            .collect();
        if !rem_old.is_empty()
            && !rem_new.is_empty()
            && rem_old.len() <= MAX_JACCARD_SIDE
            && rem_new.len() <= MAX_JACCARD_SIDE
        {
            let old_toks: Vec<Vec<u64>> = rem_old
                .iter()
                .map(|&ri| {
                    let mut v =
                        normalized_symbol_tokens(old, &old.outline.symbols[unmatched_removed[ri]]);
                    v.sort_unstable();
                    v
                })
                .collect();
            let new_toks: Vec<Vec<u64>> = rem_new
                .iter()
                .map(|&ai| {
                    let mut v =
                        normalized_symbol_tokens(new, &new.outline.symbols[unmatched_added[ai]]);
                    v.sort_unstable();
                    v
                })
                .collect();

            struct FuzzyMatch {
                inter: usize,
                union: usize,
                dist: u32,
                ri: usize,
                ai: usize,
            }

            let mut fuzzy: Vec<FuzzyMatch> = Vec::new();
            for (oi, &ri) in rem_old.iter().enumerate() {
                let os = &old.outline.symbols[unmatched_removed[ri]];
                for (ni, &ai) in rem_new.iter().enumerate() {
                    let ns = &new.outline.symbols[unmatched_added[ai]];
                    if !compatible_kind(os.kind, ns.kind) {
                        continue;
                    }
                    if let Some((inter, union)) =
                        multiset_jaccard_passes(&old_toks[oi], &new_toks[ni])
                    {
                        let dist = os.start.abs_diff(ns.start);
                        fuzzy.push(FuzzyMatch {
                            inter,
                            union,
                            dist,
                            ri,
                            ai,
                        });
                    }
                }
            }
            fuzzy.sort_by(|a, b| {
                let lhs = (b.inter as u128) * (a.union as u128);
                let rhs = (a.inter as u128) * (b.union as u128);
                lhs.cmp(&rhs)
                    .then_with(|| a.dist.cmp(&b.dist))
                    .then_with(|| a.ri.cmp(&b.ri))
                    .then_with(|| a.ai.cmp(&b.ai))
            });
            for m in fuzzy {
                if paired_old[m.ri] || paired_new[m.ai] {
                    continue;
                }
                paired_old[m.ri] = true;
                paired_new[m.ai] = true;
                let i = unmatched_removed[m.ri];
                let j = unmatched_added[m.ai];
                let s = &new.outline.symbols[j];
                out.push(SymbolChange {
                    name: nk[j].0.clone(),
                    change: Change::Renamed {
                        from: ok[i].0.clone(),
                        body_changed: true,
                    },
                    lines: Some((s.start + 1, s.end + 1)),
                    label: s.label.clone(),
                });
            }
        }
    }

    for (ai, &j) in unmatched_added.iter().enumerate() {
        if !paired_new[ai] {
            let s = &new.outline.symbols[j];
            out.push(SymbolChange {
                name: nk[j].0.clone(),
                change: Change::Added,
                lines: Some((s.start + 1, s.end + 1)),
                label: s.label.clone(),
            });
        }
    }
    for (ri, &i) in unmatched_removed.iter().enumerate() {
        if !paired_old[ri] {
            out.push(SymbolChange {
                name: ok[i].0.clone(),
                change: Change::Removed,
                lines: None,
                label: old.outline.symbols[i].label.clone(),
            });
        }
    }

    struct ResolvedImport {
        new_lines: Option<(u32, u32)>,
        old_lines: Option<(u32, u32)>,
        can_cosmetic: bool,
    }

    let mut resolved_imports: Vec<ResolvedImport> = Vec::new();
    for bucket in orphan_imports {
        let (resolved, can_cosmetic) = match bucket.new_lines {
            Some(nl) => (Some(nl), bucket.old_lines.is_some()),
            None => (
                remaining_import_lines(new.outline, new.src, bucket.old_lines),
                false,
            ),
        };
        if let Some(prev) = resolved_imports.last_mut() {
            let merge = match (prev.new_lines, resolved) {
                (Some((pa, pb)), Some((na, nb))) => {
                    let (a, b) = if pb <= na { (pb, na) } else { (nb, pa) };
                    !has_symbol_between(new.outline, a, b)
                }
                (None, None) => true,
                _ => false,
            };
            if merge {
                if let (Some((pa, pb)), Some((na, nb))) = (prev.new_lines, resolved) {
                    prev.new_lines = Some((pa.min(na), pb.max(nb)));
                }
                prev.old_lines = match (prev.old_lines, bucket.old_lines) {
                    (Some((pa, pb)), Some((oa, ob))) => Some((pa.min(oa), pb.max(ob))),
                    _ => None,
                };
                prev.can_cosmetic = prev.can_cosmetic && can_cosmetic;
                continue;
            }
        }
        resolved_imports.push(ResolvedImport {
            new_lines: resolved,
            old_lines: bucket.old_lines,
            can_cosmetic,
        });
    }

    for imp in resolved_imports {
        match imp.new_lines {
            Some((a, b)) => {
                let cosmetic = imp.can_cosmetic
                    && imp
                        .old_lines
                        .zip(trees)
                        .is_some_and(|((oa, ob), (ot, nt, lang))| {
                            let h_old = hash_tree_range(
                                old,
                                ot,
                                lang,
                                line_byte_range(old.src, oa, ob),
                                None,
                            );
                            let h_new = hash_tree_range(
                                new,
                                nt,
                                lang,
                                line_byte_range(new.src, a, b),
                                None,
                            );
                            h_old == h_new
                        });
                out.push(SymbolChange {
                    name: "imports".to_string(),
                    change: if cosmetic {
                        Change::Cosmetic
                    } else {
                        Change::Orphan
                    },
                    lines: Some((a + 1, b + 1)),
                    label: String::new(),
                });
            }
            None => out.push(SymbolChange {
                name: "imports".to_string(),
                change: Change::Removed,
                lines: None,
                label: String::new(),
            }),
        }
    }

    for bucket in orphan_top {
        match bucket.new_lines {
            Some((a, b)) => {
                let cosmetic = bucket.comment_only
                    || bucket
                        .old_lines
                        .zip(trees)
                        .is_some_and(|((oa, ob), (ot, nt, lang))| {
                            let h_old = hash_tree_range(
                                old,
                                ot,
                                lang,
                                line_byte_range(old.src, oa, ob),
                                None,
                            );
                            let h_new = hash_tree_range(
                                new,
                                nt,
                                lang,
                                line_byte_range(new.src, a, b),
                                None,
                            );
                            h_old == h_new
                        });
                out.push(SymbolChange {
                    name: bucket.name.to_string(),
                    change: if cosmetic {
                        Change::Cosmetic
                    } else {
                        Change::Orphan
                    },
                    lines: Some((a + 1, b + 1)),
                    label: String::new(),
                });
            }
            None => out.push(SymbolChange {
                name: bucket.name.to_string(),
                change: if bucket.comment_only {
                    Change::Cosmetic
                } else {
                    Change::Removed
                },
                lines: None,
                label: String::new(),
            }),
        }
    }

    out.sort_by_key(|c| match c.lines {
        Some((a, _)) => (0u8, a),
        None => (1u8, u32::MAX),
    });
    out
}

/// One line per changed symbol (at most `max`), e.g.
/// `  Parser.parse [40-72]: body changed, signature unchanged`.
pub fn render_changes(changes: &[SymbolChange], max: usize) -> String {
    if changes.is_empty() {
        return String::new();
    }
    let mut t = String::from("symbols:\n");
    for c in changes.iter().take(max) {
        t.push_str("  ");
        match &c.change {
            Change::Renamed { from, body_changed } => {
                t.push_str(from);
                t.push_str(" -> ");
                t.push_str(&c.name);
                if let Some((a, b)) = c.lines {
                    t.push_str(&format!(" [{a}-{b}]"));
                }
                if *body_changed {
                    t.push_str(": renamed + body changed");
                } else {
                    t.push_str(": renamed");
                }
            }
            _ => {
                t.push_str(&c.name);
                if let Some((a, b)) = c.lines {
                    t.push_str(&format!(" [{a}-{b}]"));
                }
                match &c.change {
                    Change::Body => t.push_str(": body changed, signature unchanged"),
                    Change::Signature(old) => {
                        t.push_str(&format!(": signature changed: `{old}` → `{}`", c.label))
                    }
                    Change::Cosmetic => t.push_str(": formatting/comments only"),
                    Change::Orphan => t.push_str(": changed"),
                    Change::Added => t.push_str(&format!(": added `{}`", c.label)),
                    Change::Removed => t.push_str(": removed"),
                    Change::Renamed { .. } => unreachable!(),
                }
            }
        }
        t.push('\n');
    }
    if changes.len() > max {
        t.push_str(&format!("  … {} more\n", changes.len() - max));
    }
    t
}

/// Line coordinates from one unified-diff `@@ -a[,b] +c[,d] @@` hunk header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
}

/// Unified-diff hunks grouped by repository-relative file path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHunks {
    pub path: String,
    pub hunks: Vec<GitHunk>,
}

fn unquote_git_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'0'..=b'7' if i + 3 < bytes.len() => {
                    let mut val = 0u16;
                    let mut ok = true;
                    for &d in &bytes[i + 1..i + 4] {
                        if (b'0'..=b'7').contains(&d) {
                            val = val * 8 + u16::from(d - b'0');
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if ok && val <= 255 {
                        out.push(val as u8);
                        i += 4;
                    } else {
                        out.push(bytes[i + 1]);
                        i += 2;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_diff_header_path(raw: &str, prefix: &str) -> Option<String> {
    let trimmed = raw.split('\t').next().unwrap_or(raw).trim_end();
    if trimmed == "/dev/null" {
        return None;
    }
    let unquoted = unquote_git_path(trimmed);
    let path = unquoted.strip_prefix(prefix).unwrap_or(&unquoted);
    (!path.is_empty()).then(|| path.to_string())
}

fn parse_ascii_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_hunk_range(part: &str) -> Option<(u32, u32)> {
    match part.split_once(',') {
        Some((start, count)) => Some((parse_ascii_u32(start)?, parse_ascii_u32(count)?)),
        None => Some((parse_ascii_u32(part)?, 1)),
    }
}

fn parse_hunk_header(line: &str) -> Option<GitHunk> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let mut parts = rest[..end].split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    if parts.next().is_some() {
        return None;
    }
    let (old_start, old_count) = parse_hunk_range(old_part)?;
    let (new_start, new_count) = parse_hunk_range(new_part)?;
    Some(GitHunk {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

/// Parse `git diff --unified=0` output into per-file [`GitHunk`] coordinates.
///
/// Handles `/dev/null` additions and deletions, omitted counts (defaulting to 1),
/// `0`-count hunks, and quoted paths cleanly.
pub fn parse_unified_zero_hunks(diff: &str) -> Vec<FileHunks> {
    let mut out = Vec::new();
    let mut old_path: Option<String> = None;
    let mut cur_path: Option<String> = None;
    let mut cur_hunks: Vec<GitHunk> = Vec::new();
    let mut old_rem: u32 = 0;
    let mut new_rem: u32 = 0;

    let flush =
        |out: &mut Vec<FileHunks>, cur_path: &mut Option<String>, cur_hunks: &mut Vec<GitHunk>| {
            if let Some(path) = cur_path.take()
                && !cur_hunks.is_empty()
            {
                out.push(FileHunks {
                    path,
                    hunks: std::mem::take(cur_hunks),
                });
            } else {
                cur_hunks.clear();
            }
        };

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if old_rem > 0 || new_rem > 0 {
            if line.starts_with('-') && old_rem > 0 {
                old_rem -= 1;
                continue;
            }
            if line.starts_with('+') && new_rem > 0 {
                new_rem -= 1;
                continue;
            }
            if line.starts_with(' ') && old_rem > 0 && new_rem > 0 {
                old_rem -= 1;
                new_rem -= 1;
                continue;
            }
            if line.starts_with('\\') {
                continue;
            }
            old_rem = 0;
            new_rem = 0;
        }
        if line.starts_with("diff --git ") {
            flush(&mut out, &mut cur_path, &mut cur_hunks);
            old_path = None;
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if !cur_hunks.is_empty() {
                flush(&mut out, &mut cur_path, &mut cur_hunks);
            }
            old_path = parse_diff_header_path(rest, "a/");
            cur_path = None;
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            cur_path = parse_diff_header_path(rest, "b/").or_else(|| old_path.clone());
        } else if let Some(hunk) = parse_hunk_header(line)
            && cur_path.is_some()
        {
            old_rem = hunk.old_count;
            new_rem = hunk.new_count;
            cur_hunks.push(hunk);
        }
    }
    flush(&mut out, &mut cur_path, &mut cur_hunks);
    out
}

fn validate_git_diff_args(args: &[&str]) -> Result<(), String> {
    for &arg in args {
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') && !matches!(arg, "--cached" | "--staged") {
            return Err(format!("disallowed git diff option: {arg}"));
        }
    }
    Ok(())
}

/// Run `git -C dir diff --unified=0 --no-color --no-ext-diff <args>` with
/// hook-inherited git environment variables cleared so linked worktrees never
/// read the wrong repository state.
///
/// Before `--`, only `--cached`, `--staged`, and non-option revision specs are
/// permitted; everything after `--` is forwarded as pathspecs.
pub fn git_worktree_diff_hunks(dir: &Path, args: &[&str]) -> Result<Vec<FileHunks>, String> {
    validate_git_diff_args(args)?;
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("diff")
        .arg("--unified=0")
        .arg("--no-color")
        .arg("--no-ext-diff")
        .arg("--no-relative")
        .arg("--no-textconv")
        .arg("--src-prefix=a/")
        .arg("--dst-prefix=b/")
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_IMPLICIT_WORK_TREE")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_SHALLOW_FILE")
        .env_remove("GIT_GRAFT_FILE")
        .env_remove("GIT_QUARANTINE_PATH")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS")
        .output()
        .map_err(|e| format!("failed to run git diff: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git diff failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_unified_zero_hunks(&stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_diff() {
        let old = b"a\nb\nc\nd\ne\nf\ng\n";
        let new = b"a\nb\nC\nd\ne\nf\ng\nh\n";
        let d = unified(old, new, 1);
        assert_eq!(d.added, 2);
        assert_eq!(d.removed, 1);
        assert_eq!(d.hunks, 2);
        let t = d.text();
        assert!(t.starts_with("@@ -2,3 +2,3 @@\n b\n-c\n+C\n d\n"));
        assert!(t.contains("+h\n"));
        assert_eq!(d.groups[0].after, vec![2..3]);
        let labeled = d.render(|_| Some("f".into()));
        assert!(labeled.starts_with("@@ -2,3 +2,3 @@ f\n"));
    }

    fn parsed(path: &str, text: &str) -> (Source, Outline, Option<Tree>) {
        let stamp = crate::source::Stamp {
            len: text.len() as u64,
            mtime_ns: 0,
            ino: 0,
            dev: 0,
        };
        let src = Source::from_bytes(
            std::path::PathBuf::from(path),
            text.as_bytes().to_vec(),
            stamp,
        );
        let lang = src.lang.expect("language detected");
        let (outline, tree) =
            crate::outline::parse_outline_with_tree(lang, &src.data, &src.lines).expect("parsed");
        (src, outline, tree)
    }

    fn analyze(path: &str, old_text: &str, new_text: &str) -> (bool, Vec<SymbolChange>, DiffText) {
        let (old_src, old_o, old_t) = parsed(path, old_text);
        let (new_src, new_o, new_t) = parsed(path, new_text);
        let diff = unified(&old_src.data, &new_src.data, 2);
        let old_v = DiffVersion::new(&old_src, &old_o, old_t.as_ref());
        let new_v = DiffVersion::new(&new_src, &new_o, new_t.as_ref());
        let cosmetic = is_cosmetic_only(&old_v, &new_v);
        let changes = symbol_changes(&old_v, &new_v, &diff);
        (cosmetic, changes, diff)
    }

    #[test]
    fn cosmetic_rustfmt_and_comments_only() {
        let old = "pub fn add(a:i32,b:i32)->i32{\nlet x=a+b;\nx\n}\n";
        let new = "/// Adds two integers.\npub fn add(a: i32, b: i32) -> i32 {\n    // sum\n    let x = a + b;\n    x\n}\n";
        let (cosmetic, changes, _) = analyze("src/lib.rs", old, new);
        assert!(cosmetic);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].change, Change::Cosmetic);
        assert_eq!(
            render_changes(&changes, 16),
            "symbols:\n  add [1-6]: formatting/comments only\n"
        );
    }

    #[test]
    fn python_indentation_change_is_structural() {
        let base =
            "def calc(x):\n    if x > 0:\n        y = x + 1\n        return y\n    return 0\n";
        let dedented =
            "def calc(x):\n    if x > 0:\n        y = x + 1\n    return y\n    return 0\n";
        let (cosmetic, changes, _) = analyze("app.py", base, dedented);
        assert!(!cosmetic);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "calc");
        assert_eq!(changes[0].change, Change::Body);

        let reindented = "def calc(x):\n  if x > 0:\n    y = x + 1\n    return y\n  return 0\n";
        let (cosmetic2, changes2, _) = analyze("app.py", base, reindented);
        assert!(!cosmetic2);
        assert_eq!(changes2.len(), 1);
        assert_eq!(changes2[0].change, Change::Body);

        let comment_only = "def calc(x):\n    # check positive\n    if x>0:\n        y = x+1\n\n        return y\n    return 0\n";
        let (cosmetic3, _, _) = analyze("app.py", base, comment_only);
        assert!(cosmetic3);
    }

    #[test]
    fn directive_comments_are_structural() {
        let ts_old = "export function readVal(x: any): number {\n  return x.val;\n}\n";
        let ts_new =
            "export function readVal(x: any): number {\n  // @ts-ignore\n  return x.val;\n}\n";
        let (cosmetic_ts, changes_ts, _) = analyze("util.ts", ts_old, ts_new);
        assert!(!cosmetic_ts);
        assert_eq!(changes_ts.len(), 1);
        assert_eq!(changes_ts[0].change, Change::Body);

        let py_old = "def fetch(url):\n    return get(url)\n";
        let py_new = "def fetch(url):\n    return get(url)  # noqa: E501\n";
        let (cosmetic_py, changes_py, _) = analyze("fetch.py", py_old, py_new);
        assert!(!cosmetic_py);
        assert_eq!(changes_py.len(), 1);
        assert_eq!(changes_py[0].change, Change::Body);

        let go_old = "package assets\n\nimport _ \"embed\"\n\n//go:embed a.txt\nvar data string\n";
        let go_new = "package assets\n\nimport _ \"embed\"\n\n//go:embed b.txt\nvar data string\n";
        let (cosmetic_go, _, _) = analyze("embed.go", go_old, go_new);
        assert!(!cosmetic_go);
    }

    #[test]
    fn mixed_cosmetic_and_logic_symbols() {
        let old = "pub fn alpha(x: i32) -> i32 {\n    x+1\n}\n\npub fn beta(x: i32) -> i32 {\n    x + 2\n}\n";
        let new = "pub fn alpha(x: i32) -> i32 {\n    // formatted\n    x + 1\n}\n\npub fn beta(x: i32) -> i32 {\n    x * 2\n}\n";
        let (cosmetic, changes, _) = analyze("src/lib.rs", old, new);
        assert!(!cosmetic);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].name, "alpha");
        assert_eq!(changes[0].change, Change::Cosmetic);
        assert_eq!(changes[1].name, "beta");
        assert_eq!(changes[1].change, Change::Body);
        let rendered = render_changes(&changes, 16);
        assert!(
            rendered.contains("alpha [1-4]: formatting/comments only\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("beta [6-8]: body changed, signature unchanged\n"),
            "{rendered}"
        );
    }

    #[test]
    fn rename_exact_fuzzy_and_unrelated() {
        let old_exact = "pub fn a(x: i32, y: i32) -> i32 {\n    let s = x + y;\n    s * 2\n}\n";
        let new_exact = "pub fn b(x: i32, y: i32) -> i32 {\n    let s = x + y;\n    s * 2\n}\n";
        let (_, changes, _) = analyze("src/lib.rs", old_exact, new_exact);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "b");
        assert_eq!(
            changes[0].change,
            Change::Renamed {
                from: "a".to_string(),
                body_changed: false,
            }
        );
        let rendered = render_changes(&changes, 16);
        assert!(rendered.contains("a -> b [1-4]: renamed\n"), "{rendered}");

        let old_fuzzy = "pub fn compute_old(a: i32, b: i32) -> i32 {\n    let sum = a + b;\n    let doubled = sum * 2;\n    let clamped = doubled.min(100);\n    clamped + 1\n}\n";
        let new_fuzzy = "pub fn compute_new(a: i32, b: i32) -> i32 {\n    let sum = a + b;\n    let doubled = sum * 2;\n    let clamped = doubled.min(200);\n    clamped + 1\n}\n";
        let (_, changes_f, _) = analyze("src/lib.rs", old_fuzzy, new_fuzzy);
        assert_eq!(changes_f.len(), 1);
        assert_eq!(
            changes_f[0].change,
            Change::Renamed {
                from: "compute_old".to_string(),
                body_changed: true,
            }
        );
        let rendered_f = render_changes(&changes_f, 16);
        assert!(
            rendered_f.contains("compute_old -> compute_new [1-6]: renamed + body changed\n"),
            "{rendered_f}"
        );

        let old_unrel =
            "pub fn parse_port(s: &str) -> Option<u16> {\n    s.trim().parse::<u16>().ok()\n}\n";
        let new_unrel = "pub fn format_duration(ms: u64) -> String {\n    format!(\"{ms}ms\")\n}\n";
        let (_, changes_u, _) = analyze("src/lib.rs", old_unrel, new_unrel);
        assert_eq!(changes_u.len(), 2);
        assert_eq!(changes_u[0].name, "format_duration");
        assert_eq!(changes_u[0].change, Change::Added);
        assert_eq!(changes_u[1].name, "parse_port");
        assert_eq!(changes_u[1].change, Change::Removed);
    }

    #[test]
    fn import_and_top_level_orphan_attribution() {
        let old = "use std::io;\n\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let new = "use std::collections::HashMap;\nuse std::io;\n\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let (old_src, old_o, old_t) = parsed("src/lib.rs", old);
        let (new_src, new_o, new_t) = parsed("src/lib.rs", new);
        let diff = unified(&old_src.data, &new_src.data, 2);
        let changes = symbol_changes(
            &DiffVersion::new(&old_src, &old_o, old_t.as_ref()),
            &DiffVersion::new(&new_src, &new_o, new_t.as_ref()),
            &diff,
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "imports");
        assert_eq!(changes[0].lines, Some((1, 1)));
        assert_eq!(changes[0].change, Change::Orphan);
        assert_eq!(
            hunk_label(
                &diff.groups[0],
                Some((&old_o, &old_src)),
                Some((&new_o, &new_src))
            ),
            Some("imports".to_string())
        );

        let top_old = "print('a')\n\ndef foo():\n    return 1\n";
        let top_new = "print('b')\n\ndef foo():\n    return 1\n";
        let (t_old_src, t_old_o, t_old_t) = parsed("script.py", top_old);
        let (t_new_src, t_new_o, t_new_t) = parsed("script.py", top_new);
        let t_diff = unified(&t_old_src.data, &t_new_src.data, 2);
        let t_changes = symbol_changes(
            &DiffVersion::new(&t_old_src, &t_old_o, t_old_t.as_ref()),
            &DiffVersion::new(&t_new_src, &t_new_o, t_new_t.as_ref()),
            &t_diff,
        );
        assert_eq!(t_changes.len(), 1);
        assert_eq!(t_changes[0].name, "(top-level)");
        assert_eq!(t_changes[0].lines, Some((1, 1)));
        assert_eq!(
            hunk_label(
                &t_diff.groups[0],
                Some((&t_old_o, &t_old_src)),
                Some((&t_new_o, &t_new_src))
            ),
            Some("(top-level)".to_string())
        );
    }

    #[test]
    fn string_whitespace_change_is_not_cosmetic() {
        let old = "pub fn sep() -> &'static str {\n    \" \"\n}\n";
        let new = "pub fn sep() -> &'static str {\n    \"  \"\n}\n";
        let (cosmetic, changes, _) = analyze("src/lib.rs", old, new);
        assert!(!cosmetic);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].change, Change::Body);
    }

    #[test]
    fn delete_top_level_import_ignores_mod_tests_and_coalesces_split_hunks() {
        let old = "use std::collections::HashMap;\nuse std::fmt;\nuse std::io;\n\npub fn work() -> i32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn ok() {\n        assert_eq!(work(), 1);\n    }\n}\n";
        let new = "use std::fmt;\nuse std::io;\n\npub fn work() -> i32 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn ok() {\n        assert_eq!(work(), 1);\n    }\n}\n";
        let (cosmetic, changes, _) = analyze("src/lib.rs", old, new);
        assert!(!cosmetic);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "imports");
        assert_eq!(changes[0].lines, Some((1, 2)));
        assert_eq!(changes[0].change, Change::Orphan);

        let old_wide = "use a::A;\nuse b::B;\nuse c::C;\nuse d::D;\nuse e::E;\nuse f::F;\nuse g::G;\nuse h::H;\n\npub fn work() -> i32 {\n    1\n}\n";
        let new_wide = "use b::B;\nuse c::C;\nuse d::D;\nuse e::E;\nuse f::F;\nuse g::G;\nuse h::H;\nuse i::I;\n\npub fn work() -> i32 {\n    1\n}\n";
        let (_, changes_wide, _) = analyze("src/lib.rs", old_wide, new_wide);
        assert_eq!(changes_wide.len(), 1);
        assert_eq!(changes_wide[0].name, "imports");
        assert_eq!(changes_wide[0].lines, Some((1, 8)));
        assert_eq!(changes_wide[0].change, Change::Orphan);
    }

    #[test]
    fn decorated_python_and_cpp_template_renames_pair_as_exact_rename() {
        let py_old = "@decorator\ndef old_fn(x):\n    return x + 1\n";
        let py_new = "@decorator\ndef new_fn(x):\n    return x + 1\n";
        let (_, py_changes, _) = analyze("app.py", py_old, py_new);
        assert_eq!(py_changes.len(), 1);
        assert_eq!(
            py_changes[0].change,
            Change::Renamed {
                from: "old_fn".to_string(),
                body_changed: false,
            }
        );

        let py_method_old =
            "class Svc:\n    @staticmethod\n    def old_m(x):\n        return x * 2\n";
        let py_method_new =
            "class Svc:\n    @staticmethod\n    def new_m(x):\n        return x * 2\n";
        let (_, py_m_changes, _) = analyze("svc.py", py_method_old, py_method_new);
        assert_eq!(py_m_changes.len(), 1);
        assert_eq!(
            py_m_changes[0].change,
            Change::Renamed {
                from: "Svc.old_m".to_string(),
                body_changed: false,
            }
        );

        let cpp_old = "template <typename T>\nT old_add(T a, T b) {\n    return a + b;\n}\n";
        let cpp_new = "template <typename T>\nT new_add(T a, T b) {\n    return a + b;\n}\n";
        let (_, cpp_changes, _) = analyze("math.cpp", cpp_old, cpp_new);
        assert_eq!(cpp_changes.len(), 1);
        assert_eq!(
            cpp_changes[0].change,
            Change::Renamed {
                from: "old_add".to_string(),
                body_changed: false,
            }
        );
    }

    #[test]
    fn multiline_directive_comment_middle_line_edit_is_not_cosmetic() {
        let old = "/* eslint-disable\n   no-console\n   no-alert\n*/\n\nexport function run(x: number): number {\n  return x + 1;\n}\n";
        let new = "/* eslint-disable\n   no-debugger\n   no-alert\n*/\n\nexport function run(x: number): number {\n  return x + 2;\n}\n";
        let (cosmetic, changes, _) = analyze("app.ts", old, new);
        assert!(!cosmetic);
        let top = changes
            .iter()
            .find(|c| c.name == "(top-level)")
            .expect("top-level entry");
        assert_eq!(top.change, Change::Orphan);
        assert_eq!(top.lines, Some((2, 2)));
        let sym = changes
            .iter()
            .find(|c| c.name == "run")
            .expect("run symbol entry");
        assert_eq!(sym.change, Change::Body);
    }

    #[test]
    fn structured_data_edits_are_never_cosmetic_only() {
        let (md_cosmetic, _, _) =
            analyze("README.md", "# Title\n\nhello\n", "# Title\n\n\nhello\n");
        assert!(!md_cosmetic);

        let (json_cosmetic, _, _) = analyze("config.json", "{\"a\":1}\n", "{\n  \"a\": 1\n}\n");
        assert!(!json_cosmetic);
    }

    #[test]
    fn parse_unified_zero_hunks_handles_all_hunk_shapes_and_dev_null() {
        let diff = "\
diff --git a/src/edit.rs b/src/edit.rs
index 1111111..2222222 100644
--- a/src/edit.rs
+++ b/src/edit.rs
@@ -10 +10 @@ fn single()
-old
+new
@@ -20,3 +20,5 @@ fn multi()
-a
-b
-c
+1
+2
+3
+4
+5
@@ -30,0 +33,2 @@ fn pure_add()
+added1
+added2
@@ -40,2 +44,0 @@ fn pure_del()
-gone1
-gone2
diff --git a/src/added.rs b/src/added.rs
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/src/added.rs
@@ -0,0 +1,3 @@
+fn a() {}
+fn b() {}
+fn c() {}
diff --git a/src/removed.rs b/src/removed.rs
deleted file mode 100644
index 4444444..0000000
--- a/src/removed.rs
+++ /dev/null
@@ -1,2 +0,0 @@
--- header-like line
-second line
diff --git a/assets/icon.png b/assets/icon.png
Binary files a/assets/icon.png and b/assets/icon.png differ
diff --git \"a/docs/my guide.md\" \"b/docs/my guide.md\"
index 5555555..6666666 100644
--- \"a/docs/my guide.md\"\t2026-01-01 00:00:00
+++ \"b/docs/my guide.md\"\t2026-01-01 00:00:00
@@ -5 +5 @@
--- old line
+++ new line
@@ -+7 +7 @@
";
        let got = parse_unified_zero_hunks(diff);
        assert_eq!(
            got,
            vec![
                FileHunks {
                    path: "src/edit.rs".to_string(),
                    hunks: vec![
                        GitHunk {
                            old_start: 10,
                            old_count: 1,
                            new_start: 10,
                            new_count: 1,
                        },
                        GitHunk {
                            old_start: 20,
                            old_count: 3,
                            new_start: 20,
                            new_count: 5,
                        },
                        GitHunk {
                            old_start: 30,
                            old_count: 0,
                            new_start: 33,
                            new_count: 2,
                        },
                        GitHunk {
                            old_start: 40,
                            old_count: 2,
                            new_start: 44,
                            new_count: 0,
                        },
                    ],
                },
                FileHunks {
                    path: "src/added.rs".to_string(),
                    hunks: vec![GitHunk {
                        old_start: 0,
                        old_count: 0,
                        new_start: 1,
                        new_count: 3,
                    }],
                },
                FileHunks {
                    path: "src/removed.rs".to_string(),
                    hunks: vec![GitHunk {
                        old_start: 1,
                        old_count: 2,
                        new_start: 0,
                        new_count: 0,
                    }],
                },
                FileHunks {
                    path: "docs/my guide.md".to_string(),
                    hunks: vec![GitHunk {
                        old_start: 5,
                        old_count: 1,
                        new_start: 5,
                        new_count: 1,
                    }],
                },
            ]
        );
    }

    #[test]
    fn git_worktree_diff_hunks_in_linked_worktree_ignores_poisoned_git_env() {
        const CHILD_ENV: &str = "SPEEDREAD_TEST_WORKTREE_DIFF_DIR";
        if let Ok(wt_dir) = std::env::var(CHILD_ENV) {
            let hunks = git_worktree_diff_hunks(Path::new(&wt_dir), &[]).unwrap();
            assert_eq!(
                hunks,
                vec![FileHunks {
                    path: "lib.rs".to_string(),
                    hunks: vec![GitHunk {
                        old_start: 2,
                        old_count: 1,
                        new_start: 2,
                        new_count: 2,
                    }],
                }]
            );
            return;
        }

        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);

        struct TempRepo(PathBuf);
        impl Drop for TempRepo {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let base = TempRepo(
            std::env::temp_dir().join(format!("speedread-gitdiff-{}-{n}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&base.0);
        let main_dir = base.0.join("main");
        let wt_dir = base.0.join("linked-wt");
        let bogus_dir = base.0.join("nonexistent-git-dir");
        std::fs::create_dir_all(&main_dir).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .arg("-c")
                .arg("user.name=Test")
                .arg("-c")
                .arg("user.email=test@example.com")
                .arg("-c")
                .arg("commit.gpgsign=false")
                .arg("-c")
                .arg("core.hooksPath=/dev/null")
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .expect("git must be available");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&main_dir, &["init", "-b", "main"]);
        std::fs::write(main_dir.join("lib.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
        run_git(&main_dir, &["add", "lib.rs"]);
        run_git(&main_dir, &["commit", "-m", "init"]);
        run_git(
            &main_dir,
            &[
                "worktree",
                "add",
                "-b",
                "wt-branch",
                wt_dir.to_str().unwrap(),
            ],
        );

        std::fs::write(
            wt_dir.join("lib.rs"),
            "fn a() {}\nfn b_updated() {}\nfn b_extra() {}\nfn c() {}\n",
        )
        .unwrap();

        let direct = git_worktree_diff_hunks(&wt_dir, &[]).unwrap();
        assert_eq!(
            direct,
            vec![FileHunks {
                path: "lib.rs".to_string(),
                hunks: vec![GitHunk {
                    old_start: 2,
                    old_count: 1,
                    new_start: 2,
                    new_count: 2,
                }],
            }]
        );

        let poisoned_raw = Command::new("git")
            .arg("-C")
            .arg(&wt_dir)
            .args(["diff", "--unified=0"])
            .env("GIT_DIR", &bogus_dir)
            .output()
            .unwrap();
        assert!(!poisoned_raw.status.success());

        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diff::tests::git_worktree_diff_hunks_in_linked_worktree_ignores_poisoned_git_env",
                "--nocapture",
            ])
            .env(CHILD_ENV, &wt_dir)
            .env("GIT_DIR", &bogus_dir)
            .env("GIT_WORK_TREE", &main_dir)
            .env("GIT_INDEX_FILE", base.0.join("bogus-index"))
            .env("GIT_COMMON_DIR", &bogus_dir)
            .output()
            .unwrap();
        let child_out = String::from_utf8_lossy(&child.stdout);
        let child_err = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success() && child_out.contains("1 passed"),
            "child test failed:\nstdout:\n{child_out}\nstderr:\n{child_err}"
        );

        run_git(&wt_dir, &["add", "lib.rs"]);
        let cached = git_worktree_diff_hunks(&wt_dir, &["--cached"]).unwrap();
        assert_eq!(cached, direct);

        let pathspec = git_worktree_diff_hunks(&wt_dir, &["--cached", "--", "lib.rs"]).unwrap();
        assert_eq!(pathspec, direct);

        let other_path = git_worktree_diff_hunks(&wt_dir, &["--cached", "--", "other.rs"]).unwrap();
        assert!(other_path.is_empty());

        for bad in [
            vec!["--output=/tmp/should-not-write"],
            vec!["--ext-diff"],
            vec!["--no-index", "a", "b"],
            vec!["--color=always"],
            vec!["--no-prefix"],
            vec!["-U3"],
        ] {
            assert!(
                git_worktree_diff_hunks(&wt_dir, &bad).is_err(),
                "expected error for disallowed args: {bad:?}"
            );
        }
    }
}
