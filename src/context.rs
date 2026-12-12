//! Ancestor context for search hits: the header lines of the syntax nodes
//! that enclose a line (the loop, condition, match arm … that governs it),
//! nearest preceding sibling early-exit guards, and negated `else` headers.
//!
//! Structural nesting uses a language-agnostic tree walk (multi-line named
//! non-headless nodes; see [`headless`]), layered with AST-driven guard and
//! `else`-condition extraction.

use tree_sitter::{Node, Tree};

use crate::outline::{Outline, squash};
use crate::render;
use crate::source::Source;

/// Ancestor lines shown per hit: the outermost and the innermost levels.
pub const MAX_SCOPES: usize = 8;

const MAX_COND_CHARS: usize = 80;

#[derive(Clone, Copy, Debug)]
enum CondShape {
    Raw {
        start: u32,
        end: u32,
    },
    UnaryNot {
        inner_start: u32,
        inner_end: u32,
    },
    BinaryCmp {
        lhs_start: u32,
        lhs_end: u32,
        op_start: u32,
        op_end: u32,
        rhs_start: u32,
        rhs_end: u32,
    },
}

#[derive(Clone, Copy, Debug)]
struct ElseCond {
    else_row: u32,
    else_end: u32,
    cond_start: u32,
    cond_end: u32,
    shape: CondShape,
}

#[derive(Clone, Copy, Debug)]
struct GuardSpan {
    guard_row: u32,
    effective_start: u32,
    effective_end: u32,
}

/// Multi-line nodes of one file as `(first row, last row)`, sorted by first
/// row, one entry per first row (the longest node starting there).
pub struct ScopeIndex {
    spans: Vec<(u32, u32)>,
    else_conds: Vec<ElseCond>,
    guards: Vec<GuardSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeEntry {
    pub row: u32,
    pub text: Option<String>,
}

fn last_row(n: Node<'_>) -> usize {
    let end = n.end_position();
    if end.column == 0 && end.row > n.start_position().row {
        end.row - 1
    } else {
        end.row
    }
}

/// A sequence container without a header of its own: it starts where its
/// first child starts and its next child begins on a later line at the same
/// (or a shallower) indentation. Python blocks, Go statement lists and
/// decorated definitions look like this; their first line is a sibling of the
/// hit, not something that encloses it. A JSX element does not: its children
/// are indented under the opening tag.
fn headless(n: Node<'_>) -> bool {
    let Some(first) = n.named_child(0) else {
        return false;
    };
    if first.start_byte() != n.start_byte() {
        return false;
    }
    let Some(second) = n.named_child(1) else {
        return false;
    };
    let (a, b) = (n.start_position(), second.start_position());
    b.row > a.row && b.column <= a.column
}

fn is_block_container(kind: &str) -> bool {
    matches!(
        kind,
        "block"
            | "statement_list"
            | "statement_block"
            | "compound_statement"
            | "statements"
            | "function_body"
            | "switch_case"
            | "switch_default"
            | "case_clause"
            | "default_clause"
    )
}

fn is_comment_node(kind: &str) -> bool {
    matches!(
        kind,
        "comment" | "line_comment" | "block_comment" | "multiline_comment"
    )
}

fn is_exit_stmt(mut n: Node<'_>) -> bool {
    if n.kind() == "expression_statement"
        && let Some(inner) = n.named_child(0)
    {
        n = inner;
    }
    matches!(
        n.kind(),
        "return_statement"
            | "return_expression"
            | "throw_statement"
            | "raise_statement"
            | "break_statement"
            | "break_expression"
            | "continue_statement"
            | "continue_expression"
            | "control_transfer_statement"
            | "goto_statement"
    )
}

fn body_always_exits(body: Node<'_>) -> bool {
    if is_exit_stmt(body) {
        return true;
    }
    let mut container = body;
    if container.kind() == "block" {
        let mut c = container.walk();
        let non_comment: Vec<Node<'_>> = container
            .named_children(&mut c)
            .filter(|ch| !is_comment_node(ch.kind()))
            .collect();
        if non_comment.len() == 1 && non_comment[0].kind() == "statement_list" {
            container = non_comment[0];
        }
    }
    if !matches!(
        container.kind(),
        "block" | "statement_list" | "statement_block" | "compound_statement" | "statements"
    ) {
        return false;
    }
    let mut c = container.walk();
    let stmts: Vec<Node<'_>> = container
        .named_children(&mut c)
        .filter(|ch| !is_comment_node(ch.kind()))
        .collect();
    !stmts.is_empty() && stmts.len() <= 4 && stmts.last().is_some_and(|&s| is_exit_stmt(s))
}

fn has_else_branch(n: Node<'_>) -> bool {
    if n.child_by_field_name("alternative").is_some() {
        return true;
    }
    let mut c = n.walk();
    n.children(&mut c)
        .any(|ch| matches!(ch.kind(), "else_clause" | "elif_clause" | "else"))
}

fn if_consequence<'t>(n: Node<'t>) -> Option<Node<'t>> {
    if let Some(body) = n.child_by_field_name("consequence") {
        return Some(body);
    }
    let mut c = n.walk();
    n.named_children(&mut c).find(|ch| {
        matches!(
            ch.kind(),
            "block" | "statement_block" | "compound_statement" | "statements"
        )
    })
}

