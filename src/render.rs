//! Text rendering primitives.
//!
//! Line format is `N<TAB>text`: unpadded numbers plus a tab measured cheapest
//! among unambiguous formats (1.8 tokens/line on o200k vs 4.6 for the
//! `%6d→` format common in agent harnesses), and the tab keeps content
//! whitespace unambiguous for exact-match edits.

use std::collections::HashSet;

use crate::lang::LangId;
use crate::outline::{Outline, SpanKind, Symbol};
use crate::source::Source;

const MAX_SKELETON_RANGE_LINKS: usize = 4;
const MAX_OUTLINE_HEADING_LINKS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationStyle {
    /// Markdown file/heading links: ` → target1, target2`.
    Links,
    /// Same-file code call hints: ` -> helper1, helper2` on skeleton markers
    /// and ` ⋯ -> helper1, helper2` on outline lines.
    Calls,
}

/// Lines longer than this are cut (minified/generated content).
pub const MAX_LINE: usize = 2000;
pub const MAX_LINE_FULL: usize = 8000;

pub fn push_num(out: &mut String, n: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut v = n;
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    // SAFETY: ASCII digits.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[i..]) });
}

pub fn digits(n: usize) -> usize {
    let mut d = 1;
    let mut v = n;
    while v >= 10 {
        v /= 10;
        d += 1;
    }
    d
}

/// Push `text` (lossy UTF-8), cutting at `max` bytes on a char boundary.
pub fn push_text(out: &mut String, text: &[u8], max: usize) {
    if text.len() <= max {
        out.push_str(&String::from_utf8_lossy(text));
        return;
    }
    let s = String::from_utf8_lossy(&text[..max]);
    let mut cut = s.len();
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    out.push_str(&s[..cut]);
    out.push_str(" … [+");
    push_num(out, text.len() - max);
    out.push_str(" chars]");
}

/// One numbered line (`lineno` is 1-based).
pub fn push_line(out: &mut String, lineno: usize, text: &[u8], numbers: bool, max: usize) {
    if numbers {
        push_num(out, lineno);
        out.push('\t');
    }
    push_text(out, text, max);
    out.push('\n');
}

/// Estimated bytes of `a..=b` rendered with numbers.
pub fn numbered_bytes(src: &Source, a: usize, b: usize, numbers: bool) -> usize {
    if src.lines.is_empty() || a > b {
        return 0;
    }
    let n = b - a + 1;
    let mut bytes = src.span_bytes(a, b);
    if numbers {
        bytes += n * (digits(b + 1) + 1);
    }
    bytes
}

/// Push lines `a..=b` (0-based), stopping before `max_bytes`. Returns the
/// last line rendered (or `None` if none fit).
pub fn push_lines(
    out: &mut String,
    src: &Source,
    a: usize,
    b: usize,
    numbers: bool,
    max_line: usize,
    max_bytes: usize,
) -> Option<usize> {
    let start_len = out.len();
    let mut last = None;
    for i in a..=b.min(src.line_count().saturating_sub(1)) {
        let before = out.len();
        push_line(out, i + 1, src.line(i), numbers, max_line);
        if out.len() - start_len > max_bytes && last.is_some() {
            out.truncate(before);
            break;
        }
        last = Some(i);
    }
    last
}

fn leading_ws(b: &[u8]) -> &[u8] {
    let n = b.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
    &b[..n.min(MAX_LINE)]
}

/// Collapse ranges that fall inside `a..=b`, outermost only.
pub fn collapse_ranges(outline: &Outline, a: usize, b: usize) -> Vec<(usize, usize)> {
    let mut v: Vec<(usize, usize)> = outline
        .symbols
        .iter()
        .filter_map(|s| s.collapse)
        .chain(outline.elide.iter().copied())
        .map(|(x, y)| (x as usize, y as usize))
        .filter(|&(x, y)| x >= a && y <= b && y >= x)
        .collect();
    v.sort_unstable_by(|x, y| x.0.cmp(&y.0).then_with(|| y.1.cmp(&x.1)));
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(v.len());
    for r in v {
        if let Some(last) = out.last_mut()
            && r.0 <= last.1
        {
            last.1 = last.1.max(r.1);
            continue;
        }
        out.push(r);
    }
    out
}

