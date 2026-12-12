//! Hand-written structural scanners for documents and data files.
//!
//! These are single-pass, allocation-light, and produce the same [`Outline`]
//! shape as tree-sitter code outlines, so `README.md#Install`,
//! `package.json#scripts` or `Cargo.toml#dependencies` work like code symbols.

use crate::lang::LangId;
use crate::outline::{DocLink, Kind, Outline, Symbol, Visibility, clip, squash};

const MAX_JSON_SYMBOLS: usize = 2000;
const MAX_TOML_KEYS_PER_SECTION: usize = 128;
const MAX_TOML_KEYS_TOTAL: usize = 2000;
const MAX_SAMPLE_KEYS: usize = 4;
const SHORT_SCALAR_MAX: usize = 24;
const MAX_MD_LINKS: usize = 256;

fn count_keys(n: usize) -> String {
    if n == 1 {
        "1 key".to_string()
    } else {
        format!("{n} keys")
    }
}

pub fn outline(lang: LangId, src: &[u8], lines: &[u32]) -> Outline {
    match lang {
        LangId::Markdown => return markdown(src, lines),
        LangId::AsciiDoc => return asciidoc(src, lines),
        _ => {}
    }
    let symbols = match lang {
        LangId::Json => json(src),
        LangId::Yaml => yaml(src, lines),
        LangId::Toml => toml(src, lines),
        _ => Vec::new(),
    };
    Outline {
        symbols,
        ..Default::default()
    }
}

fn line<'a>(src: &'a [u8], lines: &[u32], i: usize) -> &'a [u8] {
    let s = lines[i] as usize;
    let mut e = lines.get(i + 1).map(|&e| e as usize).unwrap_or(src.len());
    while e > s && matches!(src[e - 1], b'\n' | b'\r') {
        e -= 1;
    }
    &src[s..e]
}

fn is_blank(l: &[u8]) -> bool {
    l.iter().all(|b| b.is_ascii_whitespace())
}

fn indent_of(l: &[u8]) -> usize {
    l.iter().take_while(|&&b| b == b' ' || b == b'\t').count()
}

/// Set each symbol's end to the line before the next symbol at the same or a
/// shallower level (ignoring trailing blank lines), and link parents.
fn close_by_level(syms: &mut [Symbol], levels: &[usize], src: &[u8], lines: &[u32], last: u32) {
    let n = syms.len();
    let mut stack: Vec<usize> = Vec::new();
    for i in 0..n {
        while let Some(&top) = stack.last() {
            if levels[top] >= levels[i] {
                stack.pop();
            } else {
                break;
            }
        }
        syms[i].parent = stack.last().map(|&p| p as u32);
        syms[i].depth = stack.len() as u16;
        stack.push(i);
    }
    for i in 0..n {
        let mut end = last;
        for j in i + 1..n {
            if levels[j] <= levels[i] {
                end = syms[j].start.saturating_sub(1);
                break;
            }
        }
        while end > syms[i].start && is_blank(line(src, lines, end as usize)) {
            end -= 1;
        }
        syms[i].end = end.max(syms[i].start);
    }
}