fn swift_inline_if_body_exits(n: Node<'_>) -> bool {
    let mut c = n.walk();
    let mut in_braces = false;
    let mut stmts = Vec::new();
    for ch in n.children(&mut c) {
        if !in_braces {
            if ch.kind() == "{" {
                in_braces = true;
            }
            continue;
        }
        if ch.kind() == "}" {
            break;
        }
        if ch.is_named() && !is_comment_node(ch.kind()) {
            stmts.push(ch);
        }
    }
    !stmts.is_empty() && stmts.len() <= 4 && stmts.last().is_some_and(|&s| is_exit_stmt(s))
}

fn is_early_exit_guard(stmt: Node<'_>) -> bool {
    let mut n = stmt;
    if n.kind() == "expression_statement" {
        let mut c = n.walk();
        let mut named = n
            .named_children(&mut c)
            .filter(|ch| !is_comment_node(ch.kind()));
        let Some(first) = named.next() else {
            return false;
        };
        if named.next().is_some() {
            return false;
        }
        n = first;
    }
    match n.kind() {
        "guard_statement" => true,
        "let_declaration" => {
            if let Some(alt) = n.child_by_field_name("alternative") {
                return body_always_exits(alt);
            }
            let mut c = n.walk();
            let mut saw_else = false;
            for ch in n.children(&mut c) {
                if ch.kind() == "else" {
                    saw_else = true;
                } else if saw_else && ch.is_named() {
                    return body_always_exits(ch);
                }
            }
            false
        }
        "if_statement" | "if_expression" => {
            !has_else_branch(n)
                && if_consequence(n)
                    .map_or_else(|| swift_inline_if_body_exits(n), body_always_exits)
        }
        _ => false,
    }
}

fn extract_guard_span(n: Node<'_>) -> Option<GuardSpan> {
    let parent = n.parent()?;
    if !is_block_container(parent.kind()) {
        return None;
    }
    if !is_early_exit_guard(n) {
        return None;
    }
    let guard_row = n.start_position().row as u32;
    let guard_end = last_row(n) as u32;
    let block_end = last_row(parent) as u32;
    let effective_start = guard_end.saturating_add(1);
    (effective_start <= block_end).then_some(GuardSpan {
        guard_row,
        effective_start,
        effective_end: block_end,
    })
}

fn unwrap_cond_node<'t>(mut n: Node<'t>) -> Node<'t> {
    loop {
        if !matches!(n.kind(), "parenthesized_expression" | "condition_clause") {
            return n;
        }
        let mut c = n.walk();
        let mut named = n
            .named_children(&mut c)
            .filter(|ch| !is_comment_node(ch.kind()));
        let Some(first) = named.next() else {
            return n;
        };
        if named.next().is_some() {
            return n;
        }
        n = first;
    }
}