/// Skeleton: every line of `a..=b` except collapsed bodies, which become a
/// single `A-B<TAB><indent>⋯` marker naming the elided range.
pub fn skeleton(src: &Source, outline: &Outline, a: usize, b: usize, numbers: bool) -> String {
    skeleton_with_links(src, outline, a, b, numbers, &[])
}

pub fn skeleton_with_links(
    src: &Source,
    outline: &Outline,
    a: usize,
    b: usize,
    numbers: bool,
    links: &[(u32, String)],
) -> String {
    skeleton_with_annotations(src, outline, a, b, numbers, links, AnnotationStyle::Links)
}

pub fn skeleton_with_annotations(
    src: &Source,
    outline: &Outline,
    a: usize,
    b: usize,
    numbers: bool,
    annotations: &[(u32, String)],
    style: AnnotationStyle,
) -> String {
    let ranges = collapse_ranges(outline, a, b);
    let ann = Annotations {
        items: annotations,
        style,
    };
    render_elided(src, a, b, numbers, &ranges, ann, None)
}

const SINGLE_LINE_COMMENT_MIN_SAVINGS: usize = 8;

fn is_code_lang(lang: Option<LangId>) -> bool {
    lang.is_some_and(|l| !l.is_structured_data())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Blank,
    Import,
    Other,
}

fn line_has_directive_comment(outline: &Outline, src: &Source, line_idx: usize) -> bool {
    let start = src.offset_of_line(line_idx) as u32;
    let end = start.saturating_add(src.line(line_idx).len() as u32);
    if start == end || outline.spans.is_empty() {
        return false;
    }
    let idx = outline.spans.partition_point(|s| s.end <= start);
    for span in &outline.spans[idx..] {
        if span.start >= end {
            break;
        }
        if span.kind == SpanKind::DirectiveComment {
            return true;
        }
    }
    false
}

fn line_kind(outline: &Outline, src: &Source, line_idx: usize) -> LineKind {
    let line = src.line(line_idx);
    let t = trim_start(line);
    if t.is_empty() {
        return LineKind::Blank;
    }
    let Some(lang) = src.lang.filter(|l| !l.is_structured_data()) else {
        return LineKind::Other;
    };
    let leading = line.len() - t.len();
    let first_byte = src.offset_of_line(line_idx).saturating_add(leading) as u32;
    if matches!(
        outline.span_kind_at(first_byte),
        Some(SpanKind::String | SpanKind::Comment | SpanKind::DirectiveComment)
    ) || line_has_directive_comment(outline, src, line_idx)
    {
        return LineKind::Other;
    }
    let starts = |p: &[u8]| t.starts_with(p);
    let lua = matches!(lang, LangId::Lua | LangId::Luau);
    if starts(b"use ")
        || starts(b"pub use ")
        || starts(b"import ")
        || starts(b"from ")
        || starts(b"#include")
        || starts(b"#import")
        || starts(b"@import")
        || starts(b"require ")
        || starts(b"require_relative ")
        || starts(b"using ")
        || (starts(b"const ") && memchr::memmem::find(t, b"require(").is_some())
        || (lua
            && starts(b"local ")
            && (memchr::memmem::find(t, b"require(").is_some()
                || memchr::memmem::find(t, b":GetService(").is_some()))
    {
        return LineKind::Import;
    }
    LineKind::Other
}

fn trim_start(b: &[u8]) -> &[u8] {
    let n = b.iter().take_while(|c| c.is_ascii_whitespace()).count();
    &b[n..]
}

fn marker_bytes(src: &Source, x: usize, y: usize, numbers: bool) -> usize {
    let num_prefix = if numbers {
        digits(x + 1) + 1 + digits(y + 1) + 1
    } else {
        0
    };
    num_prefix + leading_ws(src.line(x)).len() + "⋯\n".len()
}

fn rendered_lines_bytes(src: &Source, x: usize, y: usize, numbers: bool) -> usize {
    let mut total = 0;
    for i in x..=y {
        if numbers {
            total += digits(i + 1) + 1;
        }
        total += src.line(i).len().min(MAX_LINE) + 1;
    }
    total
}