fn markdown(src: &[u8], lines: &[u32]) -> Outline {
    let mut syms = Vec::new();
    let mut levels = Vec::new();
    let mut links = LinkBuckets::default();
    let mut fence: Option<(u8, usize)> = None;
    let mut i = 0;
    let n = lines.len();
    // YAML front matter.
    if n > 0 && line(src, lines, 0) == b"---" {
        i = 1;
        while i < n && line(src, lines, i) != b"---" {
            i += 1;
        }
        i += 1;
    }
    while i < n {
        let l = line(src, lines, i);
        let ind = indent_of(l);
        let t = &l[ind.min(l.len())..];
        if ind <= 3 && (t.starts_with(b"```") || t.starts_with(b"~~~")) {
            let ch = t[0];
            let len = t.iter().take_while(|&&b| b == ch).count();
            match fence {
                None if ch == b'~' || !t[len..].contains(&b'`') => {
                    fence = Some((ch, len));
                    i += 1;
                    continue;
                }
                Some((c, fl)) if c == ch && len >= fl && is_blank(&t[len..]) => {
                    fence = None;
                    i += 1;
                    continue;
                }
                Some(_) => {
                    i += 1;
                    continue;
                }
                None => {}
            }
        }
        if fence.is_some() {
            i += 1;
            continue;
        }
        if !links.full() {
            extract_md_links(l, ind, i as u32, &mut links);
        }
        if ind <= 3 && t.first() == Some(&b'#') {
            let level = t.iter().take_while(|&&b| b == b'#').count();
            if level <= 6 && (t.len() == level || t[level] == b' ' || t[level] == b'\t') {
                let text = String::from_utf8_lossy(&t[level..]);
                let text = text.trim().trim_end_matches('#').trim();
                push_heading(&mut syms, &mut levels, i, level, text);
                i += 1;
                continue;
            }
        }
        // Setext headings.
        if i + 1 < n && !is_blank(l) && ind <= 3 {
            let next = line(src, lines, i + 1);
            let nt = String::from_utf8_lossy(next);
            let nt = nt.trim();
            if nt.len() >= 2
                && (nt.bytes().all(|b| b == b'=') || nt.bytes().all(|b| b == b'-'))
                && !t.starts_with(b"-")
                && !t.starts_with(b"*")
                && !t.starts_with(b"|")
            {
                let level = if nt.starts_with('=') { 1 } else { 2 };
                let text = String::from_utf8_lossy(t);
                push_heading(&mut syms, &mut levels, i, level, text.trim());
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    finalize_headings(&mut syms, &levels, src, lines);
    Outline {
        symbols: syms,
        links: links.into_links(),
        ..Default::default()
    }
}

fn finalize_headings(syms: &mut [Symbol], levels: &[usize], src: &[u8], lines: &[u32]) {
    let last = lines.len().saturating_sub(1) as u32;
    close_by_level(syms, levels, src, lines, last);
    for s in syms.iter_mut() {
        if s.end > s.start + 2 {
            s.collapse = Some((s.start + 1, s.end));
        }
    }
    let mut has_child = vec![false; syms.len()];
    for s in syms.iter() {
        if let Some(p) = s.parent {
            has_child[p as usize] = true;
        }
    }
    for (i, s) in syms.iter_mut().enumerate() {
        if has_child[i] {
            s.collapse = None;
        }
    }
}

fn asciidoc_delim(l: &[u8]) -> Option<(u8, usize)> {
    let mut end = l.len();
    while end > 0 && l[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let trimmed = &l[..end];
    if trimmed.len() < 4 {
        return None;
    }
    let ch = trimmed[0];
    if !matches!(ch, b'-' | b'.' | b'=' | b'/' | b'+' | b'*') {
        return None;
    }
    trimmed
        .iter()
        .all(|&b| b == ch)
        .then_some((ch, trimmed.len()))
}

fn parse_asciidoc_heading(l: &[u8]) -> Option<(usize, String)> {
    if l.first() != Some(&b'=') {
        return None;
    }
    let level = l.iter().take_while(|&&b| b == b'=').count();
    if level > 6 || !matches!(l.get(level), Some(b' ' | b'\t')) {
        return None;
    }
    let raw = String::from_utf8_lossy(&l[level..]);
    let mut text = raw.trim();
    let closing = "=".repeat(level);
    if let Some(prefix) = text.strip_suffix(&closing)
        && prefix.ends_with(|c: char| c.is_ascii_whitespace())
    {
        text = prefix.trim_end();
    }
    if text.is_empty() {
        return None;
    }
    Some((level, text.to_string()))
}

fn extract_asciidoc_include(l: &[u8], line_no: u32, out: &mut Vec<DocLink>) {
    if out.len() >= MAX_MD_LINKS {
        return;
    }
    let Some(rest) = l.strip_prefix(b"include::") else {
        return;
    };
    let Some(open) = memchr::memchr(b'[', rest) else {
        return;
    };
    if !rest[open + 1..].contains(&b']') {
        return;
    }
    let Ok(raw_target) = std::str::from_utf8(&rest[..open]) else {
        return;
    };
    let target = raw_target.trim();
    if target.is_empty()
        || target.starts_with('/')
        || is_external_scheme(target)
        || target.contains('{')
        || target.contains('}')
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
        || !has_normal_segment(target)
    {
        return;
    }
    let clean = target.replace("%20", " ");
    out.push(DocLink {
        label: clip(&clean, 120),
        target: clean,
        anchor: None,
        line: line_no,
    });
}

fn asciidoc(src: &[u8], lines: &[u32]) -> Outline {
    let mut syms = Vec::new();
    let mut levels = Vec::new();
    let mut links = Vec::new();
    let mut delim: Option<(u8, usize)> = None;
    for i in 0..lines.len() {
        let l = line(src, lines, i);
        if let Some((ch, len)) = asciidoc_delim(l) {
            match delim {
                None => {
                    delim = Some((ch, len));
                    continue;
                }
                Some((open_ch, open_len)) if open_ch == ch && open_len == len => {
                    delim = None;
                    continue;
                }
                Some(_) => continue,
            }
        }
        if delim.is_some() {
            continue;
        }
        if let Some((level, text)) = parse_asciidoc_heading(l) {
            push_heading_with_marker(&mut syms, &mut levels, i, level, "=", &text);
            continue;
        }
        extract_asciidoc_include(l, i as u32, &mut links);
    }
    finalize_headings(&mut syms, &levels, src, lines);
    Outline {
        symbols: syms,
        links,
        ..Default::default()
    }
}

#[derive(Default)]
struct LinkBuckets {
    std_links: Vec<(usize, DocLink)>,
    bt_links: Vec<(usize, DocLink)>,
    seq: usize,
}

impl LinkBuckets {
    fn full(&self) -> bool {
        self.std_links.len() >= MAX_MD_LINKS && self.bt_links.len() >= MAX_MD_LINKS
    }

    fn push_std(&mut self, link: DocLink) {
        if self.std_links.len() < MAX_MD_LINKS {
            let s = self.seq;
            self.seq += 1;
            self.std_links.push((s, link));
        }
    }

    fn push_bt(&mut self, link: DocLink) {
        if self.bt_links.len() < MAX_MD_LINKS {
            let s = self.seq;
            self.seq += 1;
            self.bt_links.push((s, link));
        }
    }

    fn into_links(self) -> Vec<DocLink> {
        let bt_room = MAX_MD_LINKS.saturating_sub(self.std_links.len());
        if bt_room == 0 || self.bt_links.is_empty() {
            return self.std_links.into_iter().map(|(_, l)| l).collect();
        }
        let mut out = Vec::with_capacity(self.std_links.len() + bt_room.min(self.bt_links.len()));
        let mut si = self.std_links.into_iter().peekable();
        let mut bi = self.bt_links.into_iter().take(bt_room).peekable();
        loop {
            match (si.peek(), bi.peek()) {
                (Some((ss, _)), Some((bs, _))) => {
                    if ss <= bs {
                        out.push(si.next().unwrap().1);
                    } else {
                        out.push(bi.next().unwrap().1);
                    }
                }
                (Some(_), None) => out.push(si.next().unwrap().1),
                (None, Some(_)) => out.push(bi.next().unwrap().1),
                (None, None) => break,
            }
        }
        out
    }
}

fn extract_md_links(l: &[u8], ind: usize, line_no: u32, out: &mut LinkBuckets) {
    let t = &l[ind.min(l.len())..];
    if ind <= 3 && t.starts_with(b"[") && !t.starts_with(b"[^") && try_md_ref_def(t, line_no, out) {
        return;
    }
    let mut p = 0;
    while p < l.len() && !out.full() {
        match l[p] {
            b'\\' => p += 2,
            b'`' => {
                let ticks = count_byte(l, p, b'`');
                if let Some(end) = find_closing_backticks(l, p + ticks, ticks) {
                    try_push_backtick_path(&l[p + ticks..end - ticks], line_no, out);
                    p = end;
                } else {
                    p += ticks;
                }
            }
            b'[' => {
                if is_image_bracket(l, p) {
                    if let Some((_, _, next_p)) = parse_inline_link(l, p) {
                        p = next_p;
                    } else {
                        p += 1;
                    }
                } else if let Some((label_end, dest_bytes, next_p)) = parse_inline_link(l, p) {
                    push_md_link(&l[p + 1..label_end], dest_bytes, line_no, out);
                    p = next_p;
                } else {
                    p += 1;
                }
            }
            _ => p += 1,
        }
    }
}

fn try_md_ref_def(t: &[u8], line_no: u32, out: &mut LinkBuckets) -> bool {
    let mut q = 1;
    while q < t.len() {
        match t[q] {
            b'\\' => q += 2,
            b'[' => return false,
            b']' => break,
            _ => q += 1,
        }
    }
    if q >= t.len() || t[q] != b']' || is_blank(&t[1..q]) {
        return false;
    }
    let label = &t[1..q];
    let mut pos = q + 1;
    if t.get(pos) != Some(&b':') {
        return false;
    }
    pos += 1;
    while pos < t.len() && matches!(t[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos >= t.len() {
        return false;
    }
    let dest = if t[pos] == b'<' {
        let start = pos + 1;
        pos += 1;
        while pos < t.len() {
            match t[pos] {
                b'\\' if pos + 1 < t.len() => pos += 2,
                b'<' => return false,
                b'>' => break,
                _ => pos += 1,
            }
        }
        if pos >= t.len() || t[pos] != b'>' {
            return false;
        }
        let d = &t[start..pos];
        pos += 1;
        d
    } else {
        let start = pos;
        while pos < t.len() && !t[pos].is_ascii_whitespace() {
            pos += 1;
        }
        &t[start..pos]
    };
    while pos < t.len() && matches!(t[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos < t.len() {
        let Some(end) = skip_md_title(t, pos) else {
            return false;
        };
        if !is_blank(&t[end..]) {
            return false;
        }
    }
    push_md_link(label, dest, line_no, out);
    true
}

fn count_byte(l: &[u8], start: usize, ch: u8) -> usize {
    l[start..].iter().take_while(|&&b| b == ch).count()
}

fn find_closing_backticks(l: &[u8], mut q: usize, ticks: usize) -> Option<usize> {
    while q < l.len() {
        if l[q] == b'`' {
            let run = count_byte(l, q, b'`');
            if run == ticks {
                return Some(q + run);
            }
            q += run;
        } else {
            q += 1;
        }
    }
    None
}

fn is_image_bracket(l: &[u8], p: usize) -> bool {
    if p == 0 || l[p - 1] != b'!' {
        return false;
    }
    let mut bs = 0usize;
    let mut k = p - 1;
    while k > 0 && l[k - 1] == b'\\' {
        bs += 1;
        k -= 1;
    }
    bs.is_multiple_of(2)
}

fn parse_inline_link(l: &[u8], open_bracket: usize) -> Option<(usize, &[u8], usize)> {
    let mut q = open_bracket + 1;
    let mut depth = 1usize;
    while q < l.len() {
        match l[q] {
            b'\\' => q += 2,
            b'`' => {
                let ticks = count_byte(l, q, b'`');
                if let Some(end) = find_closing_backticks(l, q + ticks, ticks) {
                    q = end;
                } else {
                    q += ticks;
                }
            }
            b'[' => {
                depth += 1;
                q += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                q += 1;
            }
            _ => q += 1,
        }
    }
    if depth != 0 || l.get(q + 1) != Some(&b'(') {
        return None;
    }
    let label_end = q;
    let mut pos = q + 2;
    while pos < l.len() && matches!(l[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos >= l.len() {
        return None;
    }
    let dest = if l[pos] == b'<' {
        let start = pos + 1;
        pos += 1;
        while pos < l.len() {
            match l[pos] {
                b'\\' if pos + 1 < l.len() => pos += 2,
                b'<' => return None,
                b'>' => break,
                _ => pos += 1,
            }
        }
        if pos >= l.len() || l[pos] != b'>' {
            return None;
        }
        let d = &l[start..pos];
        pos += 1;
        d
    } else {
        let start = pos;
        let mut parens = 0usize;
        while pos < l.len() {
            match l[pos] {
                b'\\' if pos + 1 < l.len() => pos += 2,
                b'(' => {
                    parens += 1;
                    pos += 1;
                }
                b')' => {
                    if parens == 0 {
                        break;
                    }
                    parens -= 1;
                    pos += 1;
                }
                b' ' | b'\t' => break,
                _ => pos += 1,
            }
        }
        &l[start..pos]
    };
    while pos < l.len() && matches!(l[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos < l.len() && matches!(l[pos], b'"' | b'\'' | b'(') {
        pos = skip_md_title(l, pos)?;
        while pos < l.len() && matches!(l[pos], b' ' | b'\t') {
            pos += 1;
        }
    }
    if l.get(pos) != Some(&b')') {
        return None;
    }
    Some((label_end, dest, pos + 1))
}

fn skip_md_title(l: &[u8], start: usize) -> Option<usize> {
    let close = match l.get(start).copied()? {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    let mut p = start + 1;
    while p < l.len() {
        if l[p] == b'\\' && p + 1 < l.len() {
            p += 2;
            continue;
        }
        if l[p] == close {
            return Some(p + 1);
        }
        p += 1;
    }
    None
}

fn unescape_md_dest(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && (next.is_ascii_punctuation() || next == ' ')
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

fn is_external_scheme(dest: &str) -> bool {
    let lower = dest.to_ascii_lowercase();
    lower.starts_with("//")
        || [
            "http://",
            "https://",
            "mailto:",
            "ftp://",
            "tel:",
            "data:",
            "javascript:",
            "file://",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
}

const BACKTICK_PATH_EXTS: &[&str] = &[
    "md", "markdown", "adoc", "asciidoc", "txt", "rs", "ts", "tsx", "js", "jsx", "py", "go",
    "yaml", "yml", "toml", "json", "sh", "lean", "sql", "html", "css", "c", "h", "cc", "cpp",
    "hpp", "java", "rb", "php", "swift", "kt", "scala", "lua", "cs",
];

fn has_normal_segment(path: &str) -> bool {
    path.split('/')
        .any(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn has_known_path_ext(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && BACKTICK_PATH_EXTS
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
}

fn parse_line_anchor(anchor: &str) -> Option<(u32, Option<u32>)> {
    let rest = anchor.strip_prefix('L')?;
    if let Some((a, b)) = rest.split_once('-') {
        let b = b.strip_prefix('L').unwrap_or(b);
        if a.is_empty()
            || b.is_empty()
            || !a.bytes().all(|c| c.is_ascii_digit())
            || !b.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let start: u32 = a.parse().ok()?;
        let end: u32 = b.parse().ok()?;
        if start == 0 || end < start {
            return None;
        }
        return Some((start, Some(end)));
    }
    if rest.is_empty() || !rest.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let start: u32 = rest.parse().ok()?;
    (start > 0).then_some((start, None))
}

fn normalize_symbol_anchor(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('#') || raw.contains('/') {
        return None;
    }
    let mut segs = Vec::new();
    for seg in raw.split("::") {
        if seg.is_empty()
            || seg.contains(':')
            || !seg
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
            || !seg.chars().any(|c| c.is_alphanumeric() || c == '_')
        {
            return None;
        }
        segs.push(seg);
    }
    Some(segs.join("."))
}

/// Format a resolved relative path and optional `DocLink` anchor as speedread target syntax.
///
/// `#L10-L20` / `#L10` anchors format as `path:10-20` / `path:10`; symbol and heading
/// anchors format as `path#anchor`.
pub fn format_doc_target(rel_path: &str, anchor: Option<&str>) -> String {
    match anchor {
        Some(a) if !a.is_empty() => match parse_line_anchor(a) {
            Some((start, Some(end))) => format!("{rel_path}:{start}-{end}"),
            Some((start, None)) => format!("{rel_path}:{start}"),
            None => format!("{rel_path}#{a}"),
        },
        _ => rel_path.to_string(),
    }
}

fn try_push_backtick_path(span: &[u8], line_no: u32, out: &mut LinkBuckets) {
    if out.bt_links.len() >= MAX_MD_LINKS || span.is_empty() {
        return;
    }
    let Ok(s) = std::str::from_utf8(span) else {
        return;
    };
    if s.starts_with('/')
        || is_external_scheme(s)
        || s.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '*' | '?'
                        | '<'
                        | '>'
                        | '{'
                        | '}'
                        | '$'
                        | '|'
                        | '~'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '"'
                        | '\''
                        | ';'
                        | '='
                        | ','
                        | '\\'
                        | '`'
                )
        })
    {
        return;
    }
    let (path_part, anchor) = if let Some((p, sym)) = s.split_once("::") {
        if p.contains(':') || p.contains('#') || p.ends_with('/') {
            return;
        }
        let Some(norm_sym) = normalize_symbol_anchor(sym) else {
            return;
        };
        (p, Some(norm_sym))
    } else {
        if s.contains(':') {
            return;
        }
        match s.split_once('#') {
            Some((p, a)) => (p, (!a.is_empty()).then(|| a.to_string())),
            None => (s, None),
        }
    };
    if path_part.is_empty()
        || path_part.starts_with('/')
        || !has_normal_segment(path_part)
        || (!path_part.contains('/') && !has_known_path_ext(path_part))
    {
        return;
    }
    out.push_bt(DocLink {
        label: clip(s, 120),
        target: path_part.replace("%20", " "),
        anchor,
        line: line_no,
    });
}

fn push_md_link(label_bytes: &[u8], dest_bytes: &[u8], line_no: u32, out: &mut LinkBuckets) {
    if out.std_links.len() >= MAX_MD_LINKS {
        return;
    }
    let raw = String::from_utf8_lossy(dest_bytes);
    let dest = unescape_md_dest(raw.trim());
    if dest.is_empty() || is_external_scheme(&dest) {
        return;
    }
    let (path_part, anchor) = match dest.split_once('#') {
        Some((p, a)) => (p, (!a.is_empty()).then(|| a.to_string())),
        None => (dest.as_str(), None),
    };
    if path_part.is_empty() {
        return;
    }
    let target = path_part.replace("%20", " ");
    let label = clip(&squash(&String::from_utf8_lossy(label_bytes)), 120);
    out.push_std(DocLink {
        label,
        target,
        anchor,
        line: line_no,
    });
}

fn push_heading(
    syms: &mut Vec<Symbol>,
    levels: &mut Vec<usize>,
    row: usize,
    level: usize,
    text: &str,
) {
    push_heading_with_marker(syms, levels, row, level, "#", text);
}

fn push_heading_with_marker(
    syms: &mut Vec<Symbol>,
    levels: &mut Vec<usize>,
    row: usize,
    level: usize,
    marker: &str,
    text: &str,
) {
    let text = clip(&squash(text), 120);
    syms.push(Symbol {
        kind: Kind::Heading,
        name: text.clone(),
        scope: None,
        label: format!("{} {}", marker.repeat(level), text),
        start: row as u32,
        def: row as u32,
        end: row as u32,
        collapse: None,
        parent: None,
        depth: 0,
        visibility: Visibility::Unknown,
        is_test: false,
        attrs: Vec::new(),
        container_sig: None,
        value_shape: None,
    });
    levels.push(level);
}

fn format_key_sample(keys: &[String], total: usize) -> String {
    let mut out = String::from("{");
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(k);
    }
    if total > keys.len() {
        if !keys.is_empty() {
            out.push_str(", ");
        }
        out.push_str("...");
    }
    out.push('}');
    out
}

fn json(src: &[u8]) -> Vec<Symbol> {
    const MAX_DEPTH: usize = 3;
    struct Frame {
        object: bool,
        expecting_key: bool,
        awaiting_value: bool,
        is_root_array: bool,
        member: Option<usize>,
        owner_sym: Option<usize>,
        member_value_line: u32,
        count: usize,
        in_elem: bool,
        all_elem_objects: bool,
        first_elem_keys: Vec<String>,
        first_elem_total_keys: usize,
        record_keys_for_parent_array: bool,
    }
    let mut syms: Vec<Symbol> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut line: u32 = 0;
    let mut last_sig: u32 = 0;
    let mut pending_key: Option<(String, u32)> = None;
    let mut i = 0;
    let n = src.len();
    let close_member = |syms: &mut Vec<Symbol>, f: &mut Frame, end: u32| {
        if let Some(m) = f.member.take() {
            syms[m].end = end.max(syms[m].start);
            let s = &syms[m];
            let multi = s.end > f.member_value_line;
            if multi && s.end >= s.start + 3 {
                let cs = f.member_value_line + 1;
                let ce = s.end - 1;
                if ce > cs {
                    syms[m].collapse = Some((cs, ce));
                }
            }
        }
    };
    let set_json_shape =
        |syms: &mut Vec<Symbol>, idx: usize, is_root_array: bool, shape: String| {
            if is_root_array {
                syms[idx].label = shape.clone();
            } else {
                let key_disp = clip(&syms[idx].name, 80);
                syms[idx].label = clip(&format!("\"{key_disp}\": {shape}"), 120);
            }
            syms[idx].value_shape = Some(shape);
        };
    let record_scalar = |syms: &mut Vec<Symbol>, stack: &mut [Frame], shape: &str| {
        if let Some(top) = stack.last_mut() {
            if top.object {
                if top.awaiting_value {
                    top.awaiting_value = false;
                    if let Some(m) = top.member {
                        set_json_shape(syms, m, false, shape.to_string());
                    }
                }
            } else if !top.in_elem {
                top.in_elem = true;
                top.count += 1;
                top.all_elem_objects = false;
            }
        }
    };
    while i < n {
        let c = src[i];
        match c {
            b'\n' => line += 1,
            b' ' | b'\t' | b'\r' => {}
            b'/' if i + 1 < n && src[i + 1] == b'/' => {
                while i < n && src[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < n && src[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(src[i] == b'*' && src[i + 1] == b'/') {
                    if src[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                i += 2;
                continue;
            }
            b'"' | b'\'' => {
                let q = c;
                let start_line = line;
                let s = i + 1;
                i += 1;
                while i < n && src[i] != q {
                    if src[i] == b'\\' {
                        i += 1;
                        if i < n && src[i] == b'\n' {
                            line += 1;
                        }
                    } else if src[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                if let Some(f) = stack.last_mut()
                    && f.object
                    && f.expecting_key
                {
                    let text = String::from_utf8_lossy(&src[s..i.min(n)]).into_owned();
                    pending_key = Some((text, start_line));
                    f.expecting_key = false;
                } else {
                    record_scalar(&mut syms, &mut stack, "str");
                }
                last_sig = line;
            }
            b':' => {
                let in_object = stack.last().is_some_and(|f| f.object);
                if let Some((key, kline)) = pending_key.take()
                    && in_object
                {
                    let stack_len = stack.len();
                    let record_for_parent = stack[stack_len - 1].record_keys_for_parent_array;
                    stack[stack_len - 1].count += 1;
                    stack[stack_len - 1].awaiting_value = true;
                    if record_for_parent && stack_len >= 2 {
                        let arr = &mut stack[stack_len - 2];
                        arr.first_elem_total_keys += 1;
                        if arr.first_elem_keys.len() < MAX_SAMPLE_KEYS {
                            arr.first_elem_keys.push(clip(&key, 24));
                        }
                    }
                    let all_objects = stack.iter().all(|f| f.object);
                    if all_objects && stack_len <= MAX_DEPTH && syms.len() < MAX_JSON_SYMBOLS {
                        let parent = if stack_len >= 2 {
                            stack[stack_len - 2].member
                        } else {
                            None
                        };
                        syms.push(Symbol {
                            kind: Kind::Key,
                            label: format!("\"{}\"", clip(&key, 100)),
                            name: key,
                            scope: None,
                            start: kline,
                            def: kline,
                            end: kline,
                            collapse: None,
                            parent: parent.map(|p| p as u32),
                            depth: (stack_len - 1) as u16,
                            visibility: Visibility::Unknown,
                            is_test: false,
                            attrs: Vec::new(),
                            container_sig: None,
                            value_shape: None,
                        });
                        if let Some(f) = stack.last_mut() {
                            f.member = Some(syms.len() - 1);
                            f.member_value_line = line;
                        }
                    }
                }
                last_sig = line;
            }
            b'{' | b'[' => {
                let is_obj = c == b'{';
                let mut record_keys_for_parent_array = false;
                let mut owner_sym = None;
                let mut is_root_array = false;
                if let Some(top) = stack.last_mut() {
                    if top.object {
                        if top.awaiting_value {
                            top.awaiting_value = false;
                            owner_sym = top.member;
                        }
                    } else if !top.in_elem {
                        top.in_elem = true;
                        top.count += 1;
                        if is_obj {
                            if top.first_elem_total_keys == 0 {
                                record_keys_for_parent_array = true;
                            }
                        } else {
                            top.all_elem_objects = false;
                        }
                    }
                } else if !is_obj && syms.len() < MAX_JSON_SYMBOLS {
                    syms.push(Symbol {
                        kind: Kind::Key,
                        label: "array".to_string(),
                        name: "[]".to_string(),
                        scope: None,
                        start: line,
                        def: line,
                        end: line,
                        collapse: None,
                        parent: None,
                        depth: 0,
                        visibility: Visibility::Unknown,
                        is_test: false,
                        attrs: Vec::new(),
                        container_sig: None,
                        value_shape: None,
                    });
                    owner_sym = Some(syms.len() - 1);
                    is_root_array = true;
                }
                stack.push(Frame {
                    object: is_obj,
                    expecting_key: is_obj,
                    awaiting_value: false,
                    is_root_array,
                    member: None,
                    owner_sym,
                    member_value_line: line,
                    count: 0,
                    in_elem: false,
                    all_elem_objects: !is_obj,
                    first_elem_keys: Vec::new(),
                    first_elem_total_keys: 0,
                    record_keys_for_parent_array,
                });
                last_sig = line;
            }
            b'}' | b']' => {
                pending_key = None;
                if let Some(mut f) = stack.pop() {
                    close_member(&mut syms, &mut f, last_sig);
                    if let Some(owner) = f.owner_sym {
                        if f.is_root_array {
                            syms[owner].end = line.max(syms[owner].start);
                        }
                        let shape = if f.object {
                            format!("obj({})", count_keys(f.count))
                        } else if f.count > 0 && f.all_elem_objects && f.first_elem_total_keys > 0 {
                            format!(
                                "array[{}] of {}",
                                f.count,
                                format_key_sample(&f.first_elem_keys, f.first_elem_total_keys)
                            )
                        } else {
                            format!("array[{}]", f.count)
                        };
                        set_json_shape(&mut syms, owner, f.is_root_array, shape);
                    }
                }
                last_sig = line;
            }
            b',' => {
                if let Some(f) = stack.last_mut() {
                    if f.object {
                        close_member(&mut syms, f, last_sig);
                        f.expecting_key = true;
                        f.awaiting_value = false;
                    } else {
                        f.in_elem = false;
                    }
                }
                last_sig = line;
            }
            b't' | b'f' | b'n' => {
                let start = i;
                while i + 1 < n && (src[i + 1].is_ascii_alphanumeric() || src[i + 1] == b'_') {
                    i += 1;
                }
                let word = &src[start..=i];
                let shape = match word {
                    b"true" | b"false" => Some("bool"),
                    b"null" => Some("null"),
                    _ => None,
                };
                if let Some(sh) = shape {
                    record_scalar(&mut syms, &mut stack, sh);
                }
                last_sig = line;
            }
            b'-' | b'+' | b'0'..=b'9' | b'.' => {
                while i + 1 < n
                    && (src[i + 1].is_ascii_alphanumeric()
                        || matches!(src[i + 1], b'.' | b'+' | b'-'))
                {
                    i += 1;
                }
                record_scalar(&mut syms, &mut stack, "num");
                last_sig = line;
            }
            _ => last_sig = line,
        }
        i += 1;
    }
    let mut has_child = vec![false; syms.len()];
    for s in &syms {
        if let Some(p) = s.parent {
            has_child[p as usize] = true;
        }
    }
    for (i, s) in syms.iter_mut().enumerate() {
        if has_child[i] && s.depth == 0 {
            s.collapse = None;
        }
        if s.depth >= 2 {
            s.collapse = None;
        }
    }
    syms
}

fn strip_unquoted_hash_comment(s: &str) -> &str {
    let b = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        match quote {
            Some(q) => {
                if q == b'"' && b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    quote = None;
                }
            }
            None => match b[i] {
                b'"' | b'\'' => quote = Some(b[i]),
                b'#' if i == 0 || b[i - 1].is_ascii_whitespace() => {
                    return s[..i].trim_end();
                }
                _ => {}
            },
        }
        i += 1;
    }
    s.trim_end()
}

fn is_yaml_int(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_');
    }
    if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        return !oct.is_empty() && oct.bytes().all(|b| matches!(b, b'0'..=b'7' | b'_'));
    }
    s.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

fn is_yaml_float(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".inf" | "+.inf" | "-.inf" | ".nan" | "inf" | "+inf" | "-inf" | "nan"
    ) {
        return true;
    }
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() || !s.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let has_dot_or_exp = s.contains('.') || s.contains('e') || s.contains('E');
    if !has_dot_or_exp {
        return false;
    }
    s.replace('_', "").parse::<f64>().is_ok()
}

fn strip_yaml_prefix_props(rest: &str) -> &str {
    let mut v = strip_unquoted_hash_comment(rest).trim();
    while v.starts_with('&') || v.starts_with('!') {
        match v.find(|c: char| c.is_ascii_whitespace()) {
            Some(pos) => v = v[pos..].trim_start(),
            None => return "",
        }
    }
    v
}

fn update_yaml_flow_depth(s: &str, depth: &mut usize) {
    let b = strip_unquoted_hash_comment(s).as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                if q == b'"' && c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'"' | b'\'' => quote = Some(c),
                b'[' | b'{' => *depth += 1,
                b']' | b'}' => *depth = depth.saturating_sub(1),
                _ => {}
            },
        }
        i += 1;
    }
}

fn count_flow_items(s: &str, open: u8, close: u8) -> usize {
    let b = s.as_bytes();
    if b.is_empty() || b[0] != open {
        return 0;
    }
    let inner = &b[1..];
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut count = 0usize;
    let mut has_token = false;
    let mut i = 0;
    while i < inner.len() {
        let c = inner[i];
        match quote {
            Some(q) => {
                if q == b'"' && c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'"' | b'\'' => {
                    quote = Some(c);
                    has_token = true;
                }
                b'[' | b'{' => {
                    depth += 1;
                    has_token = true;
                }
                c if c == close && depth == 0 => break,
                b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                }
                b',' if depth == 0 => {
                    if has_token {
                        count += 1;
                        has_token = false;
                    }
                }
                c if !c.is_ascii_whitespace() => {
                    has_token = true;
                }
                _ => {}
            },
        }
        i += 1;
    }
    if has_token {
        count += 1;
    }
    count
}

fn collect_yaml_flow_span(
    first_val: &str,
    start: usize,
    end: usize,
    src: &[u8],
    lines: &[u32],
) -> String {
    let mut joined = String::from(first_val);
    for row in (start + 1)..=end {
        let l = line(src, lines, row);
        let s = String::from_utf8_lossy(l);
        let part = strip_unquoted_hash_comment(&s).trim();
        if !part.is_empty() {
            joined.push(' ');
            joined.push_str(part);
        }
    }
    joined
}

fn is_yaml_seq_line(t: &[u8]) -> bool {
    t == b"-" || t.starts_with(b"- ") || t.starts_with(b"-\t")
}

fn infer_yaml_inline(
    key: &str,
    rest: &str,
    start: usize,
    end: usize,
    src: &[u8],
    lines: &[u32],
) -> Option<(String, String)> {
    let v = strip_yaml_prefix_props(rest);
    if v.is_empty() {
        return None;
    }
    if v.starts_with('|') || v.starts_with('>') {
        return Some(("str".to_string(), format!("{key}: str")));
    }
    if v.starts_with('[') {
        let n = if v.ends_with(']') {
            count_flow_items(v, b'[', b']')
        } else {
            let joined = collect_yaml_flow_span(v, start, end, src, lines);
            count_flow_items(&joined, b'[', b']')
        };
        let shape = format!("list[{n}]");
        return Some((shape.clone(), format!("{key}: {shape}")));
    }
    if v.starts_with('{') {
        let n = if v.ends_with('}') {
            count_flow_items(v, b'{', b'}')
        } else {
            let joined = collect_yaml_flow_span(v, start, end, src, lines);
            count_flow_items(&joined, b'{', b'}')
        };
        let shape = format!("map({})", count_keys(n));
        return Some((shape.clone(), format!("{key}: {shape}")));
    }
    if matches!(v, "null" | "Null" | "NULL" | "~") {
        return Some(("null".to_string(), format!("{key}: null")));
    }
    if matches!(v, "true" | "True" | "TRUE" | "false" | "False" | "FALSE") {
        let bval = v.to_ascii_lowercase();
        return Some(("bool".to_string(), format!("{key}: bool = {bval}")));
    }
    if is_yaml_int(v) {
        return Some((
            "int".to_string(),
            format!("{key}: int = {}", clip(v, SHORT_SCALAR_MAX)),
        ));
    }
    if is_yaml_float(v) {
        return Some((
            "float".to_string(),
            format!("{key}: float = {}", clip(v, SHORT_SCALAR_MAX)),
        ));
    }
    let unquoted = if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
        || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
    {
        &v[1..v.len() - 1]
    } else {
        v
    };
    let char_len = unquoted.chars().count();
    if char_len <= SHORT_SCALAR_MAX {
        Some(("str".to_string(), format!("{key}: str = {v}")))
    } else {
        let shape = format!("str[{char_len}]");
        Some((shape.clone(), format!("{key}: {shape}")))
    }
}

fn infer_yaml_block(
    key: &str,
    key_indent: usize,
    start: usize,
    end: usize,
    src: &[u8],
    lines: &[u32],
) -> (String, String) {
    if end <= start {
        return ("null".to_string(), format!("{key}: null"));
    }
    let mut child_ind: Option<usize> = None;
    let mut is_seq = false;
    let mut is_map = false;
    for row in (start + 1)..=end {
        let l = line(src, lines, row);
        if is_blank(l) {
            continue;
        }
        let ind = indent_of(l);
        let t = &l[ind..];
        if t.starts_with(b"#") || t.starts_with(b"---") || t.starts_with(b"...") {
            continue;
        }
        if is_yaml_seq_line(t) && ind >= key_indent {
            child_ind = Some(ind);
            is_seq = true;
            break;
        }
        if ind > key_indent {
            child_ind = Some(ind);
            is_map = find_yaml_colon(t).is_some();
            break;
        }
        break;
    }
    let Some(ci) = child_ind else {
        return ("null".to_string(), format!("{key}: null"));
    };
    if is_seq {
        let mut count = 0usize;
        let mut block_scalar: Option<usize> = None;
        for row in (start + 1)..=end {
            let l = line(src, lines, row);
            if is_blank(l) {
                continue;
            }
            let ind = indent_of(l);
            if let Some(bi) = block_scalar {
                if ind > bi {
                    continue;
                }
                block_scalar = None;
            }
            let t = &l[ind..];
            if t.starts_with(b"#") {
                continue;
            }
            if ind == ci && is_yaml_seq_line(t) {
                count += 1;
            }
            let rest_t = t.strip_prefix(b"- ").unwrap_or(t);
            if let Some(colon) = find_yaml_colon(rest_t) {
                let r = String::from_utf8_lossy(&rest_t[colon + 1..]);
                let rv = strip_yaml_prefix_props(&r);
                if rv.starts_with('|') || rv.starts_with('>') {
                    block_scalar = Some(ind);
                }
            }
        }
        let shape = format!("list[{count}]");
        return (shape.clone(), format!("{key}: {shape}"));
    }
    if is_map {
        let mut count = 0usize;
        let mut block_scalar: Option<usize> = None;
        for row in (start + 1)..=end {
            let l = line(src, lines, row);
            if is_blank(l) {
                continue;
            }
            let ind = indent_of(l);
            if let Some(bi) = block_scalar {
                if ind > bi {
                    continue;
                }
                block_scalar = None;
            }
            let t = &l[ind..];
            if t.starts_with(b"#") {
                continue;
            }
            if ind == ci
                && let Some(colon) = find_yaml_colon(t)
            {
                count += 1;
                let r = String::from_utf8_lossy(&t[colon + 1..]);
                let rv = strip_yaml_prefix_props(&r);
                if rv.starts_with('|') || rv.starts_with('>') {
                    block_scalar = Some(ind);
                }
            }
        }
        let shape = format!("map({})", count_keys(count));
        return (shape.clone(), format!("{key}: {shape}"));
    }
    ("str".to_string(), format!("{key}: str"))
}

fn yaml(src: &[u8], lines: &[u32]) -> Vec<Symbol> {
    let mut syms: Vec<Symbol> = Vec::new();
    let mut levels: Vec<usize> = Vec::new();
    let mut meta: Vec<(usize, String)> = Vec::new();
    let mut indents: Vec<usize> = Vec::new();
    let mut block_scalar_indent: Option<usize> = None;
    let mut flow_depth: usize = 0;
    let n = lines.len();
    for i in 0..n {
        let l = line(src, lines, i);
        if is_blank(l) {
            continue;
        }
        let ind = indent_of(l);
        if let Some(bi) = block_scalar_indent {
            if ind > bi {
                continue;
            }
            block_scalar_indent = None;
        }
        let t = &l[ind..];
        if t.starts_with(b"#") || t.starts_with(b"---") || t.starts_with(b"...") {
            continue;
        }
        if flow_depth > 0 {
            let s = String::from_utf8_lossy(t);
            update_yaml_flow_depth(&s, &mut flow_depth);
            continue;
        }
        let (t, ind) = if let Some(rest) = t.strip_prefix(b"- ") {
            (rest, ind + 2)
        } else {
            (t, ind)
        };
        let Some(colon) = find_yaml_colon(t) else {
            continue;
        };
        let key = String::from_utf8_lossy(&t[..colon]);
        let key = key.trim().trim_matches(|c| c == '"' || c == '\'');
        if key.is_empty() || key.contains(' ') && key.len() > 60 {
            continue;
        }
        let rest = String::from_utf8_lossy(&t[colon + 1..]);
        let rest = rest.trim();
        let val_head = strip_yaml_prefix_props(rest);
        if val_head.starts_with('|') || val_head.starts_with('>') {
            block_scalar_indent = Some(ind);
        } else if val_head.starts_with('[') || val_head.starts_with('{') {
            update_yaml_flow_depth(val_head, &mut flow_depth);
        }
        while let Some(&top) = indents.last() {
            if top >= ind {
                indents.pop();
            } else {
                break;
            }
        }
        let level = indents.len();
        indents.push(ind);
        if level > 1 {
            continue;
        }
        syms.push(Symbol {
            kind: Kind::Key,
            name: key.to_string(),
            scope: None,
            label: clip(
                &format!("{key}:{}{}", if rest.is_empty() { "" } else { " " }, rest),
                120,
            ),
            start: i as u32,
            def: i as u32,
            end: i as u32,
            collapse: None,
            parent: None,
            depth: 0,
            visibility: Visibility::Unknown,
            is_test: false,
            attrs: Vec::new(),
            container_sig: None,
            value_shape: None,
        });
        levels.push(level);
        meta.push((ind, rest.to_string()));
    }
    let last = n.saturating_sub(1) as u32;
    close_by_level(&mut syms, &levels, src, lines, last);
    for (s, (key_ind, rest)) in syms.iter_mut().zip(meta.iter()) {
        let (shape, label) =
            infer_yaml_inline(&s.name, rest, s.start as usize, s.end as usize, src, lines)
                .unwrap_or_else(|| {
                    infer_yaml_block(
                        &s.name,
                        *key_ind,
                        s.start as usize,
                        s.end as usize,
                        src,
                        lines,
                    )
                });
        s.value_shape = Some(shape);
        s.label = clip(&label, 120);
    }
    let mut has_child = vec![false; syms.len()];
    for s in &syms {
        if let Some(p) = s.parent {
            has_child[p as usize] = true;
        }
    }
    for (i, s) in syms.iter_mut().enumerate() {
        if !has_child[i] && s.end >= s.start + 3 {
            s.collapse = Some((s.start + 1, s.end));
        }
    }
    syms
}

fn find_yaml_colon(t: &[u8]) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in t.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' if i == 0 => quote = Some(b),
                b'#' if i > 0 && t[i - 1] == b' ' => return None,
                b':' if i + 1 == t.len() || t[i + 1] == b' ' || t[i + 1] == b'\t' => {
                    return if i > 0 { Some(i) } else { None };
                }
                b'{' | b'[' if i == 0 => return None,
                _ => {}
            },
        }
    }
    None
}

fn unquote_toml_seg(s: &str) -> String {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn split_toml_dotted(raw: &str) -> (Option<String>, String) {
    let b = raw.as_bytes();
    let mut quote: Option<u8> = None;
    let mut last_dot: Option<usize> = None;
    let mut i = 0;
    while i < b.len() {
        match quote {
            Some(q) => {
                if q == b'"' && b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    quote = None;
                }
            }
            None => match b[i] {
                b'"' | b'\'' => quote = Some(b[i]),
                b'.' => last_dot = Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    match last_dot {
        Some(pos) => {
            let left = raw[..pos].trim();
            let right = unquote_toml_seg(&raw[pos + 1..]);
            if left.is_empty() {
                (None, right)
            } else {
                let mut scope_parts = Vec::new();
                let lb = left.as_bytes();
                let mut q: Option<u8> = None;
                let mut seg_start = 0;
                let mut j = 0;
                while j < lb.len() {
                    match q {
                        Some(qc) => {
                            if qc == b'"' && lb[j] == b'\\' {
                                j += 2;
                                continue;
                            }
                            if lb[j] == qc {
                                q = None;
                            }
                        }
                        None => match lb[j] {
                            b'"' | b'\'' => q = Some(lb[j]),
                            b'.' => {
                                scope_parts.push(unquote_toml_seg(&left[seg_start..j]));
                                seg_start = j + 1;
                            }
                            _ => {}
                        },
                    }
                    j += 1;
                }
                scope_parts.push(unquote_toml_seg(&left[seg_start..]));
                (Some(scope_parts.join(".")), right)
            }
        }
        None => (None, unquote_toml_seg(raw)),
    }
}

fn parse_toml_header(t: &[u8]) -> Option<(bool, String)> {
    let array = t.starts_with(b"[[");
    let start = if array { 2 } else { 1 };
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < t.len() {
        match quote {
            Some(q) => {
                if q == b'"' && t[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if t[i] == q {
                    quote = None;
                }
            }
            None => match t[i] {
                b'"' | b'\'' => quote = Some(t[i]),
                b']' => {
                    if array {
                        if i + 1 < t.len() && t[i + 1] == b']' {
                            let h = String::from_utf8_lossy(&t[start..i]).trim().to_string();
                            return (!h.is_empty()).then_some((true, h));
                        }
                        return None;
                    }
                    let h = String::from_utf8_lossy(&t[start..i]).trim().to_string();
                    return (!h.is_empty()).then_some((false, h));
                }
                b'#' => return None,
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn find_toml_eq(t: &[u8]) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < t.len() {
        match quote {
            Some(q) => {
                if q == b'"' && t[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if t[i] == q {
                    quote = None;
                }
            }
            None => match t[i] {
                b'"' | b'\'' => quote = Some(t[i]),
                b'#' | b'[' | b']' | b'{' | b'}' => return None,
                b'=' => return (i > 0).then_some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

struct TomlScanState {
    multiline: Option<u8>,
    brackets: usize,
    braces: usize,
}

impl TomlScanState {
    fn new() -> Self {
        Self {
            multiline: None,
            brackets: 0,
            braces: 0,
        }
    }

    fn is_open(&self) -> bool {
        self.multiline.is_some() || self.brackets > 0 || self.braces > 0
    }

    fn feed(&mut self, slice: &[u8]) -> usize {
        let mut i = 0;
        let n = slice.len();
        let mut quote: Option<u8> = None;
        let mut end_pos = n;
        while i < n {
            if let Some(mq) = self.multiline {
                if mq == b'"' && slice[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if i + 2 < n && slice[i] == mq && slice[i + 1] == mq && slice[i + 2] == mq {
                    i += 3;
                    while i < n && slice[i] == mq {
                        i += 1;
                    }
                    self.multiline = None;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(q) = quote {
                if q == b'"' && slice[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if slice[i] == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match slice[i] {
                b'#' => {
                    end_pos = i;
                    break;
                }
                b'"' | b'\'' => {
                    let q = slice[i];
                    if i + 2 < n && slice[i + 1] == q && slice[i + 2] == q {
                        self.multiline = Some(q);
                        i += 3;
                        continue;
                    }
                    quote = Some(q);
                }
                b'[' => self.brackets += 1,
                b']' => self.brackets = self.brackets.saturating_sub(1),
                b'{' => self.braces += 1,
                b'}' => self.braces = self.braces.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
        end_pos
    }
}

fn is_toml_int(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    if let Some(hex) = s.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_');
    }
    if let Some(oct) = s.strip_prefix("0o") {
        return !oct.is_empty() && oct.bytes().all(|b| matches!(b, b'0'..=b'7' | b'_'));
    }
    if let Some(bin) = s.strip_prefix("0b") {
        return !bin.is_empty() && bin.bytes().all(|b| matches!(b, b'0' | b'1' | b'_'));
    }
    s.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

fn is_toml_float(s: &str) -> bool {
    let s_no_sign = s.strip_prefix(['+', '-']).unwrap_or(s);
    if matches!(s_no_sign, "inf" | "nan") {
        return true;
    }
    if !s_no_sign.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    if !(s_no_sign.contains('.') || s_no_sign.contains('e') || s_no_sign.contains('E')) {
        return false;
    }
    s.replace('_', "").parse::<f64>().is_ok()
}

fn is_toml_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    let is_date = b.len() >= 10
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4] == b'-'
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[7] == b'-'
        && b[8..10].iter().all(|c| c.is_ascii_digit());
    let is_time = b.len() >= 8
        && b[0..2].iter().all(|c| c.is_ascii_digit())
        && b[2] == b':'
        && b[3..5].iter().all(|c| c.is_ascii_digit())
        && b[5] == b':'
        && b[6..8].iter().all(|c| c.is_ascii_digit());
    is_date || is_time
}

fn extract_toml_inline_table_keys(raw: &[u8]) -> (Vec<String>, usize) {
    let mut keys = Vec::new();
    let mut total = 0usize;
    let n = raw.len();
    if n < 2 || raw[0] != b'{' {
        return (keys, 0);
    }
    let mut i = 1;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut expecting_key = true;
    let mut key_start = 1;
    while i < n {
        let c = raw[i];
        if let Some(q) = quote {
            if q == b'"' && c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'#' => {
                while i < n && raw[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' => quote = Some(c),
            b'{' | b'[' => depth += 1,
            b'}' if depth == 0 => break,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 && expecting_key => {
                let k = String::from_utf8_lossy(&raw[key_start..i])
                    .trim()
                    .to_string();
                if !k.is_empty() {
                    total += 1;
                    if keys.len() < MAX_SAMPLE_KEYS {
                        keys.push(clip(&unquote_toml_seg(&k), 24));
                    }
                }
                expecting_key = false;
            }
            b',' if depth == 0 => {
                expecting_key = true;
                key_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    (keys, total)
}

fn infer_toml_array_shape(raw: &[u8]) -> String {
    let n = raw.len();
    if n < 2 || raw[0] != b'[' {
        return "array[0]".to_string();
    }
    let mut i = 1;
    let mut depth = 0usize;
    let mut multiline: Option<u8> = None;
    let mut quote: Option<u8> = None;
    let mut count = 0usize;
    let mut in_elem = false;
    let mut all_inline_tables = true;
    let mut first_table: Option<(usize, usize)> = None;
    let mut current_table_start: Option<usize> = None;
    while i < n {
        let c = raw[i];
        if let Some(mq) = multiline {
            if mq == b'"' && c == b'\\' {
                i += 2;
                continue;
            }
            if i + 2 < n && raw[i] == mq && raw[i + 1] == mq && raw[i + 2] == mq {
                i += 3;
                while i < n && raw[i] == mq {
                    i += 1;
                }
                multiline = None;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if q == b'"' && c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'#' => {
                while i < n && raw[i] != b'\n' {
                    i += 1;
                }
            }
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b']' if depth == 0 => break,
            b',' if depth == 0 => {
                in_elem = false;
            }
            b'{' => {
                if depth == 0 && !in_elem {
                    in_elem = true;
                    count += 1;
                    if first_table.is_none() {
                        current_table_start = Some(i);
                    }
                }
                depth += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(s) = current_table_start.take()
                {
                    first_table = Some((s, i + 1));
                }
            }
            b'[' => {
                if depth == 0 && !in_elem {
                    in_elem = true;
                    count += 1;
                    all_inline_tables = false;
                }
                depth += 1;
            }
            b']' => {
                depth = depth.saturating_sub(1);
            }
            b'"' | b'\'' => {
                if depth == 0 && !in_elem {
                    in_elem = true;
                    count += 1;
                    all_inline_tables = false;
                }
                if i + 2 < n && raw[i + 1] == c && raw[i + 2] == c {
                    multiline = Some(c);
                    i += 3;
                    continue;
                }
                quote = Some(c);
            }
            _ => {
                if depth == 0 && !in_elem {
                    in_elem = true;
                    count += 1;
                    all_inline_tables = false;
                }
            }
        }
        i += 1;
    }
    if count > 0
        && all_inline_tables
        && let Some((s, e)) = first_table
    {
        let (keys, total) = extract_toml_inline_table_keys(&raw[s..e]);
        if total > 0 {
            return format!("array[{count}] of {}", format_key_sample(&keys, total));
        }
    }
    format!("array[{count}]")
}

fn infer_toml_value_shape(raw: &[u8]) -> (String, String) {
    let trimmed = String::from_utf8_lossy(raw);
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        return ("value".to_string(), "value".to_string());
    }
    let bytes = trimmed.as_bytes();
    if bytes.starts_with(b"\"\"\"") || bytes.starts_with(b"'''") {
        let delim = &trimmed[..3];
        let body = &trimmed[3..];
        let inner = match body.rfind(delim) {
            Some(pos) => &body[..pos],
            None => body,
        };
        let inner = inner
            .strip_prefix("\r\n")
            .or_else(|| inner.strip_prefix('\n'))
            .unwrap_or(inner);
        let char_len = inner.chars().count();
        if !inner.contains('\n') && char_len <= SHORT_SCALAR_MAX {
            return ("str".to_string(), format!("str = \"{inner}\""));
        }
        let shape = format!("str[{char_len}]");
        return (shape.clone(), shape);
    }
    if bytes[0] == b'"' || bytes[0] == b'\'' {
        let q = bytes[0];
        let mut i = 1;
        while i < bytes.len() {
            if q == b'"' && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                break;
            }
            i += 1;
        }
        let inner = &trimmed[1..i.min(trimmed.len())];
        let char_len = inner.chars().count();
        if char_len <= SHORT_SCALAR_MAX {
            let lit = if i < bytes.len() {
                &trimmed[..=i]
            } else {
                trimmed
            };
            return ("str".to_string(), format!("str = {lit}"));
        }
        let shape = format!("str[{char_len}]");
        return (shape.clone(), shape);
    }
    if bytes[0] == b'[' {
        let shape = infer_toml_array_shape(bytes);
        return (shape.clone(), shape);
    }
    if bytes[0] == b'{' {
        let (keys, total) = extract_toml_inline_table_keys(bytes);
        let shape = format_key_sample(&keys, total);
        return (shape.clone(), shape);
    }
    let scalar = strip_unquoted_hash_comment(trimmed).trim();
    if matches!(scalar, "true" | "false") {
        return ("bool".to_string(), format!("bool = {scalar}"));
    }
    if is_toml_datetime(scalar) {
        return (
            "datetime".to_string(),
            format!("datetime = {}", clip(scalar, SHORT_SCALAR_MAX)),
        );
    }
    if is_toml_int(scalar) {
        return (
            "int".to_string(),
            format!("int = {}", clip(scalar, SHORT_SCALAR_MAX)),
        );
    }
    if is_toml_float(scalar) {
        return (
            "float".to_string(),
            format!("float = {}", clip(scalar, SHORT_SCALAR_MAX)),
        );
    }
    ("value".to_string(), clip(scalar, SHORT_SCALAR_MAX))
}

fn toml(src: &[u8], lines: &[u32]) -> Vec<Symbol> {
    let mut syms: Vec<Symbol> = Vec::new();
    let mut section_indices: Vec<usize> = Vec::new();
    let mut section_key_counts: Vec<usize> = Vec::new();
    let mut section_emitted_keys: Vec<usize> = Vec::new();
    let mut total_emitted_keys = 0usize;
    let mut current_section: Option<usize> = None;
    let n = lines.len();
    let mut scan = TomlScanState::new();
    let mut pending_key: Option<(Option<usize>, usize, String, bool)> = None;
    for i in 0..n {
        let line_start = lines[i] as usize;
        let l = line(src, lines, i);
        if scan.is_open() {
            let cut = scan.feed(l);
            if !scan.is_open()
                && let Some((sym_idx, val_start, display_key, is_container)) = pending_key.take()
                && let Some(idx) = sym_idx
            {
                let val_end = (line_start + cut).min(src.len());
                let (shape, rhs) = infer_toml_value_shape(&src[val_start.min(val_end)..val_end]);
                syms[idx].end = i as u32;
                syms[idx].value_shape = Some(shape);
                syms[idx].label = clip(&format!("{display_key}: {rhs}"), 120);
                if syms[idx].end >= syms[idx].start + 3 {
                    if is_container && syms[idx].end - 1 > syms[idx].start + 1 {
                        syms[idx].collapse = Some((syms[idx].start + 1, syms[idx].end - 1));
                    } else {
                        syms[idx].collapse = Some((syms[idx].start + 1, syms[idx].end));
                    }
                }
            }
            continue;
        }
        let ind = indent_of(l);
        let t = &l[ind..];
        if t.is_empty() || t.starts_with(b"#") {
            continue;
        }
        if t.starts_with(b"[")
            && let Some((array, header)) = parse_toml_header(t)
        {
            let (scope, name) = split_toml_dotted(&header);
            let idx = syms.len();
            syms.push(Symbol {
                kind: Kind::Section,
                name,
                scope,
                label: if array {
                    format!("[[{header}]]")
                } else {
                    format!("[{header}]")
                },
                start: i as u32,
                def: i as u32,
                end: i as u32,
                collapse: None,
                parent: None,
                depth: 0,
                visibility: Visibility::Unknown,
                is_test: false,
                attrs: Vec::new(),
                container_sig: None,
                value_shape: None,
            });
            section_indices.push(idx);
            section_key_counts.push(0);
            section_emitted_keys.push(0);
            current_section = Some(section_indices.len() - 1);
            continue;
        }
        let Some(eq) = find_toml_eq(t) else {
            continue;
        };
        let raw_key = String::from_utf8_lossy(&t[..eq]);
        let display_key = raw_key.trim().to_string();
        if display_key.is_empty() {
            continue;
        }
        let after_eq = &t[eq + 1..];
        let val_ws = indent_of(after_eq);
        let val_slice = &after_eq[val_ws..];
        let val_byte_start = line_start + ind + eq + 1 + val_ws;
        let is_container = val_slice.starts_with(b"[") || val_slice.starts_with(b"{");
        let cut = scan.feed(val_slice);
        let can_emit = if let Some(si) = current_section {
            section_key_counts[si] += 1;
            section_emitted_keys[si] < MAX_TOML_KEYS_PER_SECTION
                && total_emitted_keys < MAX_TOML_KEYS_TOTAL
        } else {
            total_emitted_keys < MAX_TOML_KEYS_TOTAL
        };
        let sym_idx = if can_emit {
            let (scope, name) = split_toml_dotted(&display_key);
            let parent_sym = current_section.map(|si| section_indices[si] as u32);
            let depth = if parent_sym.is_some() { 1 } else { 0 };
            let idx = syms.len();
            syms.push(Symbol {
                kind: Kind::Key,
                name,
                scope,
                label: clip(&display_key, 120),
                start: i as u32,
                def: i as u32,
                end: i as u32,
                collapse: None,
                parent: parent_sym,
                depth,
                visibility: Visibility::Unknown,
                is_test: false,
                attrs: Vec::new(),
                container_sig: None,
                value_shape: None,
            });
            if let Some(si) = current_section {
                section_emitted_keys[si] += 1;
            }
            total_emitted_keys += 1;
            Some(idx)
        } else {
            None
        };
        if scan.is_open() {
            pending_key = Some((sym_idx, val_byte_start, display_key, is_container));
        } else if let Some(idx) = sym_idx {
            let val_end = (val_byte_start + cut).min(src.len());
            let (shape, rhs) = infer_toml_value_shape(&src[val_byte_start.min(val_end)..val_end]);
            syms[idx].value_shape = Some(shape);
            syms[idx].label = clip(&format!("{display_key}: {rhs}"), 120);
        }
    }
    let last = n.saturating_sub(1) as u32;
    if let Some((Some(idx), val_start, display_key, _)) = pending_key.take() {
        let (shape, rhs) = infer_toml_value_shape(&src[val_start.min(src.len())..]);
        syms[idx].end = last.max(syms[idx].start);
        syms[idx].value_shape = Some(shape);
        syms[idx].label = clip(&format!("{display_key}: {rhs}"), 120);
    }
    for (pos, &sec_idx) in section_indices.iter().enumerate() {
        let mut end = if pos + 1 < section_indices.len() {
            syms[section_indices[pos + 1]].start.saturating_sub(1)
        } else {
            last
        };
        while end > syms[sec_idx].start && is_blank(line(src, lines, end as usize)) {
            end -= 1;
        }
        syms[sec_idx].end = end.max(syms[sec_idx].start);
        let shape = format!("table({})", count_keys(section_key_counts[pos]));
        syms[sec_idx].value_shape = Some(shape.clone());
        syms[sec_idx].label = clip(&format!("{}  {shape}", syms[sec_idx].label), 120);
        if syms[sec_idx].end >= syms[sec_idx].start + 3 {
            syms[sec_idx].collapse = Some((syms[sec_idx].start + 1, syms[sec_idx].end));
        }
    }
    syms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::line_starts;

    fn outline_of(lang: LangId, s: &str) -> Vec<(String, u32, u32, u16)> {
        let ls = line_starts(s.as_bytes());
        outline(lang, s.as_bytes(), &ls)
            .symbols
            .into_iter()
            .map(|s| (s.name, s.start + 1, s.end + 1, s.depth))
            .collect()
    }

    #[test]
    fn markdown_headings_and_fences() {
        let md = "# Title\nintro\n\n## Install\nrun it\n```\n# not a heading\n```\n\n## Usage\ntext\nSetext\n------\nmore\n";
        let o = outline_of(LangId::Markdown, md);
        assert_eq!(
            o,
            vec![
                ("Title".into(), 1, 14, 0),
                ("Install".into(), 4, 8, 1),
                ("Usage".into(), 10, 11, 1),
                ("Setext".into(), 12, 14, 1),
            ]
        );
    }

    #[test]
    fn markdown_link_extraction() {
        let md = "\
---
see: [frontmatter](fm.md)
---
# Guide

Read [SLA](../policies/sla.md#escalation-tiers \"SLA doc\") and [`skill`](../skills/SKILL.md).
Also [spaced](<docs/my file.md#part-1> 'Title') and [pct](docs/a%20b.md#sec).
Skip ![img](diagram.png), `[inline](code.md)`, `` ` [dbl](code2.md) ` ``, and [same](#local).
Skip [web](https://example.com/a.md), [http](HTTP://x.io), [mail](mailto:a@b.c), [file](file:///etc/passwd), [js](javascript:void(0)), [data](data:text/plain,hi), [ftp](ftp://x/y), [tel](tel:123).
Badge [![ci](badge.svg)](docs/ci.md) and paren [fn](dir/a(1).md).
```markdown
[fenced-bt](fenced1.md)
```
~~~
[fenced-tilde](fenced2.md)
~~~
[ref1]: ./sub/guide.md \"Sub Guide\"
[ref2]: <./sub/my%20doc.md#h2> 'H2'
[ref-ext]: https://example.com
[^1]: footnote citing [foot](foot.md)
[NOTE]: prose citing [note](note.md) here
";
        let ls = line_starts(md.as_bytes());
        let o = outline(LangId::Markdown, md.as_bytes(), &ls);
        let got: Vec<(&str, &str, Option<&str>, u32)> = o
            .links
            .iter()
            .map(|l| {
                (
                    l.label.as_str(),
                    l.target.as_str(),
                    l.anchor.as_deref(),
                    l.line,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("SLA", "../policies/sla.md", Some("escalation-tiers"), 5),
                ("`skill`", "../skills/SKILL.md", None, 5),
                ("spaced", "docs/my file.md", Some("part-1"), 6),
                ("pct", "docs/a b.md", Some("sec"), 6),
                ("![ci](badge.svg)", "docs/ci.md", None, 9),
                ("fn", "dir/a(1).md", None, 9),
                ("ref1", "./sub/guide.md", None, 16),
                ("ref2", "./sub/my doc.md", Some("h2"), 17),
                ("foot", "foot.md", None, 19),
                ("note", "note.md", None, 20),
            ]
        );
    }

    #[test]
    fn markdown_backtick_path_extraction() {
        let md = "\
# Ops

Use `playbooks/prototype.md`, `../references/bugbot-triage.md`, `docs/harness/antigravity.md`, `worker.md`, `playbooks/canary.md#drain-window`, and `playbooks/`.
Skip `playbooks/<title>.md`, `src/*.rs`, `~/.agents/pstack.md`, `/etc/hosts`, `https://x/y.md`, `foo bar.md`, `plain_ident`, `.md`, `./`, `../`, `#local`, `[Code](./sub/guide.md)`, ![`alt.md`](img.png).
```sh
`fenced/path.md`
```
";
        let ls = line_starts(md.as_bytes());
        let o = outline(LangId::Markdown, md.as_bytes(), &ls);
        let got: Vec<(&str, Option<&str>, u32)> = o
            .links
            .iter()
            .map(|l| (l.target.as_str(), l.anchor.as_deref(), l.line))
            .collect();
        assert_eq!(
            got,
            vec![
                ("playbooks/prototype.md", None, 2),
                ("../references/bugbot-triage.md", None, 2),
                ("docs/harness/antigravity.md", None, 2),
                ("worker.md", None, 2),
                ("playbooks/canary.md", Some("drain-window"), 2),
                ("playbooks/", None, 2),
            ]
        );
    }

    #[test]
    fn backtick_flood_never_starves_standard_markdown_links() {
        let mut md = String::from("# Flood\n");
        for i in 0..300 {
            md.push_str(&format!("Token `application/json-{i}` and `yes/no`.\n"));
        }
        md.push_str("Real [Spec](docs/spec.md) and [Guide](docs/guide.md).\n");
        let ls = line_starts(md.as_bytes());
        let o = outline(LangId::Markdown, md.as_bytes(), &ls);
        assert_eq!(o.links.len(), MAX_MD_LINKS);
        let targets: Vec<&str> = o.links.iter().map(|l| l.target.as_str()).collect();
        assert!(targets.contains(&"docs/spec.md"));
        assert!(targets.contains(&"docs/guide.md"));
    }

    #[test]
    fn markdown_links_bounded_at_cap() {
        let mut md = String::from("# Many\n");
        for i in 0..300 {
            md.push_str(&format!("[l{i}](f{i}.md)\n"));
        }
        let ls = line_starts(md.as_bytes());
        let o = outline(LangId::Markdown, md.as_bytes(), &ls);
        assert_eq!(o.links.len(), MAX_MD_LINKS);
        assert_eq!(o.links[0].target, "f0.md");
        assert_eq!(o.links[MAX_MD_LINKS - 1].target, "f255.md");
    }

    #[test]
    fn json_members_with_ranges() {
        let j = "{\n  \"name\": \"x\",\n  \"scripts\": {\n    \"build\": \"tsc\",\n    \"test\": \"vitest\"\n  },\n  // comment\n  \"deps\": [1,\n    2]\n}\n";
        let o = outline_of(LangId::Json, j);
        assert_eq!(
            o,
            vec![
                ("name".into(), 2, 2, 0),
                ("scripts".into(), 3, 6, 0),
                ("build".into(), 4, 4, 1),
                ("test".into(), 5, 5, 1),
                ("deps".into(), 8, 9, 0),
            ]
        );
    }

    #[test]
    fn json_malformed_does_not_panic() {
        for j in [
            "{\"a\"}:1",
            "[{\"k\"}]: x",
            ":::",
            "{\"a\": {\"b\"}}: 2",
            "\"x\":",
        ] {
            let _ = outline_of(LangId::Json, j);
        }
    }

    #[test]
    fn yaml_two_levels() {
        let y = "name: CI\non:\n  push:\n    branches: [main]\njobs:\n  build:\n    runs-on: macos-latest\n    steps:\n      - run: make\n  test:\n    script: |\n      a: b\n";
        let o = outline_of(LangId::Yaml, y);
        assert_eq!(
            o,
            vec![
                ("name".into(), 1, 1, 0),
                ("on".into(), 2, 4, 0),
                ("push".into(), 3, 4, 1),
                ("jobs".into(), 5, 12, 0),
                ("build".into(), 6, 9, 1),
                ("test".into(), 10, 12, 1),
            ]
        );
    }

    #[test]
    fn toml_tables_and_keys() {
        let t = "title = \"demo\"\n\n[package]\nname = \"x\"\n\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n[profile.release]\nlto = true\n";
        let ls = line_starts(t.as_bytes());
        let out = outline(LangId::Toml, t.as_bytes(), &ls);
        let summary: Vec<(String, u32, u32, u16, Option<String>)> = out
            .symbols
            .iter()
            .map(|s| {
                (
                    s.name.clone(),
                    s.start + 1,
                    s.end + 1,
                    s.depth,
                    s.value_shape.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("title".into(), 1, 1, 0, Some("str".into())),
                ("package".into(), 3, 4, 0, Some("table(1 key)".into())),
                ("name".into(), 4, 4, 1, Some("str".into())),
                ("dependencies".into(), 6, 7, 0, Some("table(1 key)".into())),
                ("serde".into(), 7, 7, 1, Some("{version, features}".into())),
                ("release".into(), 9, 10, 0, Some("table(1 key)".into())),
                ("lto".into(), 10, 10, 1, Some("bool".into())),
            ]
        );
        assert_eq!(out.find("profile.release"), vec![5]);
        assert_eq!(out.find("profile.release.lto"), vec![6]);
        assert_eq!(out.find("dependencies"), vec![3]);
        assert_eq!(out.find("dependencies.serde"), vec![4]);
    }

    #[test]
    fn json_array_of_objects_shape() {
        let j = "{\n  \"service\": \"billing\",\n  \"events\": [\n    {\"id\": 1, \"ts\": \"t1\", \"level\": \"info\", \"msg\": \"ok\", \"extra\": true},\n    {\"id\": 2, \"ts\": \"t2\", \"level\": \"error\", \"msg\": \"bad\", \"extra\": false}\n  ]\n}\n";
        let ls = line_starts(j.as_bytes());
        let out = outline(LangId::Json, j.as_bytes(), &ls);
        assert_eq!(out.symbols.len(), 2);
        assert_eq!(out.symbols[0].value_shape.as_deref(), Some("str"));
        assert_eq!(out.symbols[0].label, "\"service\": str");
        assert_eq!(
            out.symbols[1].value_shape.as_deref(),
            Some("array[2] of {id, ts, level, msg, ...}")
        );
        assert_eq!(
            out.symbols[1].label,
            "\"events\": array[2] of {id, ts, level, msg, ...}"
        );
    }

    #[test]
    fn yaml_shapes() {
        let y = "name: CI\nretries: 3\ndebug: true\nservices:\n  - api\n  - worker\njobs:\n  build:\n    runs-on: macos-15\n";
        let ls = line_starts(y.as_bytes());
        let out = outline(LangId::Yaml, y.as_bytes(), &ls);
        let shapes: Vec<(&str, Option<&str>, &str)> = out
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.value_shape.as_deref(), s.label.as_str()))
            .collect();
        assert_eq!(
            shapes,
            vec![
                ("name", Some("str"), "name: str = CI"),
                ("retries", Some("int"), "retries: int = 3"),
                ("debug", Some("bool"), "debug: bool = true"),
                ("services", Some("list[2]"), "services: list[2]"),
                ("jobs", Some("map(1 key)"), "jobs: map(1 key)"),
                ("build", Some("map(1 key)"), "build: map(1 key)"),
            ]
        );
    }

    #[test]
    fn markdown_backtick_symbol_line_range_and_route_filtering() {
        let md = "\
# Code References

Inspect `src/foo.rs::Bar`, `src/foo.rs::Type::method`, `src/foo.rs#L10-L20`, `src/foo.rs#L10`, `sibling.rs`, `sibling.rs::helper`, and `root_only.rs`.
Skip `/api/v1/users`, `/healthz`, `/api/v1/users.json`, `std::collections::HashMap`, `src/foo.rs::`, `src/foo.rs:::Bar`, `src/foo.rs::Bar::`, `src/foo.rs::a:b`, `src/foo/::Bar`, `https://example.com/a.rs`.
";
        let ls = line_starts(md.as_bytes());
        let o = outline(LangId::Markdown, md.as_bytes(), &ls);
        let formatted: Vec<String> = o
            .links
            .iter()
            .map(|l| format_doc_target(&l.target, l.anchor.as_deref()))
            .collect();
        assert_eq!(
            formatted,
            vec![
                "src/foo.rs#Bar",
                "src/foo.rs#Type.method",
                "src/foo.rs:10-20",
                "src/foo.rs:10",
                "sibling.rs",
                "sibling.rs#helper",
                "root_only.rs",
            ]
        );
        assert_eq!(
            format_doc_target("src/foo.rs", Some("L10-20")),
            "src/foo.rs:10-20"
        );
        assert_eq!(format_doc_target("src/foo.rs", Some("L0")), "src/foo.rs#L0");
        assert_eq!(
            format_doc_target("src/foo.rs", Some("L20-L10")),
            "src/foo.rs#L20-L10"
        );
        assert_eq!(
            format_doc_target("src/foo.rs", Some("l10")),
            "src/foo.rs#l10"
        );
    }

    #[test]
    fn asciidoc_headings_delimited_blocks_and_includes() {
        let doc = "\
= System Guide

Intro line.

== Getting Started ==

Install step 1.
Install step 2.
Install step 3.
include::chapters/install.adoc[leveloffset=+1]

=== Deep Dive

Detail 1.
Detail 2.
Detail 3.

====== Level Six

Leaf line 1.
Leaf line 2.
Leaf line 3.

======= Too Many Equals

----
== Heading Inside Listing
include::ignored/listing.adoc[]
----

....
== Heading Inside Literal
include::ignored/literal.adoc[]
....

////
== Heading Inside Comment Block
include::ignored/comment.adoc[]
////

======
====
== Heading Inside Nested Example
include::ignored/example.adoc[]
====
======

++++
== Heading Inside Passthrough
include::ignored/passthrough.adoc[]
++++

****
== Heading Inside Sidebar
include::ignored/sidebar.adoc[]
****

// include::ignored/single-line-comment.adoc[]
include::https://example.com/remote.adoc[]
include::{partialsdir}/attr.adoc[]
include::/etc/passwd[]
include::missing_brackets.adoc

== Appendix

include::chapter.adoc[]
Final line 1.
Final line 2.
Final line 3.
";
        let ls = line_starts(doc.as_bytes());
        let o = outline(LangId::AsciiDoc, doc.as_bytes(), &ls);
        let summary: Vec<_> = o
            .symbols
            .iter()
            .map(|s| {
                (
                    s.name.as_str(),
                    s.label.as_str(),
                    s.depth,
                    s.parent,
                    s.collapse,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("System Guide", "= System Guide", 0, None, None),
                ("Getting Started", "== Getting Started", 1, Some(0), None),
                ("Deep Dive", "=== Deep Dive", 2, Some(1), None),
                ("Level Six", "====== Level Six", 3, Some(2), Some((18, 61))),
                ("Appendix", "== Appendix", 1, Some(0), Some((64, 68))),
            ]
        );
        assert_eq!(o.find("getting-started"), vec![1]);
        assert_eq!(o.find("deep-dive"), vec![2]);
        assert_eq!(o.find("level-six"), vec![3]);
        assert_eq!(o.find("appendix"), vec![4]);

        let links: Vec<(&str, u32)> = o
            .links
            .iter()
            .map(|l| (l.target.as_str(), l.line))
            .collect();
        assert_eq!(
            links,
            vec![("chapters/install.adoc", 9), ("chapter.adoc", 65)]
        );
    }
}