fn extract_cond_shape(node: Node<'_>) -> CondShape {
    let n = unwrap_cond_node(node);
    let raw = CondShape::Raw {
        start: n.start_byte() as u32,
        end: n.end_byte() as u32,
    };
    match n.kind() {
        "not_operator" => {
            if let Some(arg) = n
                .child_by_field_name("argument")
                .or_else(|| n.named_child(0))
            {
                let inner = unwrap_cond_node(arg);
                return CondShape::UnaryNot {
                    inner_start: inner.start_byte() as u32,
                    inner_end: inner.end_byte() as u32,
                };
            }
            raw
        }
        "unary_expression" | "prefix_expression" => {
            let mut c = n.walk();
            let has_bang = n
                .children(&mut c)
                .any(|ch| ch.kind() == "!" || (!ch.is_named() && ch.kind() == "not"));
            if !has_bang {
                return raw;
            }
            let arg = n
                .child_by_field_name("argument")
                .or_else(|| n.child_by_field_name("operand"))
                .or_else(|| {
                    let mut nc = n.walk();
                    n.named_children(&mut nc)
                        .find(|ch| !is_comment_node(ch.kind()) && ch.kind() != "prefix_operator")
                });
            if let Some(arg) = arg {
                let inner = unwrap_cond_node(arg);
                return CondShape::UnaryNot {
                    inner_start: inner.start_byte() as u32,
                    inner_end: inner.end_byte() as u32,
                };
            }
            raw
        }
        "binary_expression"
        | "comparison_operator"
        | "comparison_expression"
        | "equality_expression"
        | "infix_expression" => {
            let mut c = n.walk();
            let named: Vec<Node<'_>> = n
                .named_children(&mut c)
                .filter(|ch| !is_comment_node(ch.kind()))
                .collect();
            if named.len() == 2 && named[0].end_byte() <= named[1].start_byte() {
                return CondShape::BinaryCmp {
                    lhs_start: named[0].start_byte() as u32,
                    lhs_end: named[0].end_byte() as u32,
                    op_start: named[0].end_byte() as u32,
                    op_end: named[1].start_byte() as u32,
                    rhs_start: named[1].start_byte() as u32,
                    rhs_end: named[1].end_byte() as u32,
                };
            }
            raw
        }
        _ => raw,
    }
}

fn if_condition_info(n: Node<'_>) -> Option<(u32, u32, CondShape)> {
    if let Some(cond) = n.child_by_field_name("condition") {
        let shape = extract_cond_shape(cond);
        return Some((cond.start_byte() as u32, cond.end_byte() as u32, shape));
    }
    let mut c = n.walk();
    let mut nodes: Vec<Node<'_>> = Vec::new();
    for ch in n.children(&mut c) {
        if ch.kind() == "if" {
            continue;
        }
        if matches!(
            ch.kind(),
            "{" | "block" | "statement_block" | "compound_statement" | "statements"
        ) {
            break;
        }
        if ch.is_named() && !is_comment_node(ch.kind()) {
            nodes.push(ch);
        }
    }
    let first = *nodes.first()?;
    let last = *nodes.last()?;
    let shape = if nodes.len() == 1 {
        extract_cond_shape(first)
    } else {
        CondShape::Raw {
            start: first.start_byte() as u32,
            end: last.end_byte() as u32,
        }
    };
    Some((first.start_byte() as u32, last.end_byte() as u32, shape))
}

fn is_else_if_node(n: Node<'_>) -> bool {
    let Some(parent) = n.parent() else {
        return false;
    };
    if parent.kind() == "else_clause" {
        return true;
    }
    if matches!(parent.kind(), "if_statement" | "if_expression") {
        if parent
            .child_by_field_name("alternative")
            .is_some_and(|alt| alt.id() == n.id())
        {
            return true;
        }
        if n.prev_sibling().is_some_and(|p| p.kind() == "else") {
            return true;
        }
    }
    false
}