fn should_elide_comment(src: &Source, cs: usize, ce: usize, numbers: bool) -> bool {
    let marker = marker_bytes(src, cs, ce, numbers);
    let kept = rendered_lines_bytes(src, cs, ce, numbers);
    if ce > cs {
        kept > marker
    } else {
        kept >= marker + SINGLE_LINE_COMMENT_MIN_SAVINGS
    }
}

fn merge_adjacent_ranges(ranges: &mut Vec<(usize, usize)>) {
    if ranges.is_empty() {
        return;
    }
    ranges.sort_unstable_by(|x, y| x.0.cmp(&y.0).then_with(|| y.1.cmp(&x.1)));
    let mut out = 0;
    for i in 1..ranges.len() {
        let (a, b) = ranges[i];
        if a <= ranges[out].1.saturating_add(1) {
            ranges[out].1 = ranges[out].1.max(b);
        } else {
            out += 1;
            ranges[out] = (a, b);
        }
    }
    ranges.truncate(out + 1);
}

fn range_overlaps(sorted: &[(usize, usize)], a: usize, b: usize) -> bool {
    if a > b {
        return false;
    }
    let idx = sorted.partition_point(|r| r.1 < a);
    idx < sorted.len() && sorted[idx].0 <= b
}

fn touches_any(sorted: &[(usize, usize)], a: usize, b: usize) -> bool {
    range_overlaps(sorted, a.saturating_sub(1), b.saturating_add(1))
}

fn subtract_ranges(ranges: &[(usize, usize)], exclude: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(ranges.len());
    let mut ei = 0;
    for &(mut s, e) in ranges {
        while ei < exclude.len() && exclude[ei].1 < s {
            ei += 1;
        }
        let mut k = ei;
        let mut covered = false;
        while k < exclude.len() && exclude[k].0 <= e {
            let (es, ee) = exclude[k];
            if es > s {
                out.push((s, es - 1));
            }
            if ee >= e {
                covered = true;
                break;
            }
            s = ee + 1;
            k += 1;
        }
        if !covered && s <= e {
            out.push((s, e));
        }
    }
    out
}

fn bridge_blank_comments(
    src: &Source,
    comments: Vec<(usize, usize)>,
    base: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(comments.len());
    for (s, e) in comments {
        if let Some(prev) = out.last_mut() {
            let gap_start = prev.1 + 1;
            if gap_start >= s
                || (!range_overlaps(base, gap_start, s - 1)
                    && (gap_start..s).all(|k| trim_start(src.line(k)).is_empty()))
            {
                prev.1 = prev.1.max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

pub fn compact_skeleton(
    src: &Source,
    outline: &Outline,
    a: usize,
    b: usize,
    numbers: bool,
) -> String {
    compact_skeleton_with_links(src, outline, a, b, numbers, &[])
}

pub fn compact_skeleton_with_links(
    src: &Source,
    outline: &Outline,
    a: usize,
    b: usize,
    numbers: bool,
    links: &[(u32, String)],
) -> String {
    compact_skeleton_with_annotations(src, outline, a, b, numbers, links, AnnotationStyle::Links)
}

pub fn compact_skeleton_with_annotations(
    src: &Source,
    outline: &Outline,
    a: usize,
    b: usize,
    numbers: bool,
    annotations: &[(u32, String)],
    style: AnnotationStyle,
) -> String {
    if src.lines.is_empty() || a > b {
        return String::new();
    }
    let last = b.min(src.line_count() - 1);
    if a > last {
        return String::new();
    }
    let bodies = collapse_ranges(outline, a, last);
    let ann = Annotations {
        items: annotations,
        style,
    };
    if !is_code_lang(src.lang) {
        return render_elided(src, a, last, numbers, &bodies, ann, None);
    }
    let mut imports: Vec<(usize, usize)> = Vec::new();
    let mut i = a;
    let mut bi = 0;
    while i <= last {
        while bi < bodies.len() && bodies[bi].1 < i {
            bi += 1;
        }
        if bi < bodies.len() && bodies[bi].0 <= i {
            i = bodies[bi].1 + 1;
            continue;
        }
        if line_kind(outline, src, i) == LineKind::Import {
            let mut j = i;
            while j < last {
                let next = j + 1;
                if bi < bodies.len() && bodies[bi].0 <= next {
                    break;
                }
                let k = line_kind(outline, src, next);
                if matches!(k, LineKind::Import | LineKind::Blank) {
                    j = next;
                } else {
                    break;
                }
            }
            while j > i && line_kind(outline, src, j) == LineKind::Blank {
                j -= 1;
            }
            if j + 1 - i >= 4 {
                imports.push((i + 1, j));
            }
            i = j + 1;
            continue;
        }
        i += 1;
    }
    let mut base = bodies.clone();
    base.extend(imports);
    merge_adjacent_ranges(&mut base);

    let mut clipped_comments: Vec<(usize, usize)> = outline
        .elide_comments
        .iter()
        .filter_map(|&(s, e)| {
            let s = s as usize;
            let e = e as usize;
            if e < a || s > last {
                return None;
            }
            let cs = s.max(a);
            let ce = e.min(last);
            (cs <= ce).then_some((cs, ce))
        })
        .collect();
    merge_adjacent_ranges(&mut clipped_comments);
    let outside_base = subtract_ranges(&clipped_comments, &base);
    let comments = bridge_blank_comments(src, outside_base, &base);

    let mut ranges = base.clone();
    for (cs, ce) in comments {
        if touches_any(&base, cs, ce) || should_elide_comment(src, cs, ce, numbers) {
            ranges.push((cs, ce));
        }
    }
    merge_adjacent_ranges(&mut ranges);
    render_elided(src, a, last, numbers, &ranges, ann, Some(&bodies))
}

fn annotation_prefix(style: AnnotationStyle, is_outline: bool) -> &'static str {
    match (style, is_outline) {
        (AnnotationStyle::Links, _) => " → ",
        (AnnotationStyle::Calls, false) => " -> ",
        (AnnotationStyle::Calls, true) => " ⋯ -> ",
    }
}

fn push_annotation_exact(
    out: &mut String,
    targets: &[&str],
    more: usize,
    style: AnnotationStyle,
    is_outline: bool,
) {
    if targets.is_empty() {
        return;
    }
    out.push_str(annotation_prefix(style, is_outline));
    for (i, t) in targets.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(t);
    }
    if more > 0 {
        out.push_str(", +");
        push_num(out, more);
    }
}

fn annotation_bytes_exact(
    targets: &[&str],
    more: usize,
    style: AnnotationStyle,
    is_outline: bool,
) -> usize {
    if targets.is_empty() {
        return 0;
    }
    let mut bytes = annotation_prefix(style, is_outline).len();
    for (i, t) in targets.iter().enumerate() {
        if i > 0 {
            bytes += 2;
        }
        bytes += t.len();
    }
    if more > 0 {
        bytes += 3 + digits(more);
    }
    bytes
}

fn push_annotation(
    out: &mut String,
    targets: &[&str],
    cap: usize,
    style: AnnotationStyle,
    is_outline: bool,
) {
    let shown = targets.len().min(cap);
    push_annotation_exact(
        out,
        &targets[..shown],
        targets.len() - shown,
        style,
        is_outline,
    );
}

fn annotation_bytes(
    targets: &[&str],
    cap: usize,
    style: AnnotationStyle,
    is_outline: bool,
) -> usize {
    let shown = targets.len().min(cap);
    annotation_bytes_exact(&targets[..shown], targets.len() - shown, style, is_outline)
}

fn range_call_targets(annotations: &[(u32, String)], x: usize, y: usize) -> Vec<&str> {
    let mut targets: Vec<&str> = Vec::new();
    for (line, target) in annotations {
        let row = *line as usize;
        if row < x || row > y {
            continue;
        }
        let t = target.as_str();
        if !targets.contains(&t) {
            targets.push(t);
        }
    }
    targets
}

fn compact_skeleton_byte_ceiling(
    src: &Source,
    x: usize,
    y: usize,
    raw: usize,
    numbers: bool,
    annotations: &[(u32, String)],
    skel_bodies: Option<&[(usize, usize)]>,
) -> usize {
    let Some(bodies) = skel_bodies else {
        return usize::MAX;
    };
    let mut total = raw;
    for &(bx, by) in bodies {
        if bx > y {
            break;
        }
        if bx < x || by > y {
            continue;
        }
        let b_raw = rendered_lines_bytes(src, bx, by, numbers);
        let b_base = marker_bytes(src, bx, by, numbers);
        if b_base < b_raw {
            let b_targets = range_call_targets(annotations, bx, by);
            let b_hint = best_call_hint_fit(&b_targets, b_base, b_raw, usize::MAX)
                .map_or(0, |(_, bytes)| bytes);
            total = total.saturating_sub(b_raw.saturating_sub(b_base + b_hint));
        }
    }
    total
}

fn best_call_hint_fit(
    targets: &[&str],
    base: usize,
    raw: usize,
    ceiling: usize,
) -> Option<(usize, usize)> {
    let max_show = targets.len().min(MAX_SKELETON_RANGE_LINKS);
    for show in (1..=max_show).rev() {
        let more = targets.len() - show;
        let hint_bytes =
            annotation_bytes_exact(&targets[..show], more, AnnotationStyle::Calls, false);
        if base + hint_bytes < raw && base + hint_bytes <= ceiling {
            return Some((show, hint_bytes));
        }
    }
    None
}

fn render_elided(
    src: &Source,
    a: usize,
    b: usize,
    numbers: bool,
    ranges: &[(usize, usize)],
    ann: Annotations<'_>,
    skel_bodies: Option<&[(usize, usize)]>,
) -> String {
    let annotations = ann.items;
    let style = ann.style;
    if src.lines.is_empty() || a > b {
        return String::new();
    }
    let last = b.min(src.line_count() - 1);
    if a > last {
        return String::new();
    }
    let mut active: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    let mut i = a;
    let mut ri = 0;
    while i <= last {
        while ri < ranges.len() && ranges[ri].1 < i {
            ri += 1;
        }
        if ri < ranges.len() && ranges[ri].0 == i {
            let (x, y) = (ranges[ri].0, ranges[ri].1.min(last));
            ri += 1;
            if marker_bytes(src, x, y, numbers) < rendered_lines_bytes(src, x, y, numbers) {
                active.push((x, y));
                i = y + 1;
                continue;
            }
        }
        i += 1;
    }
    let visible_targets: HashSet<&str> =
        if annotations.is_empty() || style == AnnotationStyle::Calls {
            HashSet::new()
        } else {
            let mut vis = HashSet::new();
            for (line, target) in annotations {
                let row = *line as usize;
                if row >= a && row <= last && !range_overlaps(&active, row, row) {
                    vis.insert(target.as_str());
                }
            }
            vis
        };
    let mut out = String::with_capacity(src.span_bytes(a, last) / 3 + 64);
    let mut i = a;
    for &(x, y) in &active {
        while i < x {
            push_line(&mut out, i + 1, src.line(i), numbers, MAX_LINE);
            i += 1;
        }
        if numbers {
            push_num(&mut out, x + 1);
            out.push('-');
            push_num(&mut out, y + 1);
            out.push('\t');
        }
        out.push_str(&String::from_utf8_lossy(leading_ws(src.line(x))));
        out.push('⋯');
        if !annotations.is_empty() {
            let mut targets: Vec<&str> = Vec::new();
            for (line, target) in annotations {
                let row = *line as usize;
                if row < x || row > y {
                    continue;
                }
                let t = target.as_str();
                if !visible_targets.contains(t) && !targets.contains(&t) {
                    targets.push(t);
                }
            }
            match style {
                AnnotationStyle::Links => {
                    push_annotation(&mut out, &targets, MAX_SKELETON_RANGE_LINKS, style, false);
                }
                AnnotationStyle::Calls if !targets.is_empty() => {
                    let base = marker_bytes(src, x, y, numbers);
                    let raw = rendered_lines_bytes(src, x, y, numbers);
                    let ceiling = compact_skeleton_byte_ceiling(
                        src,
                        x,
                        y,
                        raw,
                        numbers,
                        annotations,
                        skel_bodies,
                    );
                    if let Some((show, _)) = best_call_hint_fit(&targets, base, raw, ceiling) {
                        push_annotation_exact(
                            &mut out,
                            &targets[..show],
                            targets.len() - show,
                            style,
                            false,
                        );
                    }
                }
                AnnotationStyle::Calls => {}
            }
        }
        out.push('\n');
        i = y + 1;
    }
    while i <= last {
        push_line(&mut out, i + 1, src.line(i), numbers, MAX_LINE);
        i += 1;
    }
    out
}

fn assign_shown_annotations<'a>(
    outline: &Outline,
    a: usize,
    b: usize,
    shown: &[bool],
    annotations: &'a [(u32, String)],
    style: AnnotationStyle,
) -> Vec<Vec<&'a str>> {
    let mut sym_ann: Vec<Vec<&'a str>> = vec![Vec::new(); outline.symbols.len()];
    if annotations.is_empty() {
        return sym_ann;
    }
    for (line, target) in annotations {
        let row = *line as usize;
        if row < a || row > b {
            continue;
        }
        let mut cur = outline.innermost_at(*line);
        while let Some(ci) = cur {
            if shown[ci] {
                if style == AnnotationStyle::Calls && outline.symbols[ci].name == *target {
                    break;
                }
                let list = &mut sym_ann[ci];
                if !list.contains(&target.as_str()) {
                    list.push(target.as_str());
                }
                break;
            }
            cur = outline.symbols[ci].parent.map(|p| p as usize);
        }
    }
    sym_ann
}