fn extract_else_cond(n: Node<'_>) -> Option<ElseCond> {
    if !matches!(n.kind(), "if_statement" | "if_expression") || is_else_if_node(n) {
        return None;
    }
    let mut c = n.walk();
    if n.named_children(&mut c)
        .any(|ch| ch.kind() == "elif_clause")
    {
        return None;
    }
    let (cond_start, cond_end, shape) = if_condition_info(n)?;
    if let Some(alt) = n.child_by_field_name("alternative") {
        if alt.kind() == "else_clause" {
            let mut ac = alt.walk();
            let is_else_if = alt
                .named_children(&mut ac)
                .any(|ch| matches!(ch.kind(), "if_statement" | "if_expression"));
            if is_else_if {
                return None;
            }
            return Some(ElseCond {
                else_row: alt.start_position().row as u32,
                else_end: last_row(alt) as u32,
                cond_start,
                cond_end,
                shape,
            });
        }
        if matches!(alt.kind(), "if_statement" | "if_expression") {
            return None;
        }
        let else_row =
            alt.prev_sibling()
                .filter(|p| p.kind() == "else")
                .map_or(alt.start_position().row, |p| p.start_position().row) as u32;
        return Some(ElseCond {
            else_row,
            else_end: last_row(alt) as u32,
            cond_start,
            cond_end,
            shape,
        });
    }
    let mut sc = n.walk();
    let children: Vec<Node<'_>> = n.children(&mut sc).collect();
    for (idx, ch) in children.iter().enumerate() {
        if ch.kind() == "else" {
            let next_named = children[idx + 1..]
                .iter()
                .find(|x| x.is_named() && !is_comment_node(x.kind()));
            if next_named.is_some_and(|x| matches!(x.kind(), "if_statement" | "if_expression")) {
                return None;
            }
            return Some(ElseCond {
                else_row: ch.start_position().row as u32,
                else_end: last_row(n) as u32,
                cond_start,
                cond_end,
                shape,
            });
        }
    }
    None
}

impl ScopeIndex {
    pub fn build(tree: &Tree) -> ScopeIndex {
        let mut spans: Vec<(u32, u32)> = Vec::new();
        let mut else_conds: Vec<ElseCond> = Vec::new();
        let mut guards: Vec<GuardSpan> = Vec::new();
        let mut cur = tree.walk();
        'walk: loop {
            let n = cur.node();
            if n.is_named() && n.parent().is_some() {
                if let Some(g) = extract_guard_span(n) {
                    guards.push(g);
                }
                if let Some(ec) = extract_else_cond(n) {
                    if ec.else_end > ec.else_row {
                        spans.push((ec.else_row, ec.else_end));
                    }
                    else_conds.push(ec);
                }
            }
            let (a, b) = (n.start_position().row, last_row(n));
            if b > a {
                if n.is_named() && n.parent().is_some() && !headless(n) {
                    spans.push((a as u32, b as u32));
                }
                if cur.goto_first_child() {
                    continue;
                }
            }
            while !cur.goto_next_sibling() {
                if !cur.goto_parent() {
                    break 'walk;
                }
            }
        }
        spans.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        spans.dedup_by_key(|s| s.0);
        else_conds.sort_unstable_by_key(|e| e.else_row);
        else_conds.dedup_by_key(|e| e.else_row);
        ScopeIndex {
            spans,
            else_conds,
            guards,
        }
    }

    /// First rows (0-based, ascending) of the nodes that enclose `row` and
    /// start before it and after `floor`.
    pub fn ancestors(&self, row: u32, floor: Option<u32>) -> Vec<u32> {
        self.spans
            .iter()
            .take_while(|s| s.0 < row)
            .filter(|s| s.1 >= row && floor.is_none_or(|f| s.0 > f))
            .map(|s| s.0)
            .collect()
    }

    fn nearest_guard(&self, row: u32, floor: Option<u32>) -> Option<u32> {
        self.guards
            .iter()
            .filter(|g| {
                g.effective_start <= row
                    && row <= g.effective_end
                    && g.guard_row < row
                    && floor.is_none_or(|f| g.guard_row > f)
            })
            .map(|g| g.guard_row)
            .max()
    }

    fn else_cond(&self, row: u32) -> Option<ElseCond> {
        let idx = self
            .else_conds
            .binary_search_by_key(&row, |e| e.else_row)
            .ok()?;
        Some(self.else_conds[idx])
    }
}