#[derive(Clone, Copy)]
struct Annotations<'a> {
    items: &'a [(u32, String)],
    style: AnnotationStyle,
}

fn render_outline_shown(
    outline: &Outline,
    idx: &[usize],
    a: usize,
    b: usize,
    base: u16,
    shown: &[bool],
    ann: Annotations<'_>,
) -> String {
    let mut hidden = vec![0usize; outline.symbols.len()];
    for &i in idx {
        if shown[i] {
            continue;
        }
        let mut p = outline.symbols[i].parent;
        while let Some(pi) = p {
            if shown[pi as usize] {
                hidden[pi as usize] += 1;
                break;
            }
            p = outline.symbols[pi as usize].parent;
        }
    }
    let sym_ann = assign_shown_annotations(outline, a, b, shown, ann.items, ann.style);
    let mut out = String::with_capacity(idx.len() * 48);
    for &i in idx {
        if !shown[i] {
            continue;
        }
        let s: &Symbol = &outline.symbols[i];
        push_num(&mut out, s.start as usize + 1);
        out.push('-');
        push_num(&mut out, s.end as usize + 1);
        out.push('\t');
        for _ in base..s.depth {
            out.push_str("  ");
        }
        out.push_str(&s.label);
        if hidden[i] > 0 {
            out.push_str(" (+");
            push_num(&mut out, hidden[i]);
            out.push_str(if hidden[i] == 1 {
                " member)"
            } else {
                " members)"
            });
        }
        push_annotation(
            &mut out,
            &sym_ann[i],
            MAX_OUTLINE_HEADING_LINKS,
            ann.style,
            true,
        );
        out.push('\n');
    }
    out
}

/// Outline listing: `A-B<TAB><indent>signature` for symbols inside `a..=b`.
/// With `max_depth`, deeper symbols are summarized as `(+N members)` on
/// their shown ancestor, so the listing still covers the whole range.
pub fn outline_text(outline: &Outline, a: usize, b: usize, max_depth: Option<u16>) -> String {
    outline_text_with_links(outline, a, b, max_depth, &[])
}

pub fn outline_text_with_links(
    outline: &Outline,
    a: usize,
    b: usize,
    max_depth: Option<u16>,
    links: &[(u32, String)],
) -> String {
    outline_text_with_annotations(outline, a, b, max_depth, links, AnnotationStyle::Links)
}

pub fn outline_text_with_annotations(
    outline: &Outline,
    a: usize,
    b: usize,
    max_depth: Option<u16>,
    annotations: &[(u32, String)],
    style: AnnotationStyle,
) -> String {
    let idx: Vec<usize> = (0..outline.symbols.len())
        .filter(|&i| {
            let s = &outline.symbols[i];
            s.start as usize >= a && s.end as usize <= b
        })
        .collect();
    let base = idx
        .iter()
        .map(|&i| outline.symbols[i].depth)
        .min()
        .unwrap_or(0);
    let limit = max_depth.map(|d| base + d);
    let mut shown = vec![false; outline.symbols.len()];
    for &i in &idx {
        if limit.is_none_or(|l| outline.symbols[i].depth <= l) {
            shown[i] = true;
        }
    }
    render_outline_shown(
        outline,
        &idx,
        a,
        b,
        base,
        &shown,
        Annotations {
            items: annotations,
            style,
        },
    )
}