fn strip_outer_parens(mut s: &str) -> &str {
    loop {
        let t = s.trim();
        let Some(inner) = t.strip_prefix('(').and_then(|x| x.strip_suffix(')')) else {
            return t;
        };
        let mut depth = 0usize;
        let mut balanced = true;
        for (i, b) in t.bytes().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && i + 1 < t.len() {
                        balanced = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if balanced && depth == 0 {
            s = inner;
        } else {
            return t;
        }
    }
}

fn flip_op_str(op: &str) -> Option<&'static str> {
    match op {
        "===" => Some("!=="),
        "!==" => Some("==="),
        "==" => Some("!="),
        "!=" => Some("=="),
        "<=" => Some(">"),
        ">=" => Some("<"),
        "<" => Some(">="),
        ">" => Some("<="),
        "not in" => Some("in"),
        "in" => Some("not in"),
        "is not" => Some("is"),
        "is" => Some("is not"),
        _ => None,
    }
}

fn negate_plain(inner: &str) -> String {
    if inner.bytes().any(|b| b.is_ascii_whitespace()) {
        format!("!({inner})")
    } else {
        format!("!{inner}")
    }
}

fn skip_quoted(bytes: &[u8], i: usize, quote: u8) -> Option<usize> {
    let mut j = i + 1;
    let n = bytes.len();
    while j < n {
        if bytes[j] == b'\\' && j + 1 < n {
            j += 2;
            continue;
        }
        if bytes[j] == quote {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn is_rust_ref_lifetime(bytes: &[u8], i: usize) -> bool {
    let mut j = i;
    while j > 0 && matches!(bytes[j - 1], b' ' | b'\t') {
        j -= 1;
    }
    j > 0 && bytes[j - 1] == b'&'
}

fn skip_turbofish(bytes: &[u8], i: usize) -> Option<usize> {
    if !bytes[i..].starts_with(b"::<") {
        return None;
    }
    let mut j = i + 3;
    let mut depth = 1usize;
    let n = bytes.len();
    while j < n {
        match bytes[j] {
            b'"' | b'`' => {
                j = skip_quoted(bytes, j, bytes[j])?;
            }
            b'\'' if !is_rust_ref_lifetime(bytes, j) => {
                if let Some(end) = skip_quoted(bytes, j, b'\'') {
                    j = end;
                } else {
                    j += 1;
                }
            }
            b'<' => {
                depth += 1;
                j += 1;
            }
            b'>' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => j += 1,
        }
    }
    None
}

struct TopLevelScan {
    disqualifying: bool,
    comparisons: Vec<(usize, &'static str)>,
}

fn scan_top_level_ops(s: &str) -> TopLevelScan {
    const DISQUALIFYING: &[&[u8]] = &[b"&&", b"||", b" and ", b" or ", b"?"];
    const COMPARISONS: &[&str] = &[
        "===", "!==", "==", "!=", "<=", ">=", " not in ", " is not ", " in ", " is ", "<", ">",
    ];
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut disqualifying = false;
    let mut comparisons = Vec::new();
    let mut i = 0usize;

    while i < n {
        let b = bytes[i];
        match b {
            b'"' | b'`' => {
                if let Some(end) = skip_quoted(bytes, i, b) {
                    i = end;
                } else {
                    break;
                }
                continue;
            }
            b'\'' => {
                if !is_rust_ref_lifetime(bytes, i)
                    && let Some(end) = skip_quoted(bytes, i, b'\'')
                {
                    i = end;
                    continue;
                }
                i += 1;
                continue;
            }
            b':' if bytes[i..].starts_with(b"::<") => {
                if let Some(end) = skip_turbofish(bytes, i) {
                    i = end;
                    continue;
                }
            }
            b'-' if bytes[i..].starts_with(b"->") => {
                i += 2;
                continue;
            }
            b'=' if bytes[i..].starts_with(b"=>") => {
                i += 2;
                continue;
            }
            b'<' if bytes[i..].starts_with(b"<-") || bytes[i..].starts_with(b"<<") => {
                i += 2;
                continue;
            }
            b'>' if bytes[i..].starts_with(b">>") => {
                i += 2;
                continue;
            }
            b'(' => {
                paren += 1;
                i += 1;
                continue;
            }
            b')' => {
                paren = paren.saturating_sub(1);
                i += 1;
                continue;
            }
            b'[' => {
                bracket += 1;
                i += 1;
                continue;
            }
            b']' => {
                bracket = bracket.saturating_sub(1);
                i += 1;
                continue;
            }
            b'{' => {
                brace += 1;
                i += 1;
                continue;
            }
            b'}' => {
                brace = brace.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if paren == 0 && bracket == 0 && brace == 0 {
            if let Some(op) = DISQUALIFYING.iter().find(|op| bytes[i..].starts_with(op)) {
                disqualifying = true;
                i += op.len();
                continue;
            }
            if let Some(&op) = COMPARISONS
                .iter()
                .find(|op| bytes[i..].starts_with(op.as_bytes()))
            {
                comparisons.push((i, op));
                i += op.len();
                continue;
            }
        }
        i += 1;
    }
    TopLevelScan {
        disqualifying,
        comparisons,
    }
}

pub fn flip_comparison(cond: &str) -> String {
    let clean = squash(cond);
    let inner = strip_outer_parens(&clean);
    if inner.is_empty() {
        return String::new();
    }
    let scan = scan_top_level_ops(inner);
    if !scan.disqualifying {
        if scan.comparisons.is_empty() {
            if let Some(rest) = inner.strip_prefix('!')
                && !rest.starts_with('=')
            {
                let rest = rest.trim_start();
                let rscan = scan_top_level_ops(rest);
                if !rscan.disqualifying && rscan.comparisons.is_empty() {
                    return strip_outer_parens(rest).to_string();
                }
            }
            if let Some(rest) = inner.strip_prefix("not ") {
                let rest = rest.trim_start();
                let rscan = scan_top_level_ops(rest);
                if !rscan.disqualifying && rscan.comparisons.is_empty() {
                    return strip_outer_parens(rest).to_string();
                }
            }
        } else if scan.comparisons.len() == 1 {
            let (pos, op) = scan.comparisons[0];
            let lhs = inner[..pos].trim_end();
            let rhs = inner[pos + op.len()..].trim_start();
            if !lhs.is_empty()
                && !rhs.is_empty()
                && let Some(flipped) = flip_op_str(op.trim())
            {
                return format!("{lhs} {flipped} {rhs}");
            }
        }
    }
    negate_plain(inner)
}

fn format_cond_from_ast(src: &[u8], ec: ElseCond) -> Option<String> {
    let slice = |s: u32, e: u32| -> Option<&str> {
        let (s, e) = (s as usize, e as usize);
        if s >= e || e > src.len() {
            return None;
        }
        std::str::from_utf8(&src[s..e]).ok()
    };
    match ec.shape {
        CondShape::UnaryNot {
            inner_start,
            inner_end,
        } => {
            let inner = squash(slice(inner_start, inner_end)?);
            let inner = strip_outer_parens(&inner);
            (!inner.is_empty()).then(|| inner.to_string())
        }
        CondShape::BinaryCmp {
            lhs_start,
            lhs_end,
            op_start,
            op_end,
            rhs_start,
            rhs_end,
        } => {
            let op = squash(slice(op_start, op_end)?);
            if let Some(flipped) = flip_op_str(&op) {
                let lhs = squash(slice(lhs_start, lhs_end)?);
                let rhs = squash(slice(rhs_start, rhs_end)?);
                if !lhs.is_empty() && !rhs.is_empty() {
                    return Some(format!("{lhs} {flipped} {rhs}"));
                }
            }
            let full = squash(slice(ec.cond_start, ec.cond_end)?);
            let inner = strip_outer_parens(&full);
            (!inner.is_empty()).then(|| negate_plain(inner))
        }
        CondShape::Raw { start, end } => {
            let cond_raw = slice(start, end)?;
            let negated = flip_comparison(cond_raw);
            (!negated.is_empty()).then_some(negated)
        }
    }
}

fn rewrite_bare_else_line(line: &str, negated: &str) -> Option<String> {
    let trimmed = line.trim();
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let after_brace = if let Some(rest) = trimmed.strip_prefix('}') {
        ("} ", rest.trim_start())
    } else {
        ("", trimmed)
    };
    let rest = after_brace.1.strip_prefix("else")?;
    let suffix = rest.trim();
    match suffix {
        "" => Some(format!("{indent}{}else ({negated})", after_brace.0)),
        "{" => Some(format!("{indent}{}else ({negated}) {{", after_brace.0)),
        ":" => Some(format!("{indent}{}else ({negated}):", after_brace.0)),
        _ => None,
    }
}

pub fn format_scope_line(index: &ScopeIndex, src: &Source, row: u32) -> Option<String> {
    let ec = index.else_cond(row)?;
    if (row as usize) >= src.line_count() {
        return None;
    }
    let negated = format_cond_from_ast(&src.data, ec)?;
    if negated.is_empty() || negated.chars().count() > MAX_COND_CHARS {
        return None;
    }
    let raw_line = std::str::from_utf8(src.line(row as usize)).ok()?;
    rewrite_bare_else_line(raw_line, &negated)
}

pub fn push_scope_line(
    out: &mut String,
    index: &ScopeIndex,
    src: &Source,
    row: u32,
    numbers: bool,
    max_line: usize,
) {
    if let Some(enriched) = format_scope_line(index, src, row) {
        render::push_line(
            out,
            row as usize + 1,
            enriched.as_bytes(),
            numbers,
            max_line,
        );
    } else {
        render::push_lines(
            out,
            src,
            row as usize,
            row as usize,
            numbers,
            max_line,
            usize::MAX,
        );
    }
}

/// Ancestor rows worth printing for a hit on `row` (0-based): below the
/// enclosing symbol's signature (its header already names it) and holding
/// more than punctuation.
pub fn scope_rows(
    index: &ScopeIndex,
    src: &Source,
    outline: Option<&Outline>,
    row: u32,
) -> Vec<u32> {
    let floor = outline
        .and_then(|o| o.innermost_at(row).map(|i| &o.symbols[i]))
        .map(|s| match s.collapse {
            Some((interior, _)) => s.def.max(interior.saturating_sub(1)),
            None => s.def,
        });
    let mut rows = index.ancestors(row, floor);
    if let Some(guard_row) = index.nearest_guard(row, floor) {
        rows.push(guard_row);
        rows.sort_unstable();
        rows.dedup();
    }
    rows.into_iter()
        .filter(|&r| {
            (r as usize) < src.line_count()
                && src
                    .line(r as usize)
                    .iter()
                    .any(|c| c.is_ascii_alphanumeric() || *c >= 0x80)
        })
        .collect()
}

pub fn scope_entries(
    index: &ScopeIndex,
    src: &Source,
    outline: Option<&Outline>,
    row: u32,
) -> Vec<ScopeEntry> {
    scope_rows(index, src, outline, row)
        .into_iter()
        .map(|r| ScopeEntry {
            row: r,
            text: format_scope_line(index, src, r),
        })
        .collect()
}

/// Keep at most [`MAX_SCOPES`] rows: the outermost, then the innermost.
/// Returns the kept rows and how many were dropped after the first.
pub fn cap(rows: Vec<u32>) -> (Vec<u32>, usize) {
    if rows.len() <= MAX_SCOPES {
        return (rows, 0);
    }
    let dropped = rows.len() - MAX_SCOPES;
    let mut kept = vec![rows[0]];
    kept.extend_from_slice(&rows[rows.len() - (MAX_SCOPES - 1)..]);
    (kept, dropped)
}