/// Outline fitted to `max_bytes`: every top-level symbol, then nested
/// members breadth-first while they fit; hidden members are counted on their
/// nearest shown ancestor as `(+N members)`. Always covers the whole range.
pub fn outline_fit(outline: &Outline, a: usize, b: usize, max_bytes: usize) -> String {
    outline_fit_with_links(outline, a, b, max_bytes, &[])
}

pub fn outline_fit_with_links(
    outline: &Outline,
    a: usize,
    b: usize,
    max_bytes: usize,
    links: &[(u32, String)],
) -> String {
    outline_fit_with_annotations(outline, a, b, max_bytes, links, AnnotationStyle::Links)
}

pub fn outline_fit_with_annotations(
    outline: &Outline,
    a: usize,
    b: usize,
    max_bytes: usize,
    annotations: &[(u32, String)],
    style: AnnotationStyle,
) -> String {
    let idx: Vec<usize> = (0..outline.symbols.len())
        .filter(|&i| {
            let s = &outline.symbols[i];
            s.start as usize >= a && s.end as usize <= b
        })
        .collect();
    let base = idx
        .iter()
        .map(|&i| outline.symbols[i].depth)
        .min()
        .unwrap_or(0);
    let max_depth = idx
        .iter()
        .map(|&i| outline.symbols[i].depth)
        .max()
        .unwrap_or(0);
    let direct_ann = if style == AnnotationStyle::Calls || annotations.is_empty() {
        Vec::new()
    } else {
        let mut all_in_idx = vec![false; outline.symbols.len()];
        for &i in &idx {
            all_in_idx[i] = true;
        }
        assign_shown_annotations(outline, a, b, &all_in_idx, annotations, style)
    };
    let line_cost = |i: usize| {
        let s = &outline.symbols[i];
        let ann_cost = if direct_ann.is_empty() {
            0
        } else {
            annotation_bytes(&direct_ann[i], MAX_OUTLINE_HEADING_LINKS, style, true)
        };
        s.label.len() + 16 + 2 * (s.depth - base) as usize + ann_cost
    };
    let mut shown = vec![false; outline.symbols.len()];
    let mut used = 0usize;
    'levels: for d in base..=max_depth {
        for &i in &idx {
            let s = &outline.symbols[i];
            if s.depth != d {
                continue;
            }
            let c = line_cost(i);
            if d > base && used + c > max_bytes {
                break 'levels;
            }
            shown[i] = true;
            used += c;
        }
    }
    let mut active_ann = Annotations {
        items: annotations,
        style,
    };
    let mut out = render_outline_shown(outline, &idx, a, b, base, &shown, active_ann);
    if !annotations.is_empty() && out.len() > max_bytes {
        if style == AnnotationStyle::Calls {
            active_ann.items = &[];
            out = render_outline_shown(outline, &idx, a, b, base, &shown, active_ann);
        }
        while out.len() > max_bytes {
            let Some(deepest) = idx
                .iter()
                .copied()
                .filter(|&i| shown[i] && outline.symbols[i].depth > base)
                .map(|i| outline.symbols[i].depth)
                .max()
            else {
                break;
            };
            for &i in &idx {
                if outline.symbols[i].depth == deepest {
                    shown[i] = false;
                }
            }
            out = render_outline_shown(outline, &idx, a, b, base, &shown, active_ann);
        }
    }
    out
}

/// Cut `s` to at most `max_bytes`, at a line boundary.
pub fn cut_lines(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    match s[..cut].rfind('\n') {
        Some(nl) => (&s[..nl + 1], true),
        // Never emit a partial line.
        None => ("", true),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::outline::parse_outline;
    use crate::source::Stamp;

    fn make_source(name: &str, text: &str) -> Source {
        Source::from_bytes(
            PathBuf::from(name),
            text.as_bytes().to_vec(),
            Stamp {
                len: text.len() as u64,
                mtime_ns: 0,
                ino: 0,
                dev: 0,
            },
        )
    }

    #[test]
    fn numbers_and_cuts() {
        let mut s = String::new();
        push_num(&mut s, 0);
        s.push(' ');
        push_num(&mut s, 12345);
        assert_eq!(s, "0 12345");
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        let mut t = String::new();
        push_text(&mut t, "héllo world".as_bytes(), 2);
        assert!(t.starts_with('h') && t.contains("[+"));
        assert_eq!(cut_lines("a\nbb\nccc\n", 6), ("a\nbb\n", true));
    }

    #[test]
    fn range_algebra_handles_overlaps_and_splits() {
        let mut v = vec![(5, 7), (1, 3), (4, 5), (10, 12), (10, 15)];
        merge_adjacent_ranges(&mut v);
        assert_eq!(v, vec![(1, 7), (10, 15)]);

        assert_eq!(subtract_ranges(&[(0, 5)], &[(1, 5)]), vec![(0, 0)]);
        assert_eq!(subtract_ranges(&[(0, 5)], &[(2, 3)]), vec![(0, 1), (4, 5)]);
        assert_eq!(
            subtract_ranges(&[(0, 5)], &[(0, 5)]),
            Vec::<(usize, usize)>::new()
        );
        assert_eq!(
            subtract_ranges(&[(0, 10), (12, 15)], &[(5, 13)]),
            vec![(0, 4), (14, 15)]
        );
    }

    #[test]
    fn collapse_ranges_same_start_keeps_outermost() {
        let outline = Outline {
            elide: vec![(2, 5), (2, 9), (4, 7)],
            ..Outline::default()
        };
        assert_eq!(collapse_ranges(&outline, 0, 20), vec![(2, 9)]);
    }

    #[test]
    fn empty_and_inverted_ranges_do_not_panic() {
        let empty = make_source("empty.rs", "");
        let outline = Outline::default();
        assert_eq!(skeleton(&empty, &outline, 0, 0, true), "");
        assert_eq!(compact_skeleton(&empty, &outline, 0, 0, true), "");

        let src = make_source("small.rs", "fn a() {}\n");
        assert_eq!(skeleton(&src, &outline, 5, 2, true), "");
        assert_eq!(compact_skeleton(&src, &outline, 5, 2, true), "");
        assert_eq!(compact_skeleton(&src, &outline, 5, 8, true), "");
    }

    #[test]
    fn single_line_short_comment_kept_and_long_comment_elided() {
        let text = concat!(
            "// hi\n",
            "\n",
            "pub fn a() -> i32 { 1 }\n",
            "// This standalone explanation describes the invariant in unnecessary length.\n",
            "\n",
            "pub fn b() -> i32 { 2 }\n",
            "// two-line prose A\n",
            "// two-line prose B\n",
            "\n",
            "pub fn c() -> i32 { 3 }\n",
        );
        let src = make_source("sample.rs", text);
        let outline = parse_outline(LangId::Rust, &src.data, &src.lines).unwrap();
        let last = src.line_count() - 1;
        let compact = compact_skeleton(&src, &outline, 0, last, true);
        assert!(compact.contains("1\t// hi\n"), "{compact}");
        assert!(compact.contains("4-4\t⋯\n"), "{compact}");
        assert!(!compact.contains("unnecessary length"), "{compact}");
        assert!(compact.contains("7-8\t⋯\n"), "{compact}");
        assert!(!compact.contains("two-line prose"), "{compact}");
    }

    #[test]
    fn blank_lines_between_comments_bridge_without_crossing_directives() {
        let text = concat!(
            "// Prose block one line one.\n",
            "// Prose block one line two.\n",
            "\n",
            "// Prose block two line one.\n",
            "\n",
            "// SAFETY: must never be bridged or elided\n",
            "\n",
            "// Prose block three is long enough to elide cleanly.\n",
            "\n",
            "pub fn run() {}\n",
        );
        let src = make_source("bridge.rs", text);
        let outline = parse_outline(LangId::Rust, &src.data, &src.lines).unwrap();
        let last = src.line_count() - 1;
        let compact = compact_skeleton(&src, &outline, 0, last, true);
        assert!(compact.contains("1-4\t⋯\n"), "{compact}");
        assert!(
            compact.contains("6\t// SAFETY: must never be bridged or elided\n"),
            "{compact}"
        );
        assert!(compact.contains("8-8\t⋯\n"), "{compact}");
    }
}
