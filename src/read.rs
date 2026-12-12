//! The `read` tool: batched, budgeted, symbol-aware reading.
//!
//! Every target becomes an item with a ladder of views (full → collapsed →
//! skeleton → outline). Items are degraded largest-first — exploratory whole-file reads
//! before explicitly requested symbols, never explicit line ranges — until
//! the batch fits the token budget; anything still too large is cut with an
//! exact continuation target, never silently.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;

use crate::engine::{Engine, Loaded};
use crate::lang::LangId;
use crate::outline::Outline;
use crate::render::{self, MAX_LINE, MAX_LINE_FULL, numbered_bytes, push_lines};
use crate::source::{BigFile, Source, describe_binary};
use crate::util::{human_bytes, is_etag, parse_etag, thousands};
use crate::walk::{self, WalkOpts};
use crate::workspace::{self, PathError, Workspace};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Full content if it fits the budget, else collapsed (for logs/large JSON arrays), skeleton, or outline.
    #[default]
    Auto,
    /// Never collapse; paginate with exact continuation targets.
    Full,
    /// Signatures, docs and structure; function bodies collapsed.
    Skeleton,
    /// Symbols with line ranges only.
    Outline,
}

pub struct ReadRequest {
    pub targets: Vec<String>,
    pub mode: Mode,
    pub budget: Option<usize>,
    pub numbers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Sel {
    Whole,
    /// 1-based inclusive; `None` end = EOF.
    Lines(usize, Option<usize>),
    /// 1-based line whose enclosing symbol should be shown.
    Around(usize),
    Symbol(String),
}

#[derive(Debug)]
struct Target {
    path: Option<String>,
    sel: Sel,
    since: Option<u64>,
}

fn parse_line_spec(spec: &str) -> Option<Sel> {
    let spec = spec.trim();
    let num = |s: &str| -> Option<usize> {
        let s = s.trim().trim_start_matches(['L', 'l']);
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    if let Some((a, b)) = spec.split_once('-') {
        let a = num(a)?;
        if b.trim().is_empty() {
            return Some(Sel::Lines(a.max(1), None));
        }
        let b = num(b)?;
        return Some(Sel::Lines(a.max(1).min(b.max(1)), Some(b.max(a).max(1))));
    }
    num(spec).map(|n| Sel::Around(n.max(1)))
}

fn parse_target(raw: &str, exists: &dyn Fn(&str) -> bool) -> Target {
    let raw = Workspace::clean(raw);
    if let Some(sym) = raw.strip_prefix('#')
        && !sym.is_empty()
        && !exists(&raw)
    {
        return Target {
            path: None,
            sel: Sel::Symbol(sym.to_string()),
            since: None,
        };
    }
    let mut body: &str = &raw;
    let mut since = None;
    if let Some(at) = body.rfind('@') {
        let tag = &body[at + 1..];
        if is_etag(tag) && !exists(body) {
            since = parse_etag(tag);
            body = &body[..at];
        }
    }
    let whole = |p: &str| Target {
        path: Some(p.to_string()),
        sel: Sel::Whole,
        since,
    };
    if body.is_empty() || exists(body) {
        return whole(body);
    }
    if let Some(h) = body.rfind('#') {
        let (p, frag) = (&body[..h], &body[h + 1..]);
        if !p.is_empty() && !frag.is_empty() {
            if frag.starts_with(['L', 'l'])
                && frag[1..].starts_with(|c: char| c.is_ascii_digit())
                && let Some(sel) = parse_line_spec(frag)
            {
                return Target {
                    path: Some(p.to_string()),
                    sel,
                    since,
                };
            }
            return Target {
                path: Some(p.to_string()),
                sel: Sel::Symbol(frag.to_string()),
                since,
            };
        }
    }
    if let Some((p, spec)) = body.rsplit_once(':') {
        // `file:line:col`, as printed by compilers and linters.
        if let Some((p2, line)) = p.rsplit_once(':')
            && !p2.is_empty()
            && !line.is_empty()
            && line.bytes().all(|b| b.is_ascii_digit())
            && !spec.is_empty()
            && spec.bytes().all(|b| b.is_ascii_digit())
        {
            return Target {
                path: Some(p2.to_string()),
                sel: Sel::Around(line.parse::<usize>().unwrap_or(1).max(1)),
                since,
            };
        }
        if !p.is_empty()
            && let Some(sel) = parse_line_spec(spec)
        {
            return Target {
                path: Some(p.to_string()),
                sel,
                since,
            };
        }
    }
    whole(body)
}

fn is_glob(p: &str) -> bool {
    p.contains(['*', '?', '[', '{'])
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CollapseKind {
    Log,
    JsonArray,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Full,
    Collapsed,
    Skeleton,
    Compact,
    Outline,
}

struct Doc {
    src: Arc<Source>,
    disp: String,
    a: usize,
    b: usize,
    whole: bool,
    title: Option<String>,
    note: Option<String>,
    header_override: Option<String>,
    levels: Vec<Level>,
    level: usize,
    outline: Option<Arc<Outline>>,
    md_links: Option<Vec<(u32, String)>>,
    code_calls: Option<Vec<(u32, String)>>,
    collapse_kind: Option<CollapseKind>,
    collapsed: Option<Option<String>>,
    skeleton: Option<String>,
    compact: Option<String>,
    outline_text: Option<String>,
    head_tail: bool,
    full_mode: bool,
    is_append_diff: bool,
}

struct BigDoc {
    big: Arc<BigFile>,
    header: String,
    disp: String,
    a: u64,
    b: u64,
}

enum Body {
    Text(String),
    Doc(Box<Doc>),
    Big(BigDoc),
}

struct Item {
    body: Body,
    /// 0 = exploratory (degrade first), 1 = requested symbol, 2 = exact.
    tier: u8,
    limit: Option<usize>,
}

#[derive(Default)]
struct Flags {
    skeleton: bool,
    outline: bool,
    collapsed: bool,
    truncated: bool,
    sent: Vec<SentRange>,
}

const HEADER_EST: usize = 90;

impl Doc {
    fn level(&self) -> Level {
        self.levels[self.level]
    }

    fn ensure_md_links(&mut self, e: &Engine) {
        if self.md_links.is_some() {
            return;
        }
        if self.src.lang != Some(LangId::Markdown) {
            self.md_links = Some(Vec::new());
            return;
        }
        let links = self
            .outline
            .as_ref()
            .map(|o| resolve_md_links(&e.ws, &self.src, o))
            .unwrap_or_default();
        self.md_links = Some(links);
    }

    fn ensure_code_calls(&mut self, e: &Engine) {
        if self.code_calls.is_some() {
            return;
        }
        if !crate::flow::is_code_lang(self.src.lang) {
            self.code_calls = Some(Vec::new());
            return;
        }
        let calls = self
            .outline
            .as_ref()
            .map(|o| crate::flow::same_file_call_hints_bounded(&self.src, o, None, Some(&e.limits)))
            .unwrap_or_default();
        self.code_calls = Some(calls);
    }

    fn annotations(&self) -> (&[(u32, String)], render::AnnotationStyle) {
        if self.src.lang == Some(LangId::Markdown) {
            (
                self.md_links.as_deref().unwrap_or(&[]),
                render::AnnotationStyle::Links,
            )
        } else if crate::flow::is_code_lang(self.src.lang) {
            (
                self.code_calls.as_deref().unwrap_or(&[]),
                render::AnnotationStyle::Calls,
            )
        } else {
            (&[], render::AnnotationStyle::Links)
        }
    }

    fn render_view(&mut self, e: &Engine, numbers: bool) {
        match self.level() {
            Level::Skeleton if self.skeleton.is_none() && self.outline.is_some() => {
                if self.src.lang == Some(LangId::Markdown) {
                    self.ensure_md_links(e);
                } else {
                    self.ensure_code_calls(e);
                }
                let (ann, style) = self.annotations();
                if let Some(o) = &self.outline {
                    self.skeleton = Some(render::skeleton_with_annotations(
                        &self.src, o, self.a, self.b, numbers, ann, style,
                    ));
                }
            }
            Level::Compact if self.compact.is_none() && self.outline.is_some() => {
                if self.src.lang == Some(LangId::Markdown) {
                    self.ensure_md_links(e);
                } else {
                    self.ensure_code_calls(e);
                }
                let (ann, style) = self.annotations();
                if let Some(o) = &self.outline {
                    self.compact = Some(render::compact_skeleton_with_annotations(
                        &self.src, o, self.a, self.b, numbers, ann, style,
                    ));
                }
            }
            Level::Outline if self.outline_text.is_none() && self.outline.is_some() => {
                if self.src.lang == Some(LangId::Markdown) {
                    self.ensure_md_links(e);
                } else {
                    self.ensure_code_calls(e);
                }
                let (ann, style) = self.annotations();
                if let Some(o) = &self.outline {
                    self.outline_text = Some(render::outline_text_with_annotations(
                        o, self.a, self.b, None, ann, style,
                    ));
                }
            }
            _ => {}
        }
    }

    fn prepare_collapsed(&mut self, e: &Engine, numbers: bool, target_tokens: usize) {
        if self.collapsed.is_some() {
            return;
        }
        let Some(kind) = self.collapse_kind else {
            self.collapsed = Some(None);
            return;
        };
        let bpt = e.bpt_for(&self.src, numbers);
        let max_bytes = ((target_tokens as f32 * bpt) as usize).saturating_sub(HEADER_EST + 40);
        self.collapsed = Some(collapse_to_budget(
            e,
            kind,
            &self.src,
            &self.disp,
            numbers,
            max_bytes,
            target_tokens,
        ));
    }

    fn cost_bytes(&mut self, e: &Engine, numbers: bool) -> usize {
        self.render_view(e, numbers);
        HEADER_EST
            + match self.level() {
                Level::Full => numbered_bytes(&self.src, self.a, self.b, numbers),
                Level::Collapsed => self
                    .collapsed
                    .as_ref()
                    .and_then(|o| o.as_ref())
                    .map_or(usize::MAX / 4, |s| s.len()),
                Level::Skeleton => self.skeleton.as_ref().map_or(0, |s| s.len()),
                Level::Compact => self.compact.as_ref().map_or(0, |s| s.len()),
                Level::Outline => self.outline_text.as_ref().map_or(0, |s| s.len()),
            }
    }

    fn header(&self) -> String {
        if let Some(h) = &self.header_override {
            return h.clone();
        }
        let src = &self.src;
        let mut h = String::with_capacity(96);
        h.push_str("==> ");
        h.push_str(&self.disp);
        if !self.whole {
            h.push_str(&format!(":{}-{}", self.a + 1, self.b + 1));
        }
        h.push_str(&format!(
            " @{:016x} ({}",
            src.etag(),
            crate::util::plural(src.line_count(), "line")
        ));
        if src.line_count() > 0 && src.data.len() / src.line_count() > 1000 {
            h.push_str(", minified");
        }
        if is_generated_source(src) {
            h.push_str(", generated");
        }
        if src.crlf {
            h.push_str(", CRLF");
        }
        if src.bom {
            h.push_str(", BOM");
        }
        if src.utf16 {
            h.push_str(", UTF-16");
        }
        if src.lossy {
            h.push_str(", invalid UTF-8");
        }
        h.push(')');
        match self.level() {
            Level::Collapsed => h.push_str(" [collapsed]"),
            Level::Skeleton | Level::Compact => h.push_str(" [skeleton]"),
            Level::Outline => h.push_str(" [outline]"),
            Level::Full => {}
        }
        if let Some(t) = &self.title {
            h.push(' ');
            h.push_str(t);
        }
        if let Some(n) = &self.note {
            h.push_str(" (");
            h.push_str(n);
            h.push(')');
        }
        h
    }
}

impl Item {
    fn text(s: String, tier: u8) -> Item {
        Item {
            body: Body::Text(s),
            tier,
            limit: None,
        }
    }

    fn cost(&mut self, e: &Engine, numbers: bool) -> usize {
        match &mut self.body {
            Body::Text(s) => e.estimate(s.as_bytes()),
            Body::Doc(d) => {
                if d.level() == Level::Collapsed
                    && let Some(Some(text)) = &d.collapsed
                {
                    e.estimate(text.as_bytes()) + e.tokens(HEADER_EST)
                } else {
                    let bpt = e.bpt_for(&d.src, numbers);
                    (d.cost_bytes(e, numbers) as f32 / bpt).ceil() as usize
                }
            }
            Body::Big(b) => {
                let span = b.b.saturating_sub(b.a) + 1;
                let avg = (b.big.len / b.big.lines.max(1)).max(1) + 8;
                e.tokens(HEADER_EST + (span.min(1_000_000) * avg).min(64 << 20) as usize)
            }
        }
    }

    /// Short name for summaries.
    fn label(&self) -> String {
        match &self.body {
            Body::Doc(d) if d.whole => d.disp.clone(),
            Body::Doc(d) => format!("{}:{}-{}", d.disp, d.a + 1, d.b + 1),
            Body::Big(b) => b.disp.clone(),
            Body::Text(t) => {
                let first = t.lines().next().unwrap_or("").trim_start_matches("==> ");
                crate::outline::clip(first, 80)
            }
        }
    }

    fn can_degrade(&self) -> bool {
        matches!(&self.body, Body::Doc(d) if d.level + 1 < d.levels.len())
    }

    fn degrade(&mut self, e: &Engine, numbers: bool) {
        if let Body::Doc(d) = &mut self.body {
            let before = d.cost_bytes(e, numbers);
            let prev = d.level;
            d.level += 1;
            if d.level() == Level::Collapsed {
                let ok = d
                    .collapsed
                    .as_ref()
                    .and_then(|o| o.as_ref())
                    .is_some_and(|s| (HEADER_EST + s.len()) * 10 < before * 9);
                if ok {
                    return;
                }
                if d.level + 1 < d.levels.len() {
                    d.level += 1;
                } else {
                    d.level = prev;
                    d.levels.truncate(prev + 1);
                    return;
                }
            }
            while matches!(d.level(), Level::Skeleton | Level::Compact)
                && d.level + 1 < d.levels.len()
            {
                if d.cost_bytes(e, numbers) * 10 >= before * 9 {
                    if let Some(plain) = plain_current_level_text(d, numbers)
                        && (HEADER_EST + plain.len()) * 10 < before * 9
                    {
                        match d.level() {
                            Level::Skeleton => d.skeleton = Some(plain),
                            Level::Compact => d.compact = Some(plain),
                            _ => {}
                        }
                        break;
                    }
                    d.level += 1;
                } else {
                    break;
                }
            }
        }
    }
}

fn ensure_outline(e: &Engine, d: &mut Doc) {
    if d.outline.is_none() {
        d.outline = e.outline(&d.src);
    }
}

fn whole_levels(mode: Mode, has_outline: bool, collapse: Option<CollapseKind>) -> Vec<Level> {
    match (mode, has_outline, collapse) {
        (Mode::Auto, true, Some(_)) => vec![
            Level::Full,
            Level::Collapsed,
            Level::Skeleton,
            Level::Compact,
            Level::Outline,
        ],
        (Mode::Auto, false, Some(_)) => vec![Level::Full, Level::Collapsed],
        (Mode::Auto, true, None) => {
            vec![Level::Full, Level::Skeleton, Level::Compact, Level::Outline]
        }
        (Mode::Skeleton, true, _) => vec![Level::Skeleton, Level::Compact, Level::Outline],
        (Mode::Outline, true, _) => vec![Level::Outline],
        _ => vec![Level::Full],
    }
}

fn is_texty_log(src: &Source) -> bool {
    src.lang.is_none()
}

fn detect_collapse_kind(src: &Source) -> Option<CollapseKind> {
    if is_collapsible_log(src) {
        Some(CollapseKind::Log)
    } else if src.lang == Some(LangId::Json) {
        Some(CollapseKind::JsonArray)
    } else {
        None
    }
}

struct Ctx<'a> {
    e: &'a Engine,
    mode: Mode,
}

impl Ctx<'_> {
    fn doc(&self, src: Arc<Source>, disp: String, a: usize, b: usize, whole: bool) -> Doc {
        Doc {
            head_tail: whole && is_texty_log(&src),
            src,
            disp,
            a,
            b,
            whole,
            title: None,
            note: None,
            header_override: None,
            levels: vec![Level::Full],
            level: 0,
            outline: None,
            md_links: None,
            code_calls: None,
            collapse_kind: None,
            collapsed: None,
            skeleton: None,
            compact: None,
            outline_text: None,
            full_mode: self.mode == Mode::Full,
            is_append_diff: false,
        }
    }

    fn whole_item(&self, src: Arc<Source>, disp: String, note: Option<String>, tier: u8) -> Item {
        let n = src.line_count();
        if n == 0 {
            return Item::text(format!("==> {disp} @{:016x} (empty file)\n", src.etag()), 2);
        }
        let mut d = self.doc(src, disp, 0, n - 1, true);
        d.note = note;
        if self.mode != Mode::Full {
            ensure_outline(self.e, &mut d);
        }
        if self.mode == Mode::Auto {
            d.collapse_kind = detect_collapse_kind(&d.src);
        }
        let has = d.outline.as_ref().is_some_and(|o| !o.is_empty());
        d.levels = whole_levels(self.mode, has, d.collapse_kind);
        if self.mode == Mode::Outline && !has {
            let reason = outline_missing_note(self.e, &d.src, d.outline.is_none());
            d.note = Some(match d.note.take() {
                Some(n) => format!("{n}; {reason}"),
                None => reason.to_string(),
            });
        }
        Item {
            body: Body::Doc(Box::new(d)),
            tier,
            limit: None,
        }
    }

    fn symbol_item(
        &self,
        src: Arc<Source>,
        outline: Arc<Outline>,
        idx: usize,
        disp: String,
        tier: u8,
    ) -> Item {
        let s = &outline.symbols[idx];
        let (a, b) = (
            s.start as usize,
            (s.end as usize).min(src.line_count().saturating_sub(1)),
        );
        let mut d = self.doc(src, disp, a, b, false);
        d.title = Some(outline.qualified_name(idx));
        let nested = outline
            .symbols
            .iter()
            .any(|c| c.start as usize >= a && c.end as usize <= b && c.collapse.is_some());
        d.levels = match self.mode {
            Mode::Full => vec![Level::Full],
            Mode::Skeleton if nested => vec![Level::Skeleton, Level::Compact, Level::Outline],
            Mode::Outline => vec![Level::Outline],
            _ if nested => vec![Level::Full, Level::Skeleton, Level::Compact, Level::Outline],
            _ => vec![Level::Full],
        };
        d.outline = Some(outline);
        Item {
            body: Body::Doc(Box::new(d)),
            tier,
            limit: None,
        }
    }

    fn lines_item(&self, src: Arc<Source>, disp: String, a1: usize, b1: Option<usize>) -> Item {
        let n = src.line_count();
        if a1 > n {
            return Item::text(
                format!(
                    "==> {disp}:{a1}: past the end of the file ({} lines)\n",
                    thousands(n)
                ),
                2,
            );
        }
        let b = b1.unwrap_or(n).min(n);
        let d = self.doc(src, disp, a1 - 1, b - 1, false);
        Item {
            body: Body::Doc(Box::new(d)),
            tier: 2,
            limit: None,
        }
    }

    fn around_item(&self, src: Arc<Source>, disp: String, line1: usize) -> Item {
        let n = src.line_count();
        if line1 > n {
            return self.lines_item(src, disp, line1, None);
        }
        if let Some(o) = self.e.outline(&src) {
            let mut cur = o.innermost_at((line1 - 1) as u32);
            while let Some(i) = cur {
                let s = &o.symbols[i];
                if s.end - s.start <= 400 {
                    return self.symbol_item(src, o.clone(), i, disp, 2);
                }
                cur = s.parent.map(|p| p as usize);
            }
        }
        // No symbol around the line (no grammar, or top-level code): the
        // enclosing block by indentation and closers.
        if let Some(blk) = crate::block::enclosing(|i| src.line(i), n, line1 - 1) {
            let mut item = self.lines_item(src, disp, blk.start + 1, Some(blk.end + 1));
            if let Body::Doc(d) = &mut item.body {
                d.title = Some(blk.title);
            }
            return item;
        }
        let a = line1.saturating_sub(40).max(1);
        let b = (line1 + 40).min(n);
        self.lines_item(src, disp, a, Some(b))
    }

    fn since_item(&self, src: Arc<Source>, disp: String, old: u64, sel: &Sel) -> Vec<Item> {
        let e = self.e;
        let new = src.etag();
        let n = src.line_count();
        if new == old {
            e.remember(&src);
            return vec![Item::text(
                format!(
                    "==> {disp} @{new:016x} unchanged ({} lines)\n",
                    thousands(n)
                ),
                2,
            )];
        }
        let Some(prev) = e.snapshot(old) else {
            return self.select(
                src,
                disp,
                sel,
                Some(format!("no snapshot of @{old:016x}; full content")),
            );
        };
        if src.data.len() > prev.data.len() && src.data.starts_with(&prev.data) {
            if let Some(item) = cosmetic_append_item(e, &prev, &src, &disp, old, new) {
                return vec![item];
            }
            let first = if prev.ends_with_newline() {
                prev.line_count()
            } else {
                prev.line_count().saturating_sub(1)
            };
            let first = first.min(n.saturating_sub(1));
            let added = n - first;
            let mut d = self.doc(src, disp.clone(), first, n - 1, false);
            d.header_override = Some(format!(
                "==> {disp} @{new:016x} (was @{old:016x}): +{} appended, now {} lines",
                crate::util::plural(added, "line"),
                thousands(n)
            ));
            d.head_tail = true;
            d.is_append_diff = true;
            return vec![Item {
                body: Body::Doc(Box::new(d)),
                tier: 2,
                limit: None,
            }];
        }
        let diff = crate::diff::unified(&prev.data, &src.data, 2);
        let full_cost = numbered_bytes(&src, 0, n.saturating_sub(1), true);
        let (old_o, old_t) = diff_outline_and_tree(e, &prev);
        let (new_o, new_t) = diff_outline_and_tree(e, &src);
        let changes = match (&old_o, &new_o) {
            (Some(a), Some(b)) => {
                let old_v = crate::diff::DiffVersion::new(&prev, a, old_t.as_ref());
                let new_v = crate::diff::DiffVersion::new(&src, b, new_t.as_ref());
                if crate::diff::is_cosmetic_only(&old_v, &new_v) {
                    e.remember(&src);
                    return vec![cosmetic_summary_item(&disp, new, old, &diff)];
                }
                crate::diff::symbol_changes(&old_v, &new_v, &diff)
            }
            _ => Vec::new(),
        };
        let summary_only = self.mode == Mode::Outline && !changes.is_empty();
        if summary_only || diff.len_estimate() * 10 < full_cost * 7 {
            e.remember(&src);
            let mut t = format!(
                "==> {disp} @{new:016x} (was @{old:016x}): {} hunk{}, +{} -{}, now {} lines\n",
                diff.hunks,
                if diff.hunks == 1 { "" } else { "s" },
                diff.added,
                diff.removed,
                thousands(n)
            );
            t.push_str(&crate::diff::render_changes(&changes, 16));
            if summary_only {
                t.push_str("(hunks omitted for mode=outline; read path#Name for a body)\n");
            } else {
                t.push_str(&diff.render(|g| {
                    crate::diff::hunk_label(
                        g,
                        old_o.as_deref().map(|o| (o, prev.as_ref())),
                        new_o.as_deref().map(|o| (o, src.as_ref())),
                    )
                }));
            }
            return vec![Item::text(t, 2)];
        }
        let mut note = format!(
            "changed since @{old:016x}: +{} -{}; full file is smaller than the diff",
            diff.added, diff.removed
        );
        if !changes.is_empty() {
            let names: Vec<&str> = changes.iter().take(12).map(|c| c.name.as_str()).collect();
            note.push_str(&format!("; changed symbols: {}", names.join(", ")));
            if changes.len() > 12 {
                note.push_str(&format!(" (+{} more)", changes.len() - 12));
            }
        }
        self.select(src, disp, sel, Some(note))
    }

    /// Items for a selector on a loaded text file.
    fn select(&self, src: Arc<Source>, disp: String, sel: &Sel, note: Option<String>) -> Vec<Item> {
        let mut items = self.select_inner(src, disp, sel, note.clone());
        if let Some(n) = note {
            for it in &mut items {
                if let Body::Doc(d) = &mut it.body
                    && d.note.is_none()
                {
                    d.note = Some(n.clone());
                }
            }
        }
        items
    }

    fn select_inner(
        &self,
        src: Arc<Source>,
        disp: String,
        sel: &Sel,
        note: Option<String>,
    ) -> Vec<Item> {
        match sel {
            Sel::Whole => vec![self.whole_item(src, disp, note, 0)],
            Sel::Lines(a, b) => vec![self.lines_item(src, disp, *a, *b)],
            Sel::Around(l) => vec![self.around_item(src, disp, *l)],
            Sel::Symbol(name) => {
                let Some(o) = self.e.outline(&src) else {
                    return vec![Item::text(no_symbol_index_msg(self.e, &src, &disp), 2)];
                };
                let hits = o.find(name);
                if hits.is_empty() {
                    let sugg = o.suggest(name, 6);
                    let mut t = format!("==> {disp}: no symbol `{name}`");
                    if !sugg.is_empty() {
                        t.push_str(&format!(". Closest: {}", sugg.join(", ")));
                    }
                    t.push_str(&format!(". Outline: read `{disp}` with mode=outline\n"));
                    return vec![Item::text(t, 2)];
                }
                let mut items: Vec<Item> = hits
                    .iter()
                    .take(8)
                    .map(|&i| self.symbol_item(src.clone(), o.clone(), i, disp.clone(), 1))
                    .collect();
                if hits.len() > 8 {
                    let rest: Vec<String> = hits[8..]
                        .iter()
                        .map(|&i| format!("{}:{}", disp, o.symbols[i].start + 1))
                        .collect();
                    items.push(Item::text(
                        format!("… {} more matches: {}\n", rest.len(), rest.join(", ")),
                        2,
                    ));
                }
                items
            }
        }
    }

    fn big_items(
        &self,
        big: Arc<BigFile>,
        disp: String,
        sel: &Sel,
        since: Option<u64>,
    ) -> Vec<Item> {
        let e = self.e;
        let etag = big.etag();
        if big.binary {
            return vec![Item::text(
                format!("==> {disp} ({}, binary)\n", human_bytes(big.len)),
                2,
            )];
        }
        let lines = big.lines;
        let base = format!(
            "==> {disp} @{etag:016x} ({} lines, {}, streamed)",
            thousands(lines as usize),
            human_bytes(big.len)
        );
        let (a, b, header) = match (since, sel) {
            (Some(old), _) if old == etag => {
                return vec![Item::text(
                    format!(
                        "==> {disp} @{etag:016x} unchanged ({} lines)\n",
                        thousands(lines as usize)
                    ),
                    2,
                )];
            }
            (Some(old), _) => match e.big_snapshot(old).or_else(|| {
                // The previous version may have been small enough to load.
                e.snapshot(old)
                    .filter(|p| !p.bom && !p.utf16)
                    .map(|p| crate::engine::BigSnap {
                        len: p.data.len() as u64,
                        hash: p.hash,
                        lines: p.line_count() as u64,
                        ends_nl: p.ends_with_newline(),
                    })
            }) {
                Some(snap)
                    if big.len > snap.len
                        && big
                            .prefix_hash_matches(snap.len, snap.hash)
                            .unwrap_or(false) =>
                {
                    let first = if snap.ends_nl {
                        snap.lines
                    } else {
                        snap.lines.saturating_sub(1)
                    };
                    (
                        first,
                        lines.saturating_sub(1),
                        format!(
                            "==> {disp} @{etag:016x} (was @{old:016x}): +{} lines appended, now {} lines",
                            thousands((lines - first) as usize),
                            thousands(lines as usize)
                        ),
                    )
                }
                _ => (
                    0,
                    lines.saturating_sub(1),
                    format!("{base} (changed; not append-only)"),
                ),
            },
            (None, Sel::Lines(a, _) | Sel::Around(a)) if *a as u64 > lines => {
                return vec![Item::text(
                    format!(
                        "==> {disp}:{a}: past the end of the file ({} lines)\n",
                        thousands(lines as usize)
                    ),
                    2,
                )];
            }
            (None, Sel::Symbol(name)) => (
                0,
                lines.saturating_sub(1),
                format!(
                    "{base} (symbols are not indexed in streamed files; `#{name}` ignored — use search)"
                ),
            ),
            (None, Sel::Lines(a, b)) => {
                let a = (*a as u64).saturating_sub(1);
                let b = b
                    .map(|b| (b as u64).saturating_sub(1))
                    .unwrap_or(lines.saturating_sub(1))
                    .min(lines.saturating_sub(1))
                    .max(a);
                (
                    a,
                    b,
                    format!(
                        "==> {disp}:{}-{} @{etag:016x} ({} lines, streamed)",
                        a + 1,
                        b + 1,
                        thousands(lines as usize)
                    ),
                )
            }
            (None, Sel::Around(l)) => {
                let l = *l as u64;
                let a = l.saturating_sub(40).max(1) - 1;
                let b = (l + 40).min(lines).saturating_sub(1);
                (
                    a,
                    b,
                    format!(
                        "==> {disp}:{}-{} @{etag:016x} ({} lines, streamed)",
                        a + 1,
                        b + 1,
                        thousands(lines as usize)
                    ),
                )
            }
            (None, _) => (0, lines.saturating_sub(1), base),
        };
        e.remember_big(&big);
        vec![Item {
            body: Body::Big(BigDoc {
                big,
                header,
                disp,
                a,
                b,
            }),
            tier: 2,
            limit: None,
        }]
    }

    fn file_items(
        &self,
        path: &Path,
        disp: String,
        sel: &Sel,
        since: Option<u64>,
        note: Option<String>,
    ) -> Vec<Item> {
        match self.e.load(path) {
            Ok(Loaded::Text(src)) => {
                if src.binary {
                    return vec![Item::text(
                        format!(
                            "==> {disp} ({}, {}) binary, not shown\n",
                            human_bytes(src.stamp.len),
                            describe_binary(&src.data)
                        ),
                        2,
                    )];
                }
                match since {
                    Some(old) => self.since_item(src, disp, old, sel),
                    None => self.select(src, disp, sel, note),
                }
            }
            Ok(Loaded::Big(big)) => self.big_items(big, disp, sel, since),
            Err(err) => vec![Item::text(format!("==> {disp}: {}\n", io_message(&err)), 2)],
        }
    }
}

fn io_message(err: &std::io::Error) -> String {
    match err.raw_os_error() {
        Some(libc::EDEADLK) => {
            "iCloud placeholder (not downloaded); open it in Finder to download".to_string()
        }
        Some(libc::EACCES) | Some(libc::EPERM) => {
            "permission denied (macOS privacy protection may require Full Disk Access)".to_string()
        }
        _ => err.to_string(),
    }
}

fn resolve_or_suggest(e: &Engine, raw: &str) -> Result<(PathBuf, Option<String>), String> {
    match e.ws.resolve(raw) {
        Ok(p) => Ok((p, None)),
        Err(PathError::NoBase(msg)) => Err(format!("==> {raw}: {msg}\n")),
        Err(PathError::Outside(_)) if e.ws.rootless() && e.ws.base().is_none() => {
            Err(format!("==> {raw}: {}\n", e.ws.no_base()))
        }
        Err(PathError::Outside(p)) => Err(format!(
            "==> {raw}: outside the workspace ({}); {}\n",
            p.display(),
            crate::workspace::FENCE_HINT
        )),
        Err(PathError::NotFound(p)) => {
            let files = e.file_list();
            let wanted = e.ws.display(&p);
            let sugg = workspace::suggest(&wanted, &files, 4);
            let wname = wanted
                .rsplit('/')
                .next()
                .unwrap_or(&wanted)
                .to_ascii_lowercase();
            let same: Vec<&String> = sugg
                .iter()
                .filter(|s| {
                    s.rsplit('/')
                        .next()
                        .unwrap_or(s)
                        .eq_ignore_ascii_case(&wname)
                })
                .collect();
            let unique = same.len() == 1
                && files
                    .iter()
                    .filter(|f| {
                        f.rsplit('/')
                            .next()
                            .unwrap_or(f)
                            .eq_ignore_ascii_case(&wname)
                    })
                    .count()
                    == 1;
            let clean = Workspace::clean(raw);
            let relative =
                !clean.starts_with('/') && !clean.starts_with('~') && !clean.contains("..");
            if unique && relative && wname.contains('.') {
                let p = e.ws.primary().join(same[0]);
                return Ok((p, Some(format!("resolved from {raw}"))));
            }
            let mut t = format!("==> {raw}: not found");
            if !sugg.is_empty() {
                t.push_str(&format!(". Did you mean: {}", sugg.join(", ")));
            }
            t.push('\n');
            Err(t)
        }
    }
}

/// Expand a glob relative to the primary root (or an absolute base).
fn expand_glob(e: &Engine, pat: &str) -> Result<(Vec<PathBuf>, usize), String> {
    if e.ws.needs_base(pat) {
        return Err(format!("==> {pat}: {}\n", e.ws.no_base()));
    }
    let full = e.ws.join(pat);
    let s = full.to_string_lossy().into_owned();
    let mut base = PathBuf::new();
    let mut rest = Vec::new();
    let mut in_glob = false;
    for comp in s.split('/') {
        if !in_glob && !is_glob(comp) {
            base.push(if comp.is_empty() { "/" } else { comp });
        } else {
            in_glob = true;
            rest.push(comp);
        }
    }
    let base = base
        .canonicalize()
        .map_err(|_| format!("==> {pat}: no such directory {}\n", base.display()))?;
    if !e.ws.allowed(&base) {
        return Err(format!(
            "==> {pat}: outside the workspace; {}\n",
            crate::workspace::FENCE_HINT
        ));
    }
    let glob = format!("/{}", rest.join("/"));
    let opts = WalkOpts {
        globs: vec![glob],
        ..e.walk_opts()
    };
    let (files, _) =
        walk::list_files(&base, &opts, 5000).map_err(|err| format!("==> {pat}: {err}\n"))?;
    let total = files.len();
    Ok((files.into_iter().map(|f| f.path).collect(), total))
}

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(not(unix))]
type FileId = PathBuf;

fn file_id(path: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        std::fs::canonicalize(path).ok()
    }
}

const MAX_TARGETS: usize = 100;
const MAX_TOTAL_FILES: usize = 200;
const MAX_SYMBOL_LOOKUPS: usize = 16;

enum Resolved {
    Files {
        files: Vec<PathBuf>,
        note: Option<String>,
        many: bool,
        is_glob: bool,
    },
    Dir(PathBuf),
    Symbol(String),
    Error(String),
}

pub fn read(e: &Engine, req: &ReadRequest) -> String {
    let mut out = read_request(e, req);
    e.note_incomplete(&mut out);
    out
}

fn read_request(e: &Engine, req: &ReadRequest) -> String {
    let (budget, numbers) = (e.budget(req.budget), req.numbers);
    let ctx = Ctx { e, mode: req.mode };
    if req.targets.is_empty() {
        return "No targets. Pass e.g. [\"src/main.rs\", \"src/lib.rs#Parser\", \"README.md:1-40\"].\n".to_string();
    }
    let parsed = match prepare_targets(e, &req.targets) {
        Ok(p) => p,
        Err(msg) => return msg,
    };
    let mut resolved: Vec<Resolved> = parsed
        .par_iter()
        .map(|t| match &t.path {
            None => match &t.sel {
                Sel::Symbol(s) => Resolved::Symbol(s.clone()),
                _ => Resolved::Error("bad target\n".into()),
            },
            Some(p) if is_glob(p) && !e.ws.join(p).exists() => match expand_glob(e, p) {
                Ok((files, total)) if !files.is_empty() => Resolved::Files {
                    files,
                    note: None,
                    many: total > 1,
                    is_glob: true,
                },
                Ok(_) => Resolved::Error(format!("==> {p}: no files match\n")),
                Err(msg) => Resolved::Error(msg),
            },
            Some(p) => match resolve_or_suggest(e, p) {
                Ok((path, _)) if path.is_dir() => Resolved::Dir(path),
                Ok((path, note)) => Resolved::Files {
                    files: vec![path],
                    note,
                    many: false,
                    is_glob: false,
                },
                Err(msg) => Resolved::Error(msg),
            },
        })
        .collect();
    let capped_files = dedup_and_cap_files(&mut resolved, &parsed);
    let target_count = resolved
        .iter()
        .filter(|r| !matches!(r, Resolved::Files { files, .. } if files.is_empty()))
        .count();
    let per_target = budget / target_count.max(1);
    let warm: Vec<(&PathBuf, bool)> = resolved
        .iter()
        .zip(&parsed)
        .filter_map(|(r, t)| match r {
            Resolved::Files { files, .. } => Some(files.iter().map(move |p| {
                (
                    p,
                    !matches!(t.sel, Sel::Whole | Sel::Lines(..)) || files.len() > 1,
                )
            })),
            _ => None,
        })
        .flatten()
        .collect();
    warm.par_iter().for_each(|(p, force_outline)| {
        if let Ok(Loaded::Text(s)) = e.load(p)
            && (*force_outline || e.tokens(s.data.len()) > per_target)
            && req.mode != Mode::Full
        {
            let _ = e.outline(&s);
        }
    });

    let mut items: Vec<Item> = Vec::new();
    for (t, r) in parsed.iter().zip(resolved) {
        match r {
            Resolved::Error(msg) => items.push(Item::text(msg, 2)),
            Resolved::Dir(path) => {
                let text = crate::map::tree(e, &path, per_target.max(400), false, &[], Some(2));
                items.push(Item::text(text, 2));
            }
            Resolved::Symbol(name) => items.extend(workspace_symbol(&ctx, &name)),
            Resolved::Files {
                files, note, many, ..
            } => {
                for p in &files {
                    let disp = e.ws.display(p);
                    let mut its = ctx.file_items(p, disp, &t.sel, t.since, note.clone());
                    if many {
                        for it in &mut its {
                            it.tier = 0;
                        }
                    }
                    items.extend(its);
                }
            }
        }
    }
    if capped_files > 0 {
        items.push(Item::text(
            format!(
                "… {} more files match (at most {MAX_TOTAL_FILES} files per read; narrow the globs or split the batch)\n",
                thousands(capped_files)
            ),
            2,
        ));
    }
    fit(e, &mut items, budget, numbers);
    let item_costs: Vec<usize> = items
        .iter_mut()
        .map(|it| item_token_estimate(e, it, numbers))
        .collect();
    let omitted_labels: Vec<String> = items
        .iter()
        .filter(|it| it.limit == Some(0))
        .map(Item::label)
        .collect();
    let omitted_line = format_omitted_line(&omitted_labels);
    let omitted_tokens = omitted_line
        .as_ref()
        .map_or(0, |s| e.estimate(s.as_bytes()));
    let plan = ReadRenderPlan {
        item_costs: &item_costs,
        omitted_line: omitted_line.as_deref(),
        omitted_tokens,
        has_omitted: !omitted_labels.is_empty(),
        budget,
        numbers,
    };
    let (mut out, mut flags) = render_read_items(e, &mut items, &plan);
    let limit = crate::engine::budget_limit(budget) as f32;
    if crate::tokens::estimate(out.as_bytes()) * e.token_scale() > limit {
        let mut dropped_any = false;
        for it in &mut items {
            if it.limit != Some(0)
                && let Body::Doc(d) = &mut it.body
                && drop_current_level_code_hints(d, numbers)
            {
                dropped_any = true;
            }
        }
        if dropped_any {
            let item_costs: Vec<usize> = items
                .iter_mut()
                .map(|it| item_token_estimate(e, it, numbers))
                .collect();
            let plan = ReadRenderPlan {
                item_costs: &item_costs,
                ..plan
            };
            (out, flags) = render_read_items(e, &mut items, &plan);
        }
    }
    finish_read_dedup(e, &mut out, budget, &flags.sent);
    out
}

fn workspace_symbol(ctx: &Ctx<'_>, name: &str) -> Vec<Item> {
    let e = ctx.e;
    // A path-less symbol is looked up in the tree the base belongs to.
    let root = match e.ws.require_base() {
        Ok(base) => e.ws.lookup_root(&base),
        Err(msg) => return vec![Item::text(format!("==> #{name}: {msg}\n"), 2)],
    };
    let (hits, total, hint) = crate::search::find_definitions_with_hints(e, &root, name, 12);
    if hits.is_empty() && e.limits.stopped().is_some() {
        // Not "no definition": the lookup did not see every file.
        return vec![Item::text(
            format!(
                "==> #{name}: not defined in the files examined in {} before discovery stopped (try path#{name})\n",
                e.ws.display(&root)
            ),
            2,
        )];
    }
    if hits.is_empty() {
        let root_disp = e.ws.display(&root);
        let msg = match hint {
            Some(h) => format!("==> #{name}: no definition found in {root_disp}; {h}\n"),
            None => format!("==> #{name}: no definition found in {root_disp} (try search)\n"),
        };
        return vec![Item::text(msg, 2)];
    }
    let shown = 5.min(hits.len());
    let mut items: Vec<Item> = hits[..shown]
        .iter()
        .map(|(src, o, i)| ctx.symbol_item(src.clone(), o.clone(), *i, e.ws.display(&src.path), 1))
        .collect();
    if hits.len() > shown || total > hits.len() {
        let rest: Vec<String> = hits[shown..]
            .iter()
            .map(|(src, o, i)| {
                format!(
                    "{}:{} {}",
                    e.ws.display(&src.path),
                    o.symbols[*i].start + 1,
                    o.qualified_name(*i)
                )
            })
            .collect();
        let more = total.saturating_sub(shown);
        items.push(Item::text(
            format!(
                "… {more} more definitions of `{name}`: {}\n",
                rest.join(", ")
            ),
            2,
        ));
    }
    items
}

fn fit(e: &Engine, items: &mut [Item], budget: usize, numbers: bool) {
    for _ in 0..items.len() * 5 + 5 {
        let costs: Vec<usize> = items.iter_mut().map(|it| it.cost(e, numbers)).collect();
        let total: usize = costs.iter().sum();
        if total <= budget {
            return;
        }
        if try_drop_hints_across_items(e, items, &costs, total, budget, numbers) {
            return;
        }
        let pick = (0..items.len())
            .filter(|&i| items[i].can_degrade())
            .max_by_key(|&i| (Reverse(items[i].tier), costs[i]));
        match pick {
            Some(i) => {
                let item_count = items.len().max(1);
                if let Body::Doc(d) = &mut items[i].body {
                    let next = d.levels.get(d.level + 1).copied();
                    if matches!(next, Some(Level::Collapsed)) {
                        let others = total.saturating_sub(costs[i]);
                        let fair = budget / item_count;
                        let avail = budget.saturating_sub(others.min(budget.saturating_sub(fair)));
                        let target_tokens = avail.saturating_sub(110).max(avail * 3 / 4);
                        d.prepare_collapsed(e, numbers, target_tokens);
                    } else {
                        ensure_outline(e, d);
                        if d.outline.as_ref().is_none_or(|o| o.is_empty()) {
                            d.levels.truncate(d.level + 1);
                            continue;
                        }
                    }
                }
                items[i].degrade(e, numbers)
            }
            None => break,
        }
    }
    let mut costs: Vec<usize> = items.iter_mut().map(|it| it.cost(e, numbers)).collect();
    if costs.iter().sum::<usize>() > budget {
        let mut total: usize = costs.iter().sum();
        for (i, it) in items.iter_mut().enumerate() {
            if total <= budget {
                break;
            }
            if let Body::Doc(d) = &mut it.body
                && drop_current_level_code_hints(d, numbers)
            {
                let new_cost = it.cost(e, numbers);
                total = total.saturating_sub(costs[i]).saturating_add(new_cost);
                costs[i] = new_cost;
            }
        }
    }
    if costs.iter().sum::<usize>() <= budget {
        return;
    }
    const MIN_ITEM: usize = 80;
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| (Reverse(items[i].tier), costs[i]));
    let mut remaining = budget.saturating_sub(60);
    let mut start = 0;
    while start < order.len() {
        let tier = items[order[start]].tier;
        let mut end = start + 1;
        while end < order.len() && items[order[end]].tier == tier {
            end += 1;
        }
        let mut left = end - start;
        let mut any_omitted = false;
        for &i in &order[start..end] {
            let share = remaining / left.max(1);
            let alloc = if costs[i] <= share {
                costs[i]
            } else if share >= MIN_ITEM {
                share
            } else {
                any_omitted = true;
                0
            };
            if alloc < costs[i] {
                items[i].limit = Some(alloc);
            }
            remaining = remaining.saturating_sub(alloc);
            left -= 1;
        }
        if any_omitted {
            remaining = 0;
        }
        start = end;
    }
}

fn prepare_targets(e: &Engine, targets: &[String]) -> Result<Vec<Target>, String> {
    let mut seen_raw = HashSet::with_capacity(targets.len().min(MAX_TARGETS + 1));
    let raw: Vec<&str> = targets
        .iter()
        .map(String::as_str)
        .filter(|t| seen_raw.insert(*t))
        .collect();
    if raw.len() > MAX_TARGETS {
        return Err(format!(
            "{} targets in one read; at most {MAX_TARGETS} (split the batch)\n",
            raw.len()
        ));
    }
    let exists = |s: &str| e.ws.join(s).exists();
    let parsed: Vec<Target> = raw.iter().map(|t| parse_target(t, &exists)).collect();
    let symbol_lookups = parsed
        .iter()
        .filter(|t| t.path.is_none() && matches!(t.sel, Sel::Symbol(_)))
        .count();
    if symbol_lookups > MAX_SYMBOL_LOOKUPS {
        return Err(format!(
            "{symbol_lookups} workspace-wide #Symbol lookups in one read; at most {MAX_SYMBOL_LOOKUPS} (split the batch or pass path#Symbol)\n"
        ));
    }
    Ok(parsed)
}

fn keep_unseen_or_unstatable(
    seen: &mut HashSet<(FileId, Sel, Option<u64>)>,
    path: &Path,
    target: &Target,
) -> bool {
    file_id(path).is_none_or(|id| seen.insert((id, target.sel.clone(), target.since)))
}

fn dedup_and_cap_files(resolved: &mut [Resolved], parsed: &[Target]) -> usize {
    let explicit_count = resolved
        .iter()
        .filter(|r| matches!(r, Resolved::Files { is_glob: false, .. }))
        .count();
    let mut glob_room = MAX_TOTAL_FILES.saturating_sub(explicit_count);
    let mut seen = HashSet::new();
    let mut capped_files = 0usize;
    for (r, t) in resolved.iter_mut().zip(parsed) {
        if let Resolved::Files { files, is_glob, .. } = r {
            if *is_glob {
                let mut kept = Vec::new();
                for (idx, path) in files.iter().enumerate() {
                    if kept.len() >= glob_room {
                        capped_files += files.len() - idx;
                        break;
                    }
                    if keep_unseen_or_unstatable(&mut seen, path, t) {
                        kept.push(path.clone());
                    }
                }
                glob_room -= kept.len();
                *files = kept;
            } else {
                files.retain(|path| keep_unseen_or_unstatable(&mut seen, path, t));
            }
        }
    }
    capped_files
}

fn plain_current_level_text(d: &Doc, numbers: bool) -> Option<String> {
    if d.code_calls.as_ref().is_none_or(|c| c.is_empty()) {
        return None;
    }
    let o = d.outline.as_ref()?;
    let (plain, cur_len) = match d.level() {
        Level::Skeleton => (
            render::skeleton(&d.src, o, d.a, d.b, numbers),
            d.skeleton.as_ref().map_or(0, String::len),
        ),
        Level::Compact => (
            render::compact_skeleton(&d.src, o, d.a, d.b, numbers),
            d.compact.as_ref().map_or(0, String::len),
        ),
        Level::Outline => (
            render::outline_text(o, d.a, d.b, None),
            d.outline_text.as_ref().map_or(0, String::len),
        ),
        _ => return None,
    };
    (plain.len() < cur_len).then_some(plain)
}

fn try_drop_hints_across_items(
    e: &Engine,
    items: &mut [Item],
    costs: &[usize],
    total: usize,
    budget: usize,
    numbers: bool,
) -> bool {
    let mut cands: Vec<(usize, String, usize)> = Vec::new();
    let mut total_saved = 0usize;
    for (idx, it) in items.iter().enumerate() {
        let Body::Doc(d) = &it.body else {
            continue;
        };
        let Some(plain) = plain_current_level_text(d, numbers) else {
            continue;
        };
        let bpt = e.bpt_for(&d.src, numbers);
        let plain_tokens = ((HEADER_EST + plain.len()) as f32 / bpt).ceil() as usize;
        let saved = costs[idx].saturating_sub(plain_tokens);
        if saved > 0 {
            total_saved = total_saved.saturating_add(saved);
            cands.push((idx, plain, saved));
        }
    }
    if total.saturating_sub(total_saved) > budget {
        return false;
    }
    cands.sort_by_key(|(idx, _, saved)| (items[*idx].tier, Reverse(*saved)));
    let mut cur_total = total;
    for (idx, plain, saved) in cands {
        if cur_total <= budget {
            break;
        }
        if let Body::Doc(d) = &mut items[idx].body {
            match d.level() {
                Level::Skeleton => d.skeleton = Some(plain),
                Level::Compact => d.compact = Some(plain),
                Level::Outline => d.outline_text = Some(plain),
                _ => {}
            }
            d.code_calls = Some(Vec::new());
            cur_total = cur_total.saturating_sub(saved);
        }
    }
    true
}

fn drop_current_level_code_hints(d: &mut Doc, numbers: bool) -> bool {
    let Some(plain) = plain_current_level_text(d, numbers) else {
        return false;
    };
    match d.level() {
        Level::Skeleton => d.skeleton = Some(plain),
        Level::Compact => d.compact = Some(plain),
        Level::Outline => d.outline_text = Some(plain),
        _ => return false,
    }
    d.code_calls = Some(Vec::new());
    true
}

fn item_token_estimate(e: &Engine, it: &mut Item, numbers: bool) -> usize {
    if it.limit == Some(0) {
        return 0;
    }
    let mut cost = it.cost(e, numbers);
    if let Body::Doc(d) = &it.body
        && d.level() == Level::Full
        && d.src.data.len() < 256
    {
        let exact = e.estimate(&d.src.data)
            + (d.b.saturating_sub(d.a) + 1) * usize::from(numbers) * 2
            + e.tokens(HEADER_EST);
        cost = cost.max(exact);
    }
    match it.limit {
        Some(l) => cost.min(l),
        None => cost,
    }
}

fn format_omitted_line(omitted: &[String]) -> Option<String> {
    if omitted.is_empty() {
        return None;
    }
    let mut names = String::new();
    for (i, n) in omitted.iter().enumerate() {
        if names.len() > 1200 {
            names.push_str(&format!(", … {} more", omitted.len() - i));
            break;
        }
        if i > 0 {
            names.push_str(", ");
        }
        names.push_str(n);
    }
    Some(format!(
        "⋯ {} omitted to fit the budget (read them in another call): {names}\n",
        crate::util::plural(omitted.len(), "target")
    ))
}

fn pending_flags(rest: &[Item], has_omitted: bool) -> Flags {
    let mut f = Flags {
        truncated: has_omitted,
        ..Flags::default()
    };
    for it in rest {
        if it.limit == Some(0) {
            continue;
        }
        if it.limit.is_some() {
            f.truncated = true;
        }
        if let Body::Doc(d) = &it.body {
            match d.level() {
                Level::Collapsed => f.collapsed = true,
                Level::Skeleton | Level::Compact => f.skeleton = true,
                Level::Outline => f.outline = true,
                Level::Full => {}
            }
        }
    }
    f
}

fn footer_reserve_tokens(cur: &Flags, future: &Flags, omitted_tokens: usize) -> usize {
    let collapsed = cur.collapsed || future.collapsed;
    let skeleton = cur.skeleton || future.skeleton;
    let outline = cur.outline || future.outline;
    let truncated = cur.truncated || future.truncated;
    let mut reserve = omitted_tokens;
    if collapsed {
        reserve += 20;
    }
    if skeleton {
        reserve += 30;
    }
    if outline {
        reserve += 30;
    }
    if truncated {
        reserve += 30;
    }
    if collapsed || skeleton || outline || truncated {
        reserve = reserve.max(45 + omitted_tokens);
    }
    reserve
}

struct RenderBudget {
    budget_tokens: usize,
    budget_bytes: usize,
    remaining_tokens: usize,
    future_flags: Flags,
    omitted_tokens: usize,
}

struct SentRange {
    src: Arc<Source>,
    start: u32,
    end: u32,
    end_byte: usize,
}

struct ReadRenderPlan<'a> {
    item_costs: &'a [usize],
    omitted_line: Option<&'a str>,
    omitted_tokens: usize,
    has_omitted: bool,
    budget: usize,
    numbers: bool,
}

fn render_read_items(e: &Engine, items: &mut [Item], plan: &ReadRenderPlan<'_>) -> (String, Flags) {
    let mut remaining_tokens: usize = plan.item_costs.iter().sum();
    let mut out = String::new();
    let mut flags = Flags::default();
    let budget_bytes = e.bytes_for(plan.budget);
    for i in 0..items.len() {
        remaining_tokens = remaining_tokens.saturating_sub(plan.item_costs[i]);
        if items[i].limit == Some(0) {
            continue;
        }
        let future_flags = pending_flags(&items[i + 1..], plan.has_omitted);
        let rb = RenderBudget {
            budget_tokens: plan.budget,
            budget_bytes,
            remaining_tokens,
            future_flags,
            omitted_tokens: plan.omitted_tokens,
        };
        render_item(e, &mut items[i], plan.numbers, &rb, &mut out, &mut flags);
    }
    if let Some(line) = plan.omitted_line {
        flags.truncated = true;
        out.push_str(line);
    }
    if flags.collapsed {
        out.push_str(
            "[collapsed]: signal-preserving summary; elided ranges show exact read targets.\n",
        );
    }
    if flags.skeleton {
        out.push_str("[skeleton]: bodies collapsed; each `A-B ⋯` line marks elided lines. Expand with path#Name or path:A-B.\n");
    }
    if flags.outline {
        out.push_str("[outline]: `A-B signature` per symbol; (+N members) = nested symbols not listed. Read path#Name or path:A-B.\n");
    }
    if flags.truncated {
        out.push_str(&format!(
            "Output cut to fit budget={}; use the continuation targets above, narrower targets, or a larger budget.\n",
            plan.budget
        ));
    }
    (out, flags)
}

fn finish_read_dedup(e: &Engine, out: &mut String, budget: usize, sent: &[SentRange]) {
    let (_, kept_bytes) = e.enforce_budget_kept(out, budget);
    if sent.is_empty() {
        return;
    }
    for s in sent {
        if s.end_byte <= kept_bytes {
            e.record_sent_range(&s.src, s.start, s.end);
        }
    }
}

fn render_item(
    e: &Engine,
    it: &mut Item,
    numbers: bool,
    rb: &RenderBudget,
    out: &mut String,
    flags: &mut Flags,
) {
    // Each item converts tokens to bytes at its own density.
    let bpt = match &it.body {
        Body::Doc(d) => e.bpt_for(&d.src, numbers),
        _ => e.bytes_for(1000) as f32 / 1000.0,
    };
    let limit_bytes = it.limit.map(|l| (l as f32 * bpt) as usize);
    let budget_bytes = match &it.body {
        Body::Doc(_) => {
            ((rb.budget_bytes as f32 / (e.bytes_for(1000) as f32 / 1000.0)) * bpt) as usize
        }
        _ => rb.budget_bytes,
    };
    match &mut it.body {
        Body::Text(s) => match limit_bytes {
            Some(max) => {
                let (cut, was_cut) = render::cut_lines(s, max.saturating_sub(40));
                out.push_str(cut);
                if was_cut {
                    out.push_str("⋯ truncated\n");
                    flags.truncated = true;
                }
            }
            None => out.push_str(s),
        },
        Body::Doc(d) => {
            d.render_view(e, numbers);
            e.remember(&d.src);
            let cut_min_row = match d.level() {
                Level::Collapsed => {
                    let est_header_len = d.header().len();
                    let max = limit_bytes.map(|m| m.saturating_sub(est_header_len + 90));
                    let rendered = match (max, d.collapsed.as_ref().and_then(|o| o.as_deref())) {
                        (Some(m), Some(s)) if s.len() <= m => Some(s.to_string()),
                        (Some(m), _) => d.collapse_kind.and_then(|k| {
                            let tok_cap = it.limit.unwrap_or(0);
                            collapse_to_budget(e, k, &d.src, &d.disp, numbers, m, tok_cap)
                        }),
                        (None, Some(s)) => Some(s.to_string()),
                        (None, None) => None,
                    };
                    if let Some(text) = rendered {
                        let header = d.header();
                        out.push_str(&header);
                        out.push('\n');
                        flags.collapsed = true;
                        out.push_str(&text);
                        None
                    } else {
                        d.level = 0;
                        let header = d.header();
                        out.push_str(&header);
                        out.push('\n');
                        render_full(d, numbers, max, out, flags)
                    }
                }
                Level::Full => {
                    let header = d.header();
                    out.push_str(&header);
                    out.push('\n');
                    let max = limit_bytes.map(|m| m.saturating_sub(header.len() + 90));
                    render_full(d, numbers, max, out, flags)
                }
                Level::Skeleton | Level::Compact | Level::Outline => {
                    let header = d.header();
                    out.push_str(&header);
                    out.push('\n');
                    let max = limit_bytes.map(|m| m.saturating_sub(header.len() + 90));
                    let is_sk = matches!(d.level(), Level::Skeleton | Level::Compact);
                    if is_sk {
                        flags.skeleton = true;
                    } else {
                        flags.outline = true;
                    }
                    let text = match d.level() {
                        Level::Skeleton => d.skeleton.as_deref(),
                        Level::Compact => d.compact.as_deref(),
                        _ => d.outline_text.as_deref(),
                    }
                    .unwrap_or("");
                    let fitted;
                    let text = match (d.level(), max, &d.outline) {
                        (Level::Outline, Some(m), Some(o)) if text.len() > m => {
                            let (ann, style) = d.annotations();
                            fitted =
                                render::outline_fit_with_annotations(o, d.a, d.b, m, ann, style);
                            fitted.as_str()
                        }
                        _ => text,
                    };
                    match max {
                        Some(m) => {
                            let (cut, was_cut) = render::cut_lines(text, m);
                            out.push_str(cut);
                            if was_cut {
                                flags.truncated = true;
                                out.push_str(&format!(
                                    "⋯ truncated; read narrower ranges such as {}:A-B{}\n",
                                    d.disp,
                                    if is_sk { " or use mode=outline" } else { "" }
                                ));
                                if !is_sk {
                                    outline_cut_start_row(&text[cut.len()..])
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        None => {
                            out.push_str(text);
                            None
                        }
                    }
                }
            };
            if let Some(min_row) = cut_min_row
                && d.src.lang == Some(LangId::Markdown)
                && !d.is_append_diff
                && min_row <= d.b
            {
                let used_total = e.estimate(out.as_bytes());
                let reserve = footer_reserve_tokens(flags, &rb.future_flags, rb.omitted_tokens);
                let avail_tokens = rb
                    .budget_tokens
                    .saturating_sub(used_total + rb.remaining_tokens + reserve);
                push_markdown_links(e, d, min_row, avail_tokens, out);
            }
        }
        Body::Big(b) => render_big(
            b,
            numbers,
            Some(limit_bytes.unwrap_or(budget_bytes)),
            out,
            flags,
        ),
    }
}

const MAX_TRAILER_LINKS: usize = 12;

fn outline_cut_start_row(omitted: &str) -> Option<usize> {
    let first = omitted.lines().next()?;
    let range = first.split('\t').next()?;
    let start1: usize = range.split('-').next()?.parse().ok()?;
    Some(start1.saturating_sub(1))
}

fn resolve_md_links(ws: &Workspace, src: &Source, outline: &Outline) -> Vec<(u32, String)> {
    if src.lang != Some(LangId::Markdown) || outline.links.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for link in &outline.links {
        let Some(resolved) = ws.resolve_markdown_target(&src.path, &link.target) else {
            continue;
        };
        let disp = ws.display_md_target(&resolved, link.anchor.as_deref());
        out.push((link.line, disp));
    }
    out
}

fn push_markdown_links(
    e: &Engine,
    d: &mut Doc,
    min_row: usize,
    avail_tokens: usize,
    out: &mut String,
) {
    if avail_tokens == 0 {
        return;
    }
    ensure_outline(e, d);
    d.ensure_md_links(e);
    let Some(links) = d.md_links.as_deref() else {
        return;
    };
    if links.is_empty() {
        return;
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (line, disp) in links {
        let row = *line as usize;
        if row >= d.a && row < min_row {
            seen.insert(disp.as_str());
        }
    }
    let mut targets: Vec<&str> = Vec::new();
    for (line, disp) in links {
        let row = *line as usize;
        if row < min_row || row > d.b {
            continue;
        }
        if seen.insert(disp.as_str()) {
            targets.push(disp.as_str());
        }
    }
    if targets.is_empty() {
        return;
    }
    let needs_nl = !out.is_empty() && !out.ends_with('\n');
    let Some(trailer) = format_links_trailer(e, &targets, needs_nl, avail_tokens) else {
        return;
    };
    out.push_str(&trailer);
}

fn format_links_trailer(
    e: &Engine,
    targets: &[&str],
    needs_nl: bool,
    avail_tokens: usize,
) -> Option<String> {
    let total = targets.len();
    let cap = total.min(MAX_TRAILER_LINKS);
    for show in (1..=cap).rev() {
        let mut line = String::from(if needs_nl { "\nlinks: " } else { "links: " });
        for (i, t) in targets[..show].iter().enumerate() {
            if i > 0 {
                line.push_str(", ");
            }
            line.push_str(t);
        }
        let more = total - show;
        if more > 0 {
            line.push_str(&format!(", +{more}"));
        }
        line.push('\n');
        if e.estimate(line.as_bytes()) <= avail_tokens {
            return Some(line);
        }
    }
    None
}

fn render_full(
    d: &Doc,
    numbers: bool,
    max: Option<usize>,
    out: &mut String,
    flags: &mut Flags,
) -> Option<usize> {
    let src = &d.src;
    let dedup = crate::engine::dedup_enabled();
    let max_line = if d.full_mode || !d.whole {
        MAX_LINE_FULL
    } else {
        MAX_LINE
    };
    let Some(max) = max else {
        if let Some(end) = push_lines(out, src, d.a, d.b, numbers, max_line, usize::MAX)
            && dedup
        {
            flags.sent.push(SentRange {
                src: src.clone(),
                start: d.a as u32,
                end: end as u32,
                end_byte: out.len(),
            });
        }
        return None;
    };
    flags.truncated = true;
    if d.head_tail {
        let head = max * 7 / 10;
        let tail = max - head;
        let h_res = push_lines(out, src, d.a, d.b, numbers, max_line, head);
        if let Some(end) = h_res
            && dedup
        {
            flags.sent.push(SentRange {
                src: src.clone(),
                start: d.a as u32,
                end: end as u32,
                end_byte: out.len(),
            });
        }
        let h_last = h_res.unwrap_or(d.a);
        if h_last >= d.b {
            return None;
        }
        let mut t = d.b;
        while t > h_last + 1 && numbered_bytes(src, t - 1, d.b, numbers) <= tail {
            t -= 1;
        }
        if t > h_last + 1 {
            out.push_str(&format!(
                "⋯ lines {}-{} omitted ({}); read {}:{}-{} or search\n",
                h_last + 2,
                t,
                crate::util::plural(t - h_last - 1, "line"),
                d.disp,
                h_last + 2,
                t
            ));
        }
        if let Some(end) = push_lines(out, src, t, d.b, numbers, max_line, usize::MAX)
            && dedup
        {
            flags.sent.push(SentRange {
                src: src.clone(),
                start: t as u32,
                end: end as u32,
                end_byte: out.len(),
            });
        }
        None
    } else {
        let l_res = push_lines(out, src, d.a, d.b, numbers, max_line, max);
        if let Some(end) = l_res
            && dedup
        {
            flags.sent.push(SentRange {
                src: src.clone(),
                start: d.a as u32,
                end: end as u32,
                end_byte: out.len(),
            });
        }
        let last = l_res.unwrap_or(d.a);
        if last < d.b {
            out.push_str(&format!(
                "⋯ truncated at budget; continue with {}:{}-{}\n",
                d.disp,
                last + 2,
                d.b + 1
            ));
            Some(last + 1)
        } else {
            None
        }
    }
}

fn render_big(
    b: &BigDoc,
    numbers: bool,
    limit: Option<usize>,
    out: &mut String,
    flags: &mut Flags,
) {
    out.push_str(&b.header);
    out.push('\n');
    let max = limit
        .unwrap_or(64 << 10)
        .saturating_sub(b.header.len() + 90);
    let push = |out: &mut String, start: u64, lines: &[(Vec<u8>, bool)]| {
        for (k, (l, _)) in lines.iter().enumerate() {
            render::push_line(out, start as usize + k + 1, l, numbers, MAX_LINE);
        }
    };
    let head_bytes = max * 7 / 10;
    let head = b.big.read_lines(b.a, b.b, head_bytes).unwrap_or_default();
    let head_end = b.a + head.len() as u64;
    push(out, b.a, &head);
    if head_end > b.b {
        return;
    }
    flags.truncated = true;
    let tail_bytes = max - head_bytes;
    let tail_start = b.b.saturating_sub(400).max(head_end);
    let tail = b
        .big
        .read_lines(tail_start, b.b, usize::MAX)
        .unwrap_or_default();
    let mut used = 0usize;
    let mut keep = tail.len();
    for (k, (l, _)) in tail.iter().enumerate().rev() {
        used += l.len() + 8;
        if used > tail_bytes {
            break;
        }
        keep = k;
    }
    let t0 = tail_start + keep as u64;
    if t0 > head_end {
        out.push_str(&format!(
            "⋯ lines {}-{} omitted; read {}:{}-{} or search\n",
            head_end + 1,
            t0,
            b.disp,
            head_end + 1,
            t0
        ));
    }
    push(out, t0, &tail[keep..]);
}

const MIN_COLLAPSE_LOG_LINES: usize = 25;
const MIN_COLLAPSE_JSON_ITEMS: usize = 20;
const LOG_HEAD_LINES: usize = 10;
const LOG_TAIL_LINES: usize = 10;
const JSON_HEAD_ITEMS: usize = 3;
const JSON_TAIL_ITEMS: usize = 2;

fn count_unit(n: usize, singular: &str, plural_word: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural_word}")
    }
}

fn collapse_to_budget(
    e: &Engine,
    kind: CollapseKind,
    src: &Source,
    disp: &str,
    numbers: bool,
    mut max_bytes: usize,
    target_tokens: usize,
) -> Option<String> {
    let mut res = render_collapsed_kind(kind, src, disp, numbers, max_bytes);
    for _ in 0..2 {
        let Some(text) = &res else {
            break;
        };
        if target_tokens == 0 {
            break;
        }
        let est = e.estimate(text.as_bytes()) + e.tokens(HEADER_EST);
        if est <= target_tokens {
            break;
        }
        let cur = text.len().min(max_bytes);
        max_bytes = ((cur as u128 * target_tokens as u128 / est.max(1) as u128) as usize) * 9 / 10;
        res = render_collapsed_kind(kind, src, disp, numbers, max_bytes);
    }
    res
}

fn render_collapsed_kind(
    kind: CollapseKind,
    src: &Source,
    disp: &str,
    numbers: bool,
    max: usize,
) -> Option<String> {
    match kind {
        CollapseKind::Log => collapse_log(src, disp, numbers, max),
        CollapseKind::JsonArray => collapse_json_arrays(src, disp, numbers, max),
    }
}

fn has_log_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("log") || e.eq_ignore_ascii_case("out"))
}

fn starts_with_timestamp(line: &[u8]) -> bool {
    let t = line.strip_prefix(b"[").unwrap_or(line);
    if t.len() >= 10
        && t[0..4].iter().all(|b| b.is_ascii_digit())
        && (t[4] == b'-' || t[4] == b'/')
        && t[5..7].iter().all(|b| b.is_ascii_digit())
        && (t[7] == b'-' || t[7] == b'/')
        && t[8..10].iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if t.len() >= 8
        && t[0..2].iter().all(|b| b.is_ascii_digit())
        && t[2] == b':'
        && t[3..5].iter().all(|b| b.is_ascii_digit())
        && t[5] == b':'
        && t[6..8].iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if line.starts_with(b"[") {
        let mut i = 1;
        while i < line.len() && (line[i].is_ascii_digit() || line[i] == b' ') {
            i += 1;
        }
        if i > 1 && i + 2 < line.len() && line[i] == b'.' && line[i + 1].is_ascii_digit() {
            return true;
        }
    }
    const MONTHS: [&[u8; 4]; 12] = [
        b"Jan ", b"Feb ", b"Mar ", b"Apr ", b"May ", b"Jun ", b"Jul ", b"Aug ", b"Sep ", b"Oct ",
        b"Nov ", b"Dec ",
    ];
    t.len() >= 15 && MONTHS.iter().any(|m| t.starts_with(*m))
}

fn contains_log_level_word(line: &[u8]) -> bool {
    let mut i = 0;
    let n = line.len();
    let mut buf = [0u8; 16];
    while i < n {
        if line[i].is_ascii_alphanumeric() {
            let start = i;
            while i < n && line[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let w = &line[start..i];
            if w.len() <= buf.len() {
                for (dst, &src) in buf.iter_mut().zip(w) {
                    *dst = src.to_ascii_lowercase();
                }
                if matches!(
                    &buf[..w.len()],
                    b"info"
                        | b"debug"
                        | b"trace"
                        | b"warn"
                        | b"warning"
                        | b"error"
                        | b"fatal"
                        | b"panic"
                        | b"critical"
                        | b"notice"
                        | b"severe"
                ) {
                    return true;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

fn looks_like_log_content(src: &Source) -> bool {
    let n = src.line_count();
    let mut sampled = 0usize;
    let mut matched = 0usize;
    let mut check = |idx: usize| {
        let l = src.line(idx);
        let ws = l.iter().take_while(|&&b| b == b' ' || b == b'\t').count();
        let trimmed = &l[ws..];
        if trimmed.is_empty() {
            return;
        }
        sampled += 1;
        if starts_with_timestamp(trimmed) || contains_log_level_word(trimmed) {
            matched += 1;
        }
    };
    for i in 0..n.min(40) {
        check(i);
    }
    if n > 80 {
        let mid = n / 2;
        for i in mid..(mid + 10).min(n) {
            check(i);
        }
    }
    sampled > 0 && matched >= 3 && matched * 10 >= sampled * 3
}

fn is_collapsible_log(src: &Source) -> bool {
    src.lang.is_none()
        && src.line_count() >= MIN_COLLAPSE_LOG_LINES
        && (has_log_extension(&src.path) || looks_like_log_content(src))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LogTier {
    None,
    Warn,
    Frame,
    Error,
}

fn is_duration_or_number(v: &[u8]) -> bool {
    if v.is_empty() {
        return false;
    }
    let mut i = 0;
    let n = v.len();
    let mut segments = 0usize;
    while i < n {
        let num_start = i;
        while i < n && v[i].is_ascii_digit() {
            i += 1;
        }
        if i < n && v[i] == b'.' {
            i += 1;
            let frac_start = i;
            while i < n && v[i].is_ascii_digit() {
                i += 1;
            }
            if frac_start == i {
                return false;
            }
        }
        if i == num_start {
            return false;
        }
        segments += 1;
        if i == n {
            return segments == 1;
        }
        let unit_start = i;
        while i < n && (v[i].is_ascii_alphabetic() || v[i] >= 0x80) {
            i += 1;
        }
        let unit = &v[unit_start..i];
        let mut lbuf = [0u8; 8];
        if unit.is_empty() || unit.len() > lbuf.len() {
            return false;
        }
        let valid_unit = if unit == "µs".as_bytes() {
            true
        } else {
            for (dst, &src) in lbuf.iter_mut().zip(unit) {
                *dst = src.to_ascii_lowercase();
            }
            matches!(
                &lbuf[..unit.len()],
                b"ns"
                    | b"us"
                    | b"ms"
                    | b"s"
                    | b"sec"
                    | b"secs"
                    | b"m"
                    | b"min"
                    | b"mins"
                    | b"h"
                    | b"hr"
                    | b"hrs"
                    | b"d"
            )
        };
        if !valid_unit {
            return false;
        }
    }
    segments > 0
}

fn is_negated_kv(line: &[u8], word_start: usize, word_end: usize, word_lower: &[u8]) -> bool {
    let n = line.len();
    let mut key_start = word_start;
    while key_start > 0
        && (line[key_start - 1].is_ascii_alphanumeric()
            || matches!(line[key_start - 1], b'_' | b'-'))
    {
        key_start -= 1;
    }
    let mut key_end = word_end;
    while key_end < n
        && (line[key_end].is_ascii_alphanumeric() || matches!(line[key_end], b'_' | b'-'))
    {
        key_end += 1;
    }
    let key_quoted = key_start > 0
        && matches!(line[key_start - 1], b'"' | b'\'')
        && key_end < n
        && line[key_end] == line[key_start - 1];
    let mut i = if key_quoted { key_end + 1 } else { key_end };
    while i < n && (line[i] == b' ' || line[i] == b'\t') {
        i += 1;
    }
    if i >= n || (line[i] != b'=' && line[i] != b':') {
        return false;
    }
    let sep = line[i];
    let raw_word = &line[word_start..word_end];
    if sep == b':'
        && !key_quoted
        && key_start == word_start
        && key_end == word_end
        && (raw_word.iter().all(|b| b.is_ascii_uppercase())
            || matches!(
                word_lower,
                b"panic" | b"panicked" | b"fatal" | b"critical" | b"traceback"
            ))
    {
        return false;
    }
    i += 1;
    while i < n && (line[i] == b' ' || line[i] == b'\t') {
        i += 1;
    }
    if i >= n {
        return false;
    }
    let (val, after_val) = if matches!(line[i], b'"' | b'\'') {
        let q = line[i];
        let v_start = i + 1;
        let mut j = v_start;
        while j < n && line[j] != q {
            if q == b'"' && line[j] == b'\\' {
                j += 1;
            }
            j += 1;
        }
        if j >= n {
            return false;
        }
        (&line[v_start..j], j + 1)
    } else {
        let v_start = i;
        let mut j = v_start;
        while j < n
            && !line[j].is_ascii_whitespace()
            && !matches!(line[j], b',' | b'}' | b']' | b';' | b')')
        {
            j += 1;
        }
        (&line[v_start..j], j)
    };
    if after_val < n
        && !line[after_val].is_ascii_whitespace()
        && !matches!(line[after_val], b',' | b'}' | b']' | b';' | b')')
    {
        return false;
    }
    if sep == b':' && !key_quoted {
        let mut next = after_val;
        while next < n && (line[next] == b' ' || line[next] == b'\t') {
            next += 1;
        }
        if next < n && !matches!(line[next], b',' | b'}' | b']' | b';' | b')') {
            return false;
        }
    }
    let val = val.trim_ascii();
    if val.is_empty() || val == b"{}" || val == b"[]" {
        return true;
    }
    if matches!(word_lower, b"timeout" | b"timedout") && is_duration_or_number(val) {
        return true;
    }
    if val.len() <= 8 {
        let mut vbuf = [0u8; 8];
        for (dst, &src) in vbuf.iter_mut().zip(val) {
            *dst = src.to_ascii_lowercase();
        }
        return matches!(
            &vbuf[..val.len()],
            b"false" | b"null" | b"nil" | b"none" | b"ok" | b"0" | b"0.0"
        );
    }
    false
}

fn classify_log_line(line: &[u8]) -> LogTier {
    let ws = line
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    if ws > 0 {
        let rest = &line[ws..];
        if rest.starts_with(b"at ")
            || rest.starts_with(b"at\t")
            || rest.starts_with(b"File \"")
            || rest.starts_with(b"--->")
        {
            return LogTier::Frame;
        }
    }
    let mut i = 0;
    let n = line.len();
    let mut buf = [0u8; 32];
    let mut found_warn = false;
    let mut prev_caused = false;
    let mut prev_timed = false;
    let mut prev_end = 0usize;
    while i < n {
        if line[i].is_ascii_alphanumeric() {
            let start = i;
            while i < n && line[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let gap_ws_only = start > prev_end
                && line[prev_end..start]
                    .iter()
                    .all(|&b| b == b' ' || b == b'\t');
            let w = &line[start..i];
            if w.len() >= 6
                && w[0].is_ascii_uppercase()
                && (w.ends_with(b"Error") || w.ends_with(b"Exception"))
                && (i == n || matches!(line[i], b':' | b'(' | b' ' | b'\t'))
            {
                return LogTier::Error;
            }
            if w.len() <= buf.len() {
                for (dst, &src) in buf.iter_mut().zip(w) {
                    *dst = src.to_ascii_lowercase();
                }
                let lw = &buf[..w.len()];
                if gap_ws_only && ((prev_caused && lw == b"by") || (prev_timed && lw == b"out")) {
                    return LogTier::Error;
                }
                let is_err = matches!(
                    lw,
                    b"error"
                        | b"fatal"
                        | b"panic"
                        | b"panicked"
                        | b"critical"
                        | b"exception"
                        | b"traceback"
                        | b"fail"
                        | b"failed"
                        | b"failure"
                        | b"timeout"
                        | b"timedout"
                );
                if is_err && !is_negated_kv(line, start, i, lw) {
                    return LogTier::Error;
                }
                if matches!(lw, b"warn" | b"warning") && !is_negated_kv(line, start, i, lw) {
                    found_warn = true;
                }
                prev_caused = lw == b"caused";
                prev_timed = lw == b"timed";
            } else {
                prev_caused = false;
                prev_timed = false;
            }
            prev_end = i;
        } else {
            i += 1;
        }
    }
    if found_warn {
        LogTier::Warn
    } else {
        LogTier::None
    }
}

fn normalize_sig(bytes: &[u8]) -> u64 {
    let mut norm = [0u8; 160];
    let mut out_len = 0usize;
    let mut i = 0;
    let n = bytes.len();
    while i < n && out_len < norm.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < n && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let wlen = i - start;
            if wlen >= 2 {
                if out_len > 0 && out_len < norm.len() {
                    norm[out_len] = b' ';
                    out_len += 1;
                }
                for &b in &bytes[start..i] {
                    if out_len >= norm.len() {
                        break;
                    }
                    norm[out_len] = b.to_ascii_lowercase();
                    out_len += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    xxhash_rust::xxh3::xxh3_64(&norm[..out_len])
}

fn rendered_line_bytes(
    src: &Source,
    idx: usize,
    numbers: bool,
    line_cap: usize,
    scratch: &mut String,
) -> usize {
    scratch.clear();
    render::push_line(scratch, idx + 1, src.line(idx), numbers, line_cap);
    scratch.len()
}

struct GapSelect {
    kept: Vec<bool>,
    used: usize,
    gaps: usize,
    marker_est: usize,
    budget_cap: usize,
}

impl GapSelect {
    fn new(len: usize, base_used: usize, marker_est: usize, budget_cap: usize) -> Self {
        Self {
            kept: vec![false; len],
            used: base_used,
            gaps: usize::from(len > 0),
            marker_est,
            budget_cap,
        }
    }

    fn try_keep(&mut self, idx: usize, item_bytes: usize) -> Option<usize> {
        if self.kept[idx] {
            return None;
        }
        let n = self.kept.len();
        let left_false = idx > 0 && !self.kept[idx - 1];
        let right_false = idx + 1 < n && !self.kept[idx + 1];
        let new_gaps = match (left_false, right_false) {
            (true, true) => self.gaps + 1,
            (false, false) => self.gaps.saturating_sub(1),
            _ => self.gaps,
        };
        if self.used + item_bytes + new_gaps * self.marker_est > self.budget_cap {
            return None;
        }
        self.kept[idx] = true;
        self.used += item_bytes;
        self.gaps = new_gaps;
        Some(item_bytes)
    }
}

fn collapse_log(src: &Source, disp: &str, numbers: bool, max: usize) -> Option<String> {
    let n = src.line_count();
    if n < MIN_COLLAPSE_LOG_LINES || max < 160 {
        return None;
    }
    let line_cap = MAX_LINE.min(max / 2).max(80);
    let tiers: Vec<LogTier> = (0..n).map(|i| classify_log_line(src.line(i))).collect();
    let total_errors = tiers.iter().filter(|&&t| t == LogTier::Error).count();
    let total_warns = tiers.iter().filter(|&&t| t == LogTier::Warn).count();
    let has_signals = total_errors > 0 || total_warns > 0;
    let marker_est = disp.len() + 72;
    let footer_reserve = 96;
    let budget_cap = max.saturating_sub(footer_reserve);
    if budget_cap < 120 {
        return None;
    }
    let mut sel = GapSelect::new(n, 0, marker_est, budget_cap);
    let mut scratch = String::with_capacity(256);
    let head_cap = if has_signals {
        budget_cap / 4
    } else {
        budget_cap * 4 / 10
    };
    let mut head_used = 0usize;
    for i in 0..LOG_HEAD_LINES.min(n) {
        if i > 0 && head_used >= head_cap {
            break;
        }
        let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
        if let Some(added) = sel.try_keep(i, lb) {
            head_used += added;
        } else {
            break;
        }
    }
    let tail_cap = if has_signals {
        budget_cap / 4
    } else {
        budget_cap * 4 / 10
    };
    let mut tail_used = 0usize;
    let tail_start = n.saturating_sub(LOG_TAIL_LINES);
    for (k, i) in (tail_start..n).rev().enumerate() {
        if k > 0 && tail_used >= tail_cap {
            break;
        }
        let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
        if let Some(added) = sel.try_keep(i, lb) {
            tail_used += added;
        } else {
            break;
        }
    }
    let mut seen_err_sigs = HashSet::new();
    for (i, &tier) in tiers.iter().enumerate() {
        if tier == LogTier::Error && !sel.kept[i] {
            let sig = normalize_sig(src.line(i));
            if seen_err_sigs.insert(sig) {
                let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
                let _ = sel.try_keep(i, lb);
            }
        }
    }
    let kept_err_first: Vec<usize> = (0..n)
        .filter(|&i| sel.kept[i] && tiers[i] == LogTier::Error)
        .collect();
    for err_i in kept_err_first {
        let mut j = err_i + 1;
        let mut count = 0;
        while j < n && tiers[j] == LogTier::Frame && count < 6 {
            if !sel.kept[j] {
                let lb = rendered_line_bytes(src, j, numbers, line_cap, &mut scratch);
                if sel.try_keep(j, lb).is_none() {
                    break;
                }
            }
            j += 1;
            count += 1;
        }
    }
    for (i, &tier) in tiers.iter().enumerate() {
        if tier == LogTier::Error && !sel.kept[i] {
            let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
            if sel.try_keep(i, lb).is_some() {
                let mut j = i + 1;
                let mut count = 0;
                while j < n && tiers[j] == LogTier::Frame && count < 4 {
                    if !sel.kept[j] {
                        let fb = rendered_line_bytes(src, j, numbers, line_cap, &mut scratch);
                        if sel.try_keep(j, fb).is_none() {
                            break;
                        }
                    }
                    j += 1;
                    count += 1;
                }
            }
        }
    }
    let mut seen_frame_sigs = HashSet::new();
    for (i, &tier) in tiers.iter().enumerate() {
        if tier == LogTier::Frame && !sel.kept[i] {
            let sig = normalize_sig(src.line(i));
            if seen_frame_sigs.insert(sig) {
                let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
                let _ = sel.try_keep(i, lb);
            }
        }
    }
    let mut seen_warn_sigs = HashSet::new();
    for (i, &tier) in tiers.iter().enumerate() {
        if tier == LogTier::Warn && !sel.kept[i] {
            let sig = normalize_sig(src.line(i));
            if seen_warn_sigs.insert(sig) {
                let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
                let _ = sel.try_keep(i, lb);
            }
        }
    }
    for (i, &tier) in tiers.iter().enumerate() {
        if tier == LogTier::Warn && !sel.kept[i] {
            let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
            let _ = sel.try_keep(i, lb);
        }
    }
    let kept_err_all: Vec<usize> = (0..n)
        .filter(|&i| sel.kept[i] && tiers[i] == LogTier::Error)
        .collect();
    for err_i in kept_err_all {
        if err_i > 0 && !sel.kept[err_i - 1] {
            let lb = rendered_line_bytes(src, err_i - 1, numbers, line_cap, &mut scratch);
            let _ = sel.try_keep(err_i - 1, lb);
        }
        if err_i + 1 < n && !sel.kept[err_i + 1] {
            let lb = rendered_line_bytes(src, err_i + 1, numbers, line_cap, &mut scratch);
            let _ = sel.try_keep(err_i + 1, lb);
        }
    }
    for i in 1..n.saturating_sub(1) {
        if !sel.kept[i] && sel.kept[i - 1] && sel.kept[i + 1] {
            let lb = rendered_line_bytes(src, i, numbers, line_cap, &mut scratch);
            if lb <= marker_est {
                let _ = sel.try_keep(i, lb);
            }
        }
    }
    if sel.kept.iter().all(|&k| k) || sel.kept.iter().all(|&k| !k) {
        return None;
    }
    let mut out = String::with_capacity(sel.used + sel.gaps * marker_est + 64);
    let mut i = 0;
    while i < n {
        if sel.kept[i] {
            render::push_line(&mut out, i + 1, src.line(i), numbers, line_cap);
            i += 1;
        } else {
            let start = i;
            while i < n && !sel.kept[i] {
                i += 1;
            }
            let count = i - start;
            out.push_str(&format!(
                "⋯ {} elided (read {}:{}-{} for full lines)\n",
                count_unit(count, "line", "lines"),
                disp,
                start + 1,
                i
            ));
        }
    }
    let omitted_errors = (0..n)
        .filter(|&idx| tiers[idx] == LogTier::Error && !sel.kept[idx])
        .count();
    let omitted_warns = (0..n)
        .filter(|&idx| tiers[idx] == LogTier::Warn && !sel.kept[idx])
        .count();
    if omitted_errors > 0 {
        out.push_str(&format!(
            "⋯ {omitted_errors} more error lines elided to fit budget (use search for full error listing)\n"
        ));
    } else if omitted_warns > 0 {
        out.push_str(&format!(
            "⋯ {omitted_warns} more warning lines elided to fit budget (use search for full listing)\n"
        ));
    }
    if out.len() > max {
        return None;
    }
    Some(out)
}

struct JsonElemSpan {
    byte_start: usize,
    byte_end: usize,
    line_start: usize,
    line_end: usize,
}

struct LargeJsonArray {
    open_byte: usize,
    close_byte: usize,
    open_line: usize,
    close_line: usize,
    elems: Vec<JsonElemSpan>,
}

fn scan_json_large_arrays(src: &[u8]) -> Vec<LargeJsonArray> {
    struct ActiveArray {
        depth: usize,
        open_byte: usize,
        open_line: usize,
        elems: Vec<JsonElemSpan>,
        cur_start: Option<(usize, usize)>,
        last_end: (usize, usize),
    }
    let mut arrays: Vec<LargeJsonArray> = Vec::new();
    let mut containers: Vec<bool> = Vec::new();
    let mut active: Vec<ActiveArray> = Vec::new();
    let mut line = 0usize;
    let mut i = 0usize;
    let n = src.len();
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
                let start_byte = i;
                let start_line = line;
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                    && a.cur_start.is_none()
                {
                    a.cur_start = Some((start_byte, start_line));
                }
                i += 1;
                while i < n && src[i] != c {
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
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                {
                    a.last_end = ((i + 1).min(n), line);
                }
            }
            b'{' => {
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                    && a.cur_start.is_none()
                {
                    a.cur_start = Some((i, line));
                }
                containers.push(true);
            }
            b'[' => {
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                    && a.cur_start.is_none()
                {
                    a.cur_start = Some((i, line));
                }
                containers.push(false);
                if containers.len() <= 8
                    && !active
                        .iter()
                        .any(|a| a.elems.len() >= MIN_COLLAPSE_JSON_ITEMS)
                {
                    active.push(ActiveArray {
                        depth: containers.len(),
                        open_byte: i,
                        open_line: line,
                        elems: Vec::new(),
                        cur_start: None,
                        last_end: (i + 1, line),
                    });
                }
            }
            b'}' => {
                containers.pop();
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                {
                    a.last_end = (i + 1, line);
                }
            }
            b']' => {
                let closing_active = active.last().is_some_and(|a| containers.len() == a.depth);
                containers.pop();
                if closing_active && let Some(mut a) = active.pop() {
                    if let Some((bs, ls)) = a.cur_start.take() {
                        a.elems.push(JsonElemSpan {
                            byte_start: bs,
                            byte_end: a.last_end.0.max(bs),
                            line_start: ls,
                            line_end: a.last_end.1.max(ls),
                        });
                    }
                    if a.elems.len() >= MIN_COLLAPSE_JSON_ITEMS {
                        arrays
                            .retain(|inner| inner.open_byte < a.open_byte || inner.close_byte > i);
                        arrays.push(LargeJsonArray {
                            open_byte: a.open_byte,
                            close_byte: i,
                            open_line: a.open_line,
                            close_line: line,
                            elems: a.elems,
                        });
                    }
                }
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                {
                    a.last_end = (i + 1, line);
                }
            }
            b',' => {
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                    && let Some((bs, ls)) = a.cur_start.take()
                {
                    a.elems.push(JsonElemSpan {
                        byte_start: bs,
                        byte_end: a.last_end.0.max(bs),
                        line_start: ls,
                        line_end: a.last_end.1.max(ls),
                    });
                }
            }
            b't' | b'f' | b'n' | b'-' | b'+' | b'0'..=b'9' | b'.' => {
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                    && a.cur_start.is_none()
                {
                    a.cur_start = Some((i, line));
                }
                while i + 1 < n
                    && (src[i + 1].is_ascii_alphanumeric()
                        || matches!(src[i + 1], b'.' | b'+' | b'-' | b'_'))
                {
                    i += 1;
                }
                if let Some(a) = active.last_mut()
                    && containers.len() == a.depth
                {
                    a.last_end = (i + 1, line);
                }
            }
            _ => {}
        }
        i += 1;
    }
    arrays.sort_by_key(|a| a.open_byte);
    arrays
}

fn bytes_have_json_signal_word(bytes: &[u8]) -> bool {
    let mut i = 0;
    let n = bytes.len();
    let mut buf = [0u8; 32];
    let mut prev_caused = false;
    let mut prev_timed = false;
    let mut prev_end = 0usize;
    while i < n {
        if bytes[i].is_ascii_alphanumeric() {
            let start = i;
            while i < n && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let gap_ws = start > prev_end
                && bytes[prev_end..start]
                    .iter()
                    .all(|&b| b == b' ' || b == b'\t');
            let w = &bytes[start..i];
            if w.len() >= 6
                && w[0].is_ascii_uppercase()
                && (w.ends_with(b"Error") || w.ends_with(b"Exception"))
            {
                return true;
            }
            if w.len() <= buf.len() {
                for (dst, &src) in buf.iter_mut().zip(w) {
                    *dst = src.to_ascii_lowercase();
                }
                let lw = &buf[..w.len()];
                if gap_ws && ((prev_caused && lw == b"by") || (prev_timed && lw == b"out")) {
                    return true;
                }
                if matches!(
                    lw,
                    b"error"
                        | b"panic"
                        | b"panicked"
                        | b"fatal"
                        | b"critical"
                        | b"exception"
                        | b"failed"
                        | b"failure"
                        | b"timeout"
                        | b"timedout"
                        | b"denied"
                        | b"rejected"
                ) {
                    return true;
                }
                prev_caused = lw == b"caused";
                prev_timed = lw == b"timed";
            } else {
                prev_caused = false;
                prev_timed = false;
            }
            prev_end = i;
        } else {
            i += 1;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignalKeyKind {
    Error,
    Timeout,
}

fn classify_json_signal_key(key: &[u8]) -> Option<SignalKeyKind> {
    let mut i = 0;
    let n = key.len();
    let mut buf = [0u8; 32];
    let mut has_timeout = false;
    let mut has_unit = false;
    while i < n {
        if key[i].is_ascii_alphanumeric() {
            let start = i;
            i += 1;
            while i < n && key[i].is_ascii_alphanumeric() {
                let prev = key[i - 1];
                let cur = key[i];
                let next_lower = i + 1 < n && key[i + 1].is_ascii_lowercase();
                if ((prev.is_ascii_lowercase() || prev.is_ascii_digit())
                    && cur.is_ascii_uppercase())
                    || (prev.is_ascii_uppercase() && cur.is_ascii_uppercase() && next_lower)
                {
                    break;
                }
                i += 1;
            }
            let w = &key[start..i];
            if w.len() <= buf.len() {
                for (dst, &src) in buf.iter_mut().zip(w) {
                    *dst = src.to_ascii_lowercase();
                }
                let lw = &buf[..w.len()];
                if matches!(
                    lw,
                    b"error"
                        | b"err"
                        | b"panic"
                        | b"panicked"
                        | b"fatal"
                        | b"critical"
                        | b"exception"
                        | b"failed"
                        | b"failure"
                        | b"denied"
                        | b"rejected"
                ) {
                    return Some(SignalKeyKind::Error);
                }
                if matches!(lw, b"timeout" | b"timedout") {
                    has_timeout = true;
                }
                if matches!(
                    lw,
                    b"ms"
                        | b"sec"
                        | b"secs"
                        | b"seconds"
                        | b"s"
                        | b"ns"
                        | b"us"
                        | b"min"
                        | b"mins"
                        | b"duration"
                ) {
                    has_unit = true;
                }
            }
        } else {
            i += 1;
        }
    }
    if has_timeout && !has_unit {
        Some(SignalKeyKind::Timeout)
    } else {
        None
    }
}

fn is_falsy_json_string(val: &[u8]) -> bool {
    let trimmed = std::str::from_utf8(val).unwrap_or("").trim();
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "none" | "null" | "nil" | "false" | "ok" | "0"
    )
}

fn json_elem_has_signal(raw: &[u8]) -> bool {
    let mut i = 0;
    let n = raw.len();
    let mut signal_key: Option<SignalKeyKind> = None;
    while i < n {
        let c = raw[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' | b':' => {}
            b'"' | b'\'' => {
                let s = i + 1;
                i += 1;
                while i < n && raw[i] != c {
                    if raw[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                let text = &raw[s..i.min(n)];
                let mut peek = i + 1;
                while peek < n && raw[peek].is_ascii_whitespace() {
                    peek += 1;
                }
                if peek < n && raw[peek] == b':' {
                    signal_key = classify_json_signal_key(text);
                } else {
                    match signal_key.take() {
                        Some(SignalKeyKind::Error) if !is_falsy_json_string(text) => return true,
                        Some(SignalKeyKind::Timeout)
                            if !is_falsy_json_string(text)
                                && !is_duration_or_number(text.trim_ascii()) =>
                        {
                            return true;
                        }
                        _ => {}
                    }
                    if bytes_have_json_signal_word(text) {
                        return true;
                    }
                }
            }
            b't' | b'f' | b'n' => {
                let start = i;
                while i + 1 < n && raw[i + 1].is_ascii_alphanumeric() {
                    i += 1;
                }
                let word = &raw[start..=i];
                if signal_key.take().is_some() && word == b"true" {
                    return true;
                }
            }
            b'-' | b'+' | b'0'..=b'9' => {
                let start = i;
                while i + 1 < n
                    && (raw[i + 1].is_ascii_alphanumeric()
                        || matches!(raw[i + 1], b'.' | b'+' | b'-'))
                {
                    i += 1;
                }
                let num = &raw[start..=i];
                if signal_key.take() == Some(SignalKeyKind::Error)
                    && num.iter().any(|&b| matches!(b, b'1'..=b'9'))
                {
                    return true;
                }
            }
            b'{' | b'[' => {
                if signal_key.take() == Some(SignalKeyKind::Error) {
                    let close = if c == b'{' { b'}' } else { b']' };
                    let mut peek = i + 1;
                    while peek < n && raw[peek].is_ascii_whitespace() {
                        peek += 1;
                    }
                    if peek < n && raw[peek] != close {
                        return true;
                    }
                }
            }
            b',' | b'}' | b']' => {
                signal_key = None;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn is_line_clean_json_arrays(arrays: &[LargeJsonArray]) -> bool {
    arrays.iter().all(|arr| {
        if arr.elems.is_empty() || arr.open_line >= arr.close_line {
            return false;
        }
        if arr.open_line >= arr.elems[0].line_start {
            return false;
        }
        if arr.elems[arr.elems.len() - 1].line_end >= arr.close_line {
            return false;
        }
        arr.elems
            .windows(2)
            .all(|w| w[0].line_end < w[1].line_start)
    })
}

fn collapse_json_arrays(src: &Source, disp: &str, numbers: bool, max: usize) -> Option<String> {
    if max < 160 {
        return None;
    }
    let arrays = scan_json_large_arrays(&src.data);
    if arrays.is_empty() {
        return None;
    }
    let full_bytes = numbered_bytes(src, 0, src.line_count().saturating_sub(1), numbers);
    let out = if is_line_clean_json_arrays(&arrays) {
        collapse_json_line_clean(src, disp, numbers, max, &arrays)?
    } else {
        collapse_json_compact(src, disp, numbers, max, &arrays)?
    };
    if out.len() <= max && out.len() * 10 < full_bytes * 9 {
        Some(out)
    } else {
        None
    }
}

fn collapse_json_line_clean(
    src: &Source,
    disp: &str,
    numbers: bool,
    max: usize,
    arrays: &[LargeJsonArray],
) -> Option<String> {
    let n_lines = src.line_count();
    let line_cap = MAX_LINE.min(max / 2).max(80);
    let mut scratch = String::with_capacity(256);
    let mut inside_array = vec![false; n_lines];
    for arr in arrays {
        for flag in inside_array
            .iter_mut()
            .take(arr.close_line.min(n_lines))
            .skip((arr.open_line + 1).min(n_lines))
        {
            *flag = true;
        }
    }
    let mut enclosing_bytes = 0usize;
    for (li, &in_arr) in inside_array.iter().enumerate() {
        if !in_arr {
            enclosing_bytes += rendered_line_bytes(src, li, numbers, line_cap, &mut scratch);
        }
    }
    let marker_est = disp.len() + 88;
    let footer_reserve = 96;
    let budget_cap = max.saturating_sub(footer_reserve);
    if enclosing_bytes + arrays.len() * marker_est >= budget_cap {
        return None;
    }
    let elem_bytes: Vec<Vec<usize>> = arrays
        .iter()
        .map(|arr| {
            arr.elems
                .iter()
                .map(|e| {
                    (e.line_start..=e.line_end)
                        .map(|li| rendered_line_bytes(src, li, numbers, line_cap, &mut scratch))
                        .sum()
                })
                .collect()
        })
        .collect();
    let elem_signals: Vec<Vec<bool>> = arrays
        .iter()
        .map(|arr| {
            arr.elems
                .iter()
                .map(|e| json_elem_has_signal(&src.data[e.byte_start..e.byte_end]))
                .collect()
        })
        .collect();
    let mut kept: Vec<Vec<bool>> = arrays.iter().map(|a| vec![false; a.elems.len()]).collect();
    let mut gaps: Vec<usize> = vec![1; arrays.len()];
    let mut used = enclosing_bytes;
    let total_gaps = |gaps: &[usize]| -> usize { gaps.iter().sum() };
    let try_keep_elem = |ai: usize,
                         ei: usize,
                         kept: &mut [Vec<bool>],
                         gaps: &mut [usize],
                         used: &mut usize|
     -> bool {
        if kept[ai][ei] {
            return true;
        }
        let len = kept[ai].len();
        let eb = elem_bytes[ai][ei];
        let left_false = ei > 0 && !kept[ai][ei - 1];
        let right_false = ei + 1 < len && !kept[ai][ei + 1];
        let new_arr_gaps = match (left_false, right_false) {
            (true, true) => gaps[ai] + 1,
            (false, false) => gaps[ai].saturating_sub(1),
            _ => gaps[ai],
        };
        let new_total_gaps = total_gaps(gaps) - gaps[ai] + new_arr_gaps;
        if *used + eb + new_total_gaps * marker_est > budget_cap {
            return false;
        }
        kept[ai][ei] = true;
        *used += eb;
        gaps[ai] = new_arr_gaps;
        true
    };
    for (ai, arr) in arrays.iter().enumerate() {
        let len = arr.elems.len();
        for ei in 0..JSON_HEAD_ITEMS.min(len) {
            if !try_keep_elem(ai, ei, &mut kept, &mut gaps, &mut used) {
                break;
            }
        }
        let tail_start = len.saturating_sub(JSON_TAIL_ITEMS);
        for ei in (tail_start..len).rev() {
            if !try_keep_elem(ai, ei, &mut kept, &mut gaps, &mut used) {
                break;
            }
        }
        if kept[ai].iter().all(|&k| !k) {
            return None;
        }
    }
    let mut seen_sigs = HashSet::new();
    for (ai, arr) in arrays.iter().enumerate() {
        for (ei, e) in arr.elems.iter().enumerate() {
            if elem_signals[ai][ei] && !kept[ai][ei] {
                let sig = normalize_sig(&src.data[e.byte_start..e.byte_end]);
                if seen_sigs.insert(sig) {
                    let _ = try_keep_elem(ai, ei, &mut kept, &mut gaps, &mut used);
                }
            }
        }
    }
    for (ai, arr) in arrays.iter().enumerate() {
        for ei in 0..arr.elems.len() {
            if elem_signals[ai][ei] && !kept[ai][ei] {
                let _ = try_keep_elem(ai, ei, &mut kept, &mut gaps, &mut used);
            }
        }
    }
    for (ai, arr) in arrays.iter().enumerate() {
        for ei in 1..arr.elems.len().saturating_sub(1) {
            if !kept[ai][ei]
                && kept[ai][ei - 1]
                && kept[ai][ei + 1]
                && elem_bytes[ai][ei] <= marker_est
            {
                let _ = try_keep_elem(ai, ei, &mut kept, &mut gaps, &mut used);
            }
        }
    }
    let any_elided = kept.iter().any(|k| k.iter().any(|&v| !v));
    if !any_elided {
        return None;
    }
    let mut out = String::with_capacity(used + total_gaps(&gaps) * marker_est + 64);
    let mut arr_pos = 0usize;
    let mut li = 0usize;
    while li < n_lines {
        if arr_pos < arrays.len() && li == arrays[arr_pos].open_line + 1 {
            let arr = &arrays[arr_pos];
            let mut ei = 0;
            while ei < arr.elems.len() {
                if kept[arr_pos][ei] {
                    let e = &arr.elems[ei];
                    for row in e.line_start..=e.line_end {
                        render::push_line(&mut out, row + 1, src.line(row), numbers, line_cap);
                    }
                    ei += 1;
                } else {
                    let r_start = ei;
                    while ei < arr.elems.len() && !kept[arr_pos][ei] {
                        ei += 1;
                    }
                    let count = ei - r_start;
                    let s1 = arr.elems[r_start].line_start + 1;
                    let e1 = arr.elems[ei - 1].line_end + 1;
                    out.push_str(&format!(
                        "⋯ {} elided (lines {s1}-{e1}; read {disp}:{s1}-{e1} for full range)\n",
                        count_unit(count, "item", "items")
                    ));
                }
            }
            li = arr.close_line;
            arr_pos += 1;
            continue;
        }
        render::push_line(&mut out, li + 1, src.line(li), numbers, line_cap);
        li += 1;
    }
    let omitted_signals: usize = arrays
        .iter()
        .enumerate()
        .map(|(ai, arr)| {
            (0..arr.elems.len())
                .filter(|&ei| elem_signals[ai][ei] && !kept[ai][ei])
                .count()
        })
        .sum();
    if omitted_signals > 0 {
        out.push_str(&format!(
            "⋯ {omitted_signals} more matching items elided to fit budget (use search for all matches)\n"
        ));
    }
    Some(out)
}

fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

fn collapse_json_compact(
    src: &Source,
    disp: &str,
    numbers: bool,
    max: usize,
    arrays: &[LargeJsonArray],
) -> Option<String> {
    let arr = arrays.iter().max_by_key(|a| a.elems.len())?;
    let len = arr.elems.len();
    let n_lines = src.line_count();
    if n_lines == 0 {
        return None;
    }
    let line_cap = MAX_LINE.min(max / 3).max(80);
    let marker_est = disp.len() + 88;
    let footer_reserve = 96;
    let budget_cap = max.saturating_sub(footer_reserve);
    if budget_cap < 180 {
        return None;
    }
    let arr_open_line = arr.open_line.min(n_lines - 1);
    let arr_close_line = arr.close_line.min(n_lines - 1);
    let open_line_start = src.offset_of_line(arr_open_line).min(arr.open_byte);
    let prefix_slice = &src.data[open_line_start..=arr.open_byte];
    let close_line_end = if arr_close_line + 1 < n_lines {
        src.offset_of_line(arr_close_line + 1)
    } else {
        src.data.len()
    };
    let mut suffix_end = close_line_end.max(arr.close_byte);
    while suffix_end > arr.close_byte && matches!(src.data[suffix_end - 1], b'\n' | b'\r') {
        suffix_end -= 1;
    }
    let suffix_slice = &src.data[arr.close_byte..suffix_end];
    let mut prefix_line = String::new();
    let p_cap = 200.min(line_cap);
    if arr_open_line > 0 {
        let head_lines = arr_open_line.min(6);
        for li in 0..head_lines {
            render::push_line(&mut prefix_line, li + 1, src.line(li), numbers, p_cap);
        }
        if arr_open_line > head_lines {
            let omitted = arr_open_line - head_lines;
            prefix_line.push_str(&format!(
                "⋯ {} elided (read {}:{}-{} for full lines)\n",
                count_unit(omitted, "line", "lines"),
                disp,
                head_lines + 1,
                arr_open_line
            ));
        }
    }
    if prefix_slice.len() <= p_cap {
        render::push_line(
            &mut prefix_line,
            arr_open_line + 1,
            prefix_slice,
            numbers,
            p_cap,
        );
    } else {
        let lossy = String::from_utf8_lossy(prefix_slice);
        let head = utf8_prefix(&lossy, p_cap.saturating_sub(4));
        let mut p_buf = String::with_capacity(head.len() + 4);
        p_buf.push_str(head);
        p_buf.push_str("...[");
        render::push_line(
            &mut prefix_line,
            arr_open_line + 1,
            p_buf.as_bytes(),
            numbers,
            p_cap,
        );
    }
    let mut suffix_line = String::new();
    if suffix_slice.len() <= p_cap {
        render::push_line(
            &mut suffix_line,
            arr_close_line + 1,
            suffix_slice,
            numbers,
            p_cap,
        );
    } else {
        render::push_line(
            &mut suffix_line,
            arr_close_line + 1,
            b"]...",
            numbers,
            p_cap,
        );
    }
    let after_start = arr_close_line + 1;
    if after_start < n_lines {
        let tail_end = (after_start + 4).min(n_lines);
        for li in after_start..tail_end {
            render::push_line(&mut suffix_line, li + 1, src.line(li), numbers, p_cap);
        }
        if n_lines > tail_end {
            let omitted = n_lines - tail_end;
            suffix_line.push_str(&format!(
                "⋯ {} elided (read {}:{}-{} for full lines)\n",
                count_unit(omitted, "line", "lines"),
                disp,
                tail_end + 1,
                n_lines
            ));
        }
    }
    let push_elem_compact = |out: &mut String, e: &JsonElemSpan| {
        let raw = &src.data[e.byte_start..e.byte_end];
        for (off, seg) in raw.split(|&b| b == b'\n').enumerate() {
            let seg = seg.strip_suffix(b"\r").unwrap_or(seg);
            render::push_line(out, e.line_start + off + 1, seg, numbers, line_cap);
        }
    };
    let mut scratch = String::with_capacity(256);
    let elem_bytes: Vec<usize> = arr
        .elems
        .iter()
        .map(|e| {
            scratch.clear();
            push_elem_compact(&mut scratch, e);
            scratch.len()
        })
        .collect();
    let elem_signals: Vec<bool> = arr
        .elems
        .iter()
        .map(|e| json_elem_has_signal(&src.data[e.byte_start..e.byte_end]))
        .collect();
    let base_used = prefix_line.len() + suffix_line.len();
    if base_used + marker_est >= budget_cap {
        return None;
    }
    let mut sel = GapSelect::new(len, base_used, marker_est, budget_cap);
    for (ei, &eb) in elem_bytes.iter().enumerate().take(JSON_HEAD_ITEMS.min(len)) {
        if sel.try_keep(ei, eb).is_none() && !sel.kept[ei] {
            break;
        }
    }
    let tail_start = len.saturating_sub(JSON_TAIL_ITEMS);
    for ei in (tail_start..len).rev() {
        if sel.try_keep(ei, elem_bytes[ei]).is_none() && !sel.kept[ei] {
            break;
        }
    }
    if sel.kept.iter().all(|&k| !k) {
        return None;
    }
    let mut seen_sigs = HashSet::new();
    for (ei, e) in arr.elems.iter().enumerate() {
        if elem_signals[ei] && !sel.kept[ei] {
            let sig = normalize_sig(&src.data[e.byte_start..e.byte_end]);
            if seen_sigs.insert(sig) {
                let _ = sel.try_keep(ei, elem_bytes[ei]);
            }
        }
    }
    for (ei, &eb) in elem_bytes.iter().enumerate() {
        if elem_signals[ei] && !sel.kept[ei] {
            let _ = sel.try_keep(ei, eb);
        }
    }
    if sel.kept.iter().all(|&k| k) {
        return None;
    }
    let mut out = String::with_capacity(sel.used + sel.gaps * marker_est + 64);
    out.push_str(&prefix_line);
    let mut ei = 0;
    while ei < len {
        if sel.kept[ei] {
            push_elem_compact(&mut out, &arr.elems[ei]);
            ei += 1;
        } else {
            let r_start = ei;
            while ei < len && !sel.kept[ei] {
                ei += 1;
            }
            let count = ei - r_start;
            let s1 = arr.elems[r_start].line_start + 1;
            let e1 = arr.elems[ei - 1].line_end + 1;
            out.push_str(&format!(
                "⋯ {} elided (lines {s1}-{e1}; read {disp}:{s1}-{e1} for full range)\n",
                count_unit(count, "item", "items")
            ));
        }
    }
    out.push_str(&suffix_line);
    let omitted_signals = (0..len)
        .filter(|&ei| elem_signals[ei] && !sel.kept[ei])
        .count();
    if omitted_signals > 0 {
        out.push_str(&format!(
            "⋯ {omitted_signals} more matching items elided to fit budget (use search for all matches)\n"
        ));
    }
    Some(out)
}

fn outline_missing_note(e: &Engine, src: &Source, outline_none: bool) -> &'static str {
    if outline_none && src.lang.is_some() && e.limits.stopped().is_some() {
        "symbol outline interrupted by request limit"
    } else {
        "no outline for this file type"
    }
}

fn no_symbol_index_msg(e: &Engine, src: &Source, disp: &str) -> String {
    let reason = if src.lang.is_some() && e.limits.stopped().is_some() {
        "symbol outline interrupted by request limit"
    } else {
        "no symbol index for this file type"
    };
    format!("==> {disp}: {reason}; use {disp}:A-B or search\n")
}

fn diff_outline_and_tree(
    e: &Engine,
    src: &Source,
) -> (Option<Arc<Outline>>, Option<tree_sitter::Tree>) {
    if src.lang.is_some_and(|l| !l.is_structured_data()) {
        match e.outline_with_tree(src) {
            Some((o, t)) => (Some(o), t),
            None => (None, None),
        }
    } else {
        (e.outline(src), None)
    }
}

fn cosmetic_summary_item(disp: &str, new: u64, old: u64, diff: &crate::diff::DiffText) -> Item {
    Item::text(
        format!(
            "==> {disp} @{new:016x} (was @{old:016x}): formatting/comments only (+{} -{}, 0 semantic changes)\n",
            diff.added, diff.removed
        ),
        2,
    )
}

fn cosmetic_append_item(
    e: &Engine,
    prev: &Source,
    src: &Arc<Source>,
    disp: &str,
    old: u64,
    new: u64,
) -> Option<Item> {
    if src.lang.is_none_or(|l| l.is_structured_data()) || prev.lang != src.lang {
        return None;
    }
    let (Some(old_o), Some(old_t)) = diff_outline_and_tree(e, prev) else {
        return None;
    };
    let (Some(new_o), Some(new_t)) = diff_outline_and_tree(e, src) else {
        return None;
    };
    let old_v = crate::diff::DiffVersion {
        src: prev,
        outline: &old_o,
        tree: Some(&old_t),
    };
    let new_v = crate::diff::DiffVersion {
        src,
        outline: &new_o,
        tree: Some(&new_t),
    };
    if !crate::diff::is_cosmetic_only(&old_v, &new_v) {
        return None;
    }
    let diff = crate::diff::unified(&prev.data, &src.data, 0);
    e.remember(src);
    Some(cosmetic_summary_item(disp, new, old, &diff))
}

const GENERATED_HEADER_BYTES: usize = 8192;
const GENERATED_HEADER_LINES: usize = 60;

fn is_generated_source(src: &Source) -> bool {
    is_generated_path(&src.path) || (!src.binary && has_generated_header(&src.data, src.lang))
}

fn is_generated_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.contains(".generated.")
        || lower.contains(".gen.")
        || lower.contains(".pb.")
        || lower.contains("_generated.")
        || lower.starts_with("zz_generated.")
        || lower.ends_with(".generated")
        || lower.ends_with(".g.dart")
        || lower.ends_with(".freezed.dart")
        || lower.ends_with(".designer.cs")
        || lower.ends_with(".g.cs")
        || lower.ends_with(".g.i.cs")
        || lower.ends_with("_pb2.py")
        || lower.ends_with("_pb2.pyi")
        || lower.ends_with("_pb2_grpc.py")
        || lower.ends_with("_pb2_grpc.pyi")
        || lower.ends_with("_pb.js")
        || lower.ends_with("_pb.ts")
        || lower.ends_with("_pb.d.ts")
        || lower.ends_with("_grpc_pb.js")
        || lower.ends_with("_grpc_pb.d.ts")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderBlock {
    SlashStar,
    Html,
}

fn is_hash_comment_lang(lang: Option<LangId>) -> bool {
    !matches!(
        lang,
        Some(
            LangId::Rust
                | LangId::C
                | LangId::Cpp
                | LangId::CSharp
                | LangId::Java
                | LangId::Go
                | LangId::JavaScript
                | LangId::TypeScript
                | LangId::Tsx
                | LangId::Swift
                | LangId::Kotlin
                | LangId::Scala
                | LangId::ObjC
                | LangId::Lua
                | LangId::Luau
                | LangId::Markdown
                | LangId::Json
        )
    )
}

fn is_header_prologue(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("<?php")
        || lower.starts_with("<?xml")
        || lower.starts_with("<!doctype")
        || trimmed == "'use strict';"
        || trimmed == "\"use strict\";"
        || trimmed == "'use strict'"
        || trimmed == "\"use strict\""
        || (lower.starts_with("package ") && !trimmed.contains(['=', '(', '"', '\'', '`', '{']))
}

fn has_unquoted_marker_ci(haystack: &str, needle_lower: &str, require_word_boundary: bool) -> bool {
    let lower = haystack.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let nb = needle_lower.as_bytes();
    let mut off = 0;
    while let Some(rel) = lower[off..].find(needle_lower) {
        let pos = off + rel;
        let end = pos + nb.len();
        let quoted_before = pos > 0 && matches!(bytes[pos - 1], b'`' | b'"' | b'\'');
        let quoted_after = end < bytes.len() && matches!(bytes[end], b'`' | b'"' | b'\'');
        if !quoted_before && !quoted_after {
            if !require_word_boundary {
                return true;
            }
            let before_ok =
                pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_');
            let after_ok =
                end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
            if before_ok && after_ok {
                return true;
            }
        }
        off = pos + 1;
    }
    false
}

fn comment_text_has_generated_marker(text: &str) -> bool {
    has_unquoted_marker_ci(text, "do not edit", true)
        || has_unquoted_marker_ci(text, "@generated", true)
        || has_unquoted_marker_ci(text, "<auto-generated", false)
        || has_unquoted_marker_ci(text, "auto-generated", true)
        || has_unquoted_marker_ci(text, "automatically generated", true)
}

fn has_generated_header(data: &[u8], lang: Option<LangId>) -> bool {
    let head = &data[..data.len().min(GENERATED_HEADER_BYTES)];
    let text = String::from_utf8_lossy(head);
    let mut in_block: Option<HeaderBlock> = None;
    let hash_comments = is_hash_comment_lang(lang);

    for (line_idx, raw_line) in text.lines().take(GENERATED_HEADER_LINES).enumerate() {
        let trimmed = raw_line.trim();
        if let Some(kind) = in_block {
            let closer = match kind {
                HeaderBlock::SlashStar => "*/",
                HeaderBlock::Html => "-->",
            };
            if let Some(end) = trimmed.find(closer) {
                if comment_text_has_generated_marker(&trimmed[..end]) {
                    return true;
                }
                in_block = None;
                let after = trimmed[end + closer.len()..].trim();
                if !after.is_empty() && !after.starts_with("//") && !after.starts_with("/*") {
                    break;
                }
            } else if comment_text_has_generated_marker(trimmed) {
                return true;
            }
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }
        if line_idx == 0 && trimmed.starts_with("#!") {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("/*") {
            if let Some(end) = rest.find("*/") {
                if comment_text_has_generated_marker(&rest[..end]) {
                    return true;
                }
                let after = rest[end + 2..].trim();
                if !after.is_empty() && !after.starts_with("//") && !after.starts_with("/*") {
                    break;
                }
            } else {
                if comment_text_has_generated_marker(rest) {
                    return true;
                }
                in_block = Some(HeaderBlock::SlashStar);
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("<!--") {
            if let Some(end) = rest.find("-->") {
                if comment_text_has_generated_marker(&rest[..end]) {
                    return true;
                }
                let after = rest[end + 3..].trim();
                if !after.is_empty() && !after.starts_with("<!--") {
                    break;
                }
            } else {
                if comment_text_has_generated_marker(rest) {
                    return true;
                }
                in_block = Some(HeaderBlock::Html);
            }
            continue;
        }
        let line_comment = if let Some(rest) = trimmed.strip_prefix("//") {
            Some(rest)
        } else if let Some(rest) = trimmed.strip_prefix("--") {
            Some(rest)
        } else if let Some(rest) = trimmed.strip_prefix(';') {
            Some(rest)
        } else if let Some(rest) = trimmed.strip_prefix('%') {
            Some(rest)
        } else if hash_comments && let Some(rest) = trimmed.strip_prefix('#') {
            Some(rest)
        } else {
            None
        };
        if let Some(body) = line_comment {
            if comment_text_has_generated_marker(body) {
                return true;
            }
            continue;
        }
        if is_header_prologue(trimmed) {
            continue;
        }
        break;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Target {
        parse_target(s, &|_| false)
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "speedread-read-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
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

    fn test_engine(dir: &Path) -> Engine {
        Engine::new(
            Workspace::new(vec![dir.to_path_buf()], false, false).unwrap(),
            crate::engine::Config::default(),
        )
    }

    fn batch(e: &Engine, targets: &[&str], budget: usize) -> String {
        read_request(
            e,
            &ReadRequest {
                targets: targets.iter().map(|s| (*s).to_string()).collect(),
                mode: Mode::Full,
                budget: Some(budget),
                numbers: true,
            },
        )
    }

    fn assert_alias_batch(dir: &Path, targets: &[&str]) {
        let e = test_engine(dir);
        let single = batch(&e, &targets[..1], 2500);
        assert!(!single.contains("Output cut"), "{single}");
        assert!(single.contains("last_line"), "{single}");
        let aliases = batch(&e, targets, 2500);
        assert_eq!(aliases, single);
    }

    fn write_batch_fixture(path: &Path) {
        let mut text = "// a moderately sized file for shared budget tests\n".repeat(80);
        text.push_str("fn last_line() {}\n");
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn batch_dedup_path_spellings_preserves_budget() {
        let dir = TempDir::new();
        write_batch_fixture(&dir.path().join("a.rs"));
        assert_alias_batch(dir.path(), &["a.rs", "./a.rs", "a.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn batch_dedup_symlink_preserves_budget() {
        let dir = TempDir::new();
        write_batch_fixture(&dir.path().join("a.rs"));
        std::os::unix::fs::symlink("a.rs", dir.path().join("alias.rs")).unwrap();
        assert_alias_batch(dir.path(), &["alias.rs", "a.rs", "./a.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn batch_dedup_hard_link_preserves_first_path_and_budget() {
        let dir = TempDir::new();
        write_batch_fixture(&dir.path().join("a.rs"));
        std::fs::hard_link(dir.path().join("a.rs"), dir.path().join("alias.rs")).unwrap();
        assert_alias_batch(dir.path(), &["alias.rs", "a.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn batch_dedup_case_variants_on_case_insensitive_filesystems() {
        use std::os::unix::fs::MetadataExt;

        let dir = TempDir::new();
        write_batch_fixture(&dir.path().join("AGENTS.md"));
        let alias = dir.path().join("Agents.md");
        if std::fs::metadata(&alias).is_ok() {
            let first = std::fs::metadata(dir.path().join("AGENTS.md")).unwrap();
            let second = std::fs::metadata(alias).unwrap();
            assert_eq!((first.dev(), first.ino()), (second.dev(), second.ino()));
            assert_alias_batch(dir.path(), &["AGENTS.md", "Agents.md"]);
        }
    }

    #[test]
    fn batch_dedup_keeps_distinct_selections_and_first_seen_order() {
        let dir = TempDir::new();
        std::fs::write(
            dir.path().join("a.rs"),
            "fn foo() {\n    let x = 1;\n}\nfn bar() {\n    let y = 2;\n}\n",
        )
        .unwrap();
        let e = test_engine(dir.path());
        for targets in [
            ["a.rs:4-6", "a.rs:1-3", "./a.rs#L4-L6"],
            ["a.rs#bar", "a.rs#foo", "./a.rs#bar"],
            ["a.rs:4", "a.rs:1", "./a.rs:4:7"],
        ] {
            let expected = format!(
                "{}{}",
                batch(&e, &targets[..1], 2500),
                batch(&e, &targets[1..2], 2500)
            );
            assert_eq!(batch(&e, &targets, 2500), expected);
        }
    }

    #[test]
    fn batch_dedup_keeps_distinct_since_etags() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("a.rs"), "fn foo() {}\n").unwrap();
        let e = test_engine(dir.path());
        let tag = e.load_text(&dir.path().join("a.rs")).unwrap().etag();
        let since = format!("a.rs@{tag:016x}");
        let alias = format!("./a.rs@{tag:016x}");
        let missing = format!("a.rs@{:016x}", tag ^ 1);
        let expected = format!(
            "{}{}{}",
            batch(&e, &[&since], 2500),
            batch(&e, &["a.rs"], 2500),
            batch(&e, &[&missing], 2500),
        );
        assert_eq!(
            batch(&e, &[&since, "a.rs", &missing, &alias], 2500),
            expected
        );
    }

    #[test]
    fn batch_dedup_glob_and_explicit_target_overlap() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("a.rs"), "fn foo() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn bar() {}\n").unwrap();
        let e = test_engine(dir.path());
        assert_eq!(
            batch(&e, &["b.rs", "*.rs", "./a.rs"], 2500),
            batch(&e, &["b.rs", "a.rs"], 2500)
        );
    }

    #[test]
    fn target_syntax() {
        assert_eq!(p("src/a.rs").sel, Sel::Whole);
        assert_eq!(p("src/a.rs:10-20").sel, Sel::Lines(10, Some(20)));
        assert_eq!(p("src/a.rs:10-").sel, Sel::Lines(10, None));
        assert_eq!(p("src/a.rs:42").sel, Sel::Around(42));
        let t = p("src/a.rs:42:7");
        assert_eq!(
            (t.path.as_deref(), t.sel),
            (Some("src/a.rs"), Sel::Around(42))
        );
        assert_eq!(p("src/a.rs#L5-L9").sel, Sel::Lines(5, Some(9)));
        assert_eq!(
            p("src/a.rs#Parser.parse").sel,
            Sel::Symbol("Parser.parse".into())
        );
        let t = p("#parse_header");
        assert_eq!((t.path, t.sel), (None, Sel::Symbol("parse_header".into())));
        let t = p("logs/app.log@0a1b2c3d4e5f6071");
        assert_eq!(
            (t.path.as_deref(), t.since),
            (Some("logs/app.log"), Some(0x0a1b2c3d4e5f6071))
        );
        // Old 8-digit tags are not etags (no silent partial matching).
        assert_eq!(p("logs/app.log@0a1b2c3d").since, None);
        let t = p("node_modules/@types/node/index.d.ts");
        assert_eq!(
            (t.path.as_deref(), t.since),
            (Some("node_modules/@types/node/index.d.ts"), None)
        );
        assert_eq!(p("`src/a.rs`").path.as_deref(), Some("src/a.rs"));
    }

    #[test]
    fn log_signal_classification_and_negated_kv() {
        assert_eq!(
            classify_log_line(b"2026-11-18T10:00:01Z INFO healthy errors=0 failed=0 error=null"),
            LogTier::None
        );
        assert_eq!(
            classify_log_line(b"2026-11-18T10:00:02Z ERROR db connection refused"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"thread 'worker' panicked at src/pool.rs:42"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"Caused by: connection reset by peer"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"ValueError: invalid payload"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"2026-11-18T10:00:03Z WARN slow query 1200ms"),
            LogTier::Warn
        );
        assert_eq!(
            classify_log_line(b"    at com.example.Service.handle(Service.java:88)"),
            LogTier::Frame
        );
        assert_eq!(
            classify_log_line(b"  File \"/app/server.py\", line 42, in run"),
            LogTier::Frame
        );
        assert_eq!(
            classify_log_line(b"  ---> src/main.rs:19:5"),
            LogTier::Frame
        );
        assert_eq!(
            classify_log_line(b"ERROR: null pointer dereference"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"panic: nil pointer dereference"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"ERROR: 0 healthy backends"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(b"ERROR: none of the replicas responded"),
            LogTier::Error
        );
        assert_eq!(
            classify_log_line(br#"{"level":"info","error":null,"failed":false,"timeout_ms":5000}"#),
            LogTier::None
        );
        assert_eq!(
            classify_log_line(b"2026-11-18 INFO error_count=0 timeout=\"30s\" error=\"null\""),
            LogTier::None
        );
        assert_eq!(
            classify_log_line(br#"{"level":"info","error":"connection refused","failed":false}"#),
            LogTier::Error
        );
    }

    #[test]
    fn json_signal_detection_ignores_falsy_error_keys() {
        assert!(!json_elem_has_signal(
            br#"{"id":1,"level":"info","error":null,"failed":false,"error_count":0,"timeout_ms":5000,"timeout":"30s"}"#
        ));
        assert!(!json_elem_has_signal(
            br#"{"id":10,"hasError":false,"isFailed":false,"errorCount":0,"lastError":"","timeout":"500ms"}"#
        ));
        assert!(json_elem_has_signal(
            br#"{"id":11,"hasError":true,"msg":"ok"}"#
        ));
        assert!(json_elem_has_signal(br#"{"id":12,"isFailed":true}"#));
        assert!(json_elem_has_signal(br#"{"id":13,"errorCount":2}"#));
        assert!(json_elem_has_signal(br#"{"id":14,"lastError":"boom"}"#));
        assert!(json_elem_has_signal(
            br#"{"id":2,"level":"error","msg":"charge declined"}"#
        ));
        assert!(json_elem_has_signal(
            br#"{"id":3,"status":"failed","msg":"webhook"}"#
        ));
        assert!(json_elem_has_signal(br#"{"id":4,"error":"disk full"}"#));
        assert!(json_elem_has_signal(br#"{"id":5,"failed":true}"#));
        assert!(json_elem_has_signal(
            br#"{"id":6,"reason":"permission denied"}"#
        ));
        assert!(json_elem_has_signal(br#"{"id":7,"status":"rejected"}"#));
        assert!(json_elem_has_signal(
            br#"{"id":8,"error":{"code":500,"detail":"boom"}}"#
        ));
        assert!(!json_elem_has_signal(br#"{"id":9,"error":{}}"#));
    }

    #[test]
    fn normalize_sig_groups_numeric_variants() {
        let a = normalize_sig(b"2026-11-18T10:00:01Z ERROR req=101 db pool exhausted shard=3");
        let b = normalize_sig(b"2026-11-18T10:05:19Z ERROR req=999 db pool exhausted shard=7");
        let c = normalize_sig(b"2026-11-18T10:06:00Z PANIC worker thread died");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn repeated_identical_targets_dedup_before_cap_and_read_once() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("a.rs"), "pub fn solo() -> i32 { 42 }\n").unwrap();
        let e = test_engine(dir.path());
        let single = batch(&e, &["a.rs"], 2000);
        let repeated = vec!["a.rs"; 250];
        let out = batch(&e, &repeated, 2000);
        assert_eq!(out, single);
        assert_eq!(out.matches("==> a.rs").count(), 1, "{out}");
    }

    #[test]
    fn batch_caps_reject_excess_distinct_targets_and_workspace_symbols() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("a.rs"), "pub fn s0() {}\n").unwrap();
        let e = test_engine(dir.path());

        let too_many: Vec<String> = (0..101).map(|i| format!("f{i}.rs")).collect();
        let out = read_request(
            &e,
            &ReadRequest {
                targets: too_many,
                mode: Mode::Auto,
                budget: Some(4000),
                numbers: true,
            },
        );
        assert!(out.contains("101 targets"), "{out}");
        assert!(out.contains("at most 100"), "{out}");

        let too_many_syms: Vec<String> = (0..17).map(|i| format!("#Sym{i}")).collect();
        let out_syms = read_request(
            &e,
            &ReadRequest {
                targets: too_many_syms,
                mode: Mode::Auto,
                budget: Some(4000),
                numbers: true,
            },
        );
        assert!(out_syms.contains("17 workspace-wide #Symbol"), "{out_syms}");
        assert!(out_syms.contains("at most 16"), "{out_syms}");

        let ok_syms: Vec<String> = (0..16).map(|i| format!("#Sym{i}")).collect();
        let out_ok = read_request(
            &e,
            &ReadRequest {
                targets: ok_syms,
                mode: Mode::Auto,
                budget: Some(4000),
                numbers: true,
            },
        );
        assert!(!out_ok.contains("at most 16"), "{out_ok}");
    }

    #[test]
    fn multi_glob_expansion_caps_total_files_at_max_total_files() {
        let dir = TempDir::new();
        for g in 0..3 {
            let sub = dir.path().join(format!("g{g}"));
            std::fs::create_dir(&sub).unwrap();
            for i in 0..90 {
                std::fs::write(
                    sub.join(format!("f{i:03}.rs")),
                    format!("pub fn f_{g}_{i}() -> usize {{ {i} }}\n"),
                )
                .unwrap();
            }
        }
        let e = Engine::new(
            Workspace::new(vec![dir.path().to_path_buf()], false, false).unwrap(),
            crate::engine::Config {
                max_budget: 200_000,
                ..crate::engine::Config::default()
            },
        );
        let out = read_request(
            &e,
            &ReadRequest {
                targets: vec!["g0/*.rs".into(), "g1/*.rs".into(), "g2/*.rs".into()],
                mode: Mode::Full,
                budget: Some(200_000),
                numbers: true,
            },
        );
        assert_eq!(out.matches("==> g").count(), MAX_TOTAL_FILES, "{out}");
        assert!(out.contains("70 more files match"), "{out}");
        assert!(out.contains("at most 200 files per read"), "{out}");
    }

    #[test]
    fn fit_fair_share_prioritizes_explicit_tier2_and_tier1_over_tier0() {
        let dir = TempDir::new();
        let mut big = String::new();
        for i in 1..=60 {
            big.push_str(&format!(
                "/// Computes the adjusted value for entry {i:03}.\npub fn explicit_line_{i:03}(input: usize) -> usize {{\n    input + {i}\n}}\n"
            ));
        }
        std::fs::write(dir.path().join("explicit.rs"), &big).unwrap();
        for i in 0..20 {
            std::fs::write(
                dir.path().join(format!("small_{i:02}.rs")),
                format!(
                    "pub fn small_a_{i}() {{}}\npub fn small_b_{i}() {{}}\npub fn small_c_{i}() {{}}\n"
                ),
            )
            .unwrap();
        }
        let e = test_engine(dir.path());

        let mut first_order: Vec<String> = vec!["explicit.rs:1-40".into()];
        first_order.extend((0..20).map(|i| format!("small_{i:02}.rs")));
        let mut last_order: Vec<String> = (0..20).map(|i| format!("small_{i:02}.rs")).collect();
        last_order.push("explicit.rs:1-40".into());

        for targets in [first_order, last_order] {
            let out = read_request(
                &e,
                &ReadRequest {
                    targets,
                    mode: Mode::Auto,
                    budget: Some(900),
                    numbers: true,
                },
            );
            assert!(
                out.contains("==> explicit.rs:1-40"),
                "tier=2 explicit range was omitted under tight budget:\n{out}"
            );
            assert!(
                out.contains("explicit_line_010"),
                "tier=2 explicit range was truncated prematurely:\n{out}"
            );
            let small_rendered = out.matches("==> small_").count();
            assert!(
                small_rendered < 20,
                "expected tier=0 files to yield under tight budget (got {small_rendered}/20):\n{out}"
            );
            if let Some(omitted_line) = out
                .lines()
                .find(|l| l.contains("omitted to fit the budget"))
            {
                assert!(
                    !omitted_line.contains("explicit.rs"),
                    "tier=2 explicit target must not appear in omitted summary: {omitted_line}"
                );
            }
        }

        let ctx = Ctx {
            e: &e,
            mode: Mode::Auto,
        };
        let mut items: Vec<Item> = (0..20)
            .map(|i| {
                let p = dir.path().join(format!("small_{i:02}.rs"));
                let src = e.load_text(&p).unwrap();
                ctx.whole_item(src, format!("small_{i:02}.rs"), None, 0)
            })
            .collect();
        let explicit_src = e.load_text(&dir.path().join("explicit.rs")).unwrap();
        items.push(ctx.lines_item(explicit_src, "explicit.rs".into(), 1, Some(40)));
        fit(&e, &mut items, 700, true);
        let tier2 = items.last().unwrap();
        assert_eq!(tier2.tier, 2);
        assert_ne!(
            tier2.limit,
            Some(0),
            "tier=2 explicit range must never be omitted ahead of tier=0 items"
        );
        let omitted_tier0 = items[..20].iter().filter(|it| it.limit == Some(0)).count();
        assert!(
            omitted_tier0 > 0,
            "expected tier=0 items to be omitted first under tight budget"
        );

        let mut huge_last: Vec<String> = (0..20).map(|i| format!("small_{i:02}.rs")).collect();
        huge_last.push("explicit.rs:1-200".into());
        let huge_out = read_request(
            &e,
            &ReadRequest {
                targets: huge_last,
                mode: Mode::Auto,
                budget: Some(400),
                numbers: true,
            },
        );
        assert!(huge_out.contains("==> explicit.rs:1-200"), "{huge_out}");
        assert!(huge_out.contains("explicit_line_001"), "{huge_out}");
        assert!(
            !huge_out.contains("==> small_"),
            "tier=0 files should not render ahead of an overflowing tier=2 range:\n{huge_out}"
        );

        let mut sym_targets: Vec<String> = (0..20).map(|i| format!("small_{i:02}.rs")).collect();
        sym_targets.push("explicit.rs#explicit_line_001".into());
        let sym_out = read_request(
            &e,
            &ReadRequest {
                targets: sym_targets,
                mode: Mode::Auto,
                budget: Some(300),
                numbers: true,
            },
        );
        assert!(
            sym_out.contains("explicit_line_001"),
            "tier=1 symbol was omitted ahead of tier=0 files:\n{sym_out}"
        );
    }

    fn etag_in(out: &str, name: &str) -> String {
        let i = out
            .find(name)
            .unwrap_or_else(|| panic!("{name} not in:\n{out}"));
        let at = out[i..].find('@').unwrap() + i + 1;
        out[at..at + 16].to_string()
    }

    fn read_one(e: &Engine, target: &str, mode: Mode) -> String {
        read_request(
            e,
            &ReadRequest {
                targets: vec![target.to_string()],
                mode,
                budget: Some(8000),
                numbers: true,
            },
        )
    }

    #[test]
    fn etag_cosmetic_reformat_avoids_full_file_dump() {
        let dir = TempDir::new();
        let path = dir.path().join("lib.rs");
        let mut ugly = String::new();
        let mut formatted = String::new();
        for i in 0..20 {
            ugly.push_str(&format!(
                "pub fn f{i}(a:i32,b:i32)->i32{{\nlet c=a+b+{i};\nc*2\n}}\n"
            ));
            formatted.push_str(&format!(
                "/// Doc {i}.\npub fn f{i}(a: i32, b: i32) -> i32 {{\n    // step\n    let c = a + b + {i};\n    c * 2\n}}\n"
            ));
        }
        std::fs::write(&path, &ugly).unwrap();
        let e = test_engine(dir.path());
        let first = read_one(&e, "lib.rs", Mode::Auto);
        let tag = etag_in(&first, "lib.rs");

        std::fs::write(&path, &formatted).unwrap();
        let out = read_one(&e, &format!("lib.rs@{tag}"), Mode::Auto);
        assert!(
            out.contains(&format!("(was @{tag}): formatting/comments only (")),
            "{out}"
        );
        assert!(out.contains("0 semantic changes)"), "{out}");
        assert!(!out.contains("@@"), "{out}");
        assert!(!out.contains("full file is smaller"), "{out}");
        assert!(!out.contains("let c = a + b"), "{out}");

        let tag2 = etag_in(&out, "lib.rs");
        std::fs::write(&path, format!("{formatted}// trailing note\n")).unwrap();
        let appended_comment = read_one(&e, &format!("lib.rs@{tag2}"), Mode::Auto);
        assert!(
            appended_comment.contains("formatting/comments only (+1 -0, 0 semantic changes)"),
            "{appended_comment}"
        );
    }

    #[test]
    fn etag_python_indent_and_directive_comments_are_structural() {
        let dir = TempDir::new();
        let e = test_engine(dir.path());

        let py = dir.path().join("app.py");
        let mut py_src = String::from(
            "def calc(x):\n    if x > 0:\n        y = x + 1\n        return y\n    return 0\n",
        );
        for i in 0..15 {
            py_src.push_str(&format!("\ndef keep_{i}(v):\n    return v + {i}\n"));
        }
        std::fs::write(&py, &py_src).unwrap();
        let tag_py = etag_in(&read_one(&e, "app.py", Mode::Auto), "app.py");
        std::fs::write(&py, py_src.replace("        return y\n", "    return y\n")).unwrap();
        let out_py = read_one(&e, &format!("app.py@{tag_py}"), Mode::Auto);
        assert!(
            out_py.contains("calc [1-5]: body changed, signature unchanged"),
            "{out_py}"
        );
        assert!(!out_py.contains("formatting/comments only"), "{out_py}");

        let tag_py2 = etag_in(&out_py, "app.py");
        let cur_py = std::fs::read_to_string(&py).unwrap();
        std::fs::write(
            &py,
            cur_py.replace("return 0\n", "return 0  # noqa: E501\n"),
        )
        .unwrap();
        let out_noqa = read_one(&e, &format!("app.py@{tag_py2}"), Mode::Auto);
        assert!(
            out_noqa.contains("calc [1-5]: body changed, signature unchanged"),
            "{out_noqa}"
        );
        assert!(!out_noqa.contains("formatting/comments only"), "{out_noqa}");

        let ts = dir.path().join("mod.ts");
        let mut ts_src =
            String::from("export function parse(x: any): number {\n  return x.val;\n}\n");
        for i in 0..15 {
            ts_src.push_str(&format!(
                "\nexport function helper{i}(n: number): number {{\n  return n + {i};\n}}\n"
            ));
        }
        std::fs::write(&ts, &ts_src).unwrap();
        let tag_ts = etag_in(&read_one(&e, "mod.ts", Mode::Auto), "mod.ts");
        std::fs::write(
            &ts,
            ts_src.replace("  return x.val;\n", "  // @ts-ignore\n  return x.val;\n"),
        )
        .unwrap();
        let out_ts = read_one(&e, &format!("mod.ts@{tag_ts}"), Mode::Auto);
        assert!(
            out_ts.contains("parse [1-4]: body changed, signature unchanged"),
            "{out_ts}"
        );
        assert!(!out_ts.contains("formatting/comments only"), "{out_ts}");
    }

    #[test]
    fn etag_mixed_cosmetic_rename_and_import_outline() {
        let dir = TempDir::new();
        let e = test_engine(dir.path());
        let path = dir.path().join("lib.rs");
        let mut src = String::from(
            "use std::io;\n\npub fn alpha(x: i32) -> i32 {\n    x+1\n}\n\npub fn beta(x: i32) -> i32 {\n    x + 2\n}\n\npub fn old_exact(a: i32, b: i32) -> i32 {\n    let s = a + b;\n    s * 2\n}\n\npub fn old_fuzzy(a: i32, b: i32) -> i32 {\n    let sum = a + b;\n    let doubled = sum * 2;\n    let clamped = doubled.min(100);\n    clamped + 1\n}\n\npub fn parse_port(s: &str) -> Option<u16> {\n    s.trim().parse::<u16>().ok()\n}\n",
        );
        for i in 0..20 {
            src.push_str(&format!("\npub fn pad_{i}() -> i32 {{\n    {i}\n}}\n"));
        }
        std::fs::write(&path, &src).unwrap();
        let tag1 = etag_in(&read_one(&e, "lib.rs", Mode::Auto), "lib.rs");

        let v2 = src
            .replace("    x+1\n", "    // spaced\n    x + 1\n")
            .replace("    x + 2\n", "    x * 2\n")
            .replace("pub fn old_exact(", "pub fn new_exact(")
            .replace("pub fn old_fuzzy(", "pub fn new_fuzzy(")
            .replace("doubled.min(100)", "doubled.min(200)")
            .replace(
                "pub fn parse_port(s: &str) -> Option<u16> {\n    s.trim().parse::<u16>().ok()\n}",
                "pub fn format_ms(ms: u64) -> String {\n    format!(\"{ms}ms\")\n}",
            );
        std::fs::write(&path, &v2).unwrap();
        let out_mix = read_one(&e, &format!("lib.rs@{tag1}"), Mode::Auto);
        assert!(
            out_mix.contains("alpha [3-6]: formatting/comments only"),
            "{out_mix}"
        );
        assert!(
            out_mix.contains("beta [8-10]: body changed, signature unchanged"),
            "{out_mix}"
        );
        assert!(
            out_mix.contains("old_exact -> new_exact [12-15]: renamed\n"),
            "{out_mix}"
        );
        assert!(
            out_mix.contains("old_fuzzy -> new_fuzzy [17-22]: renamed + body changed\n"),
            "{out_mix}"
        );
        assert!(out_mix.contains("format_ms [24-26]: added"), "{out_mix}");
        assert!(out_mix.contains("parse_port: removed"), "{out_mix}");

        let tag2 = etag_in(&out_mix, "lib.rs");
        let v3 = format!("use std::collections::HashMap;\n{v2}");
        std::fs::write(&path, &v3).unwrap();
        let out_imp_outline = read_one(&e, &format!("lib.rs@{tag2}"), Mode::Outline);
        assert!(
            out_imp_outline.contains("imports [1-1]: changed"),
            "{out_imp_outline}"
        );
        assert!(!out_imp_outline.contains("@@"), "{out_imp_outline}");
        assert!(
            out_imp_outline.contains("hunks omitted for mode=outline"),
            "{out_imp_outline}"
        );
    }

    #[test]
    fn generated_file_badge_path_and_header_detection() {
        let dir = TempDir::new();
        let e = test_engine(dir.path());

        std::fs::write(
            dir.path().join("api.pb.go"),
            "package api\n\ntype Msg struct {\n\tId int\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("banner.go"),
            "// Code generated by protoc. DO NOT EDIT.\npackage banner\n\nfunc Foo() int { return 1 }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("schema.ts"),
            "/* eslint-disable */\n/**\n * @generated\n */\nexport interface Row { id: string; }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("hand.rs"),
            "//! Detects `@generated` and \"DO NOT EDIT\" markers.\npub fn normal() -> &'static str {\n    \"// Code generated by protoc. DO NOT EDIT.\"\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("raw_test.rs"),
            "const FIXTURE: &str = r#\"\n// Code generated by protoc. DO NOT EDIT.\n\"#;\npub fn fixture() -> &'static str { FIXTURE }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("README.md"),
            "# AUTO-GENERATED files\n\nFiles with DO NOT EDIT or @generated.\n",
        )
        .unwrap();

        let pb_out = read_one(&e, "api.pb.go", Mode::Auto);
        assert!(pb_out.contains(", generated)"), "{pb_out}");
        let banner_out = read_one(&e, "banner.go", Mode::Auto);
        assert!(banner_out.contains(", generated)"), "{banner_out}");
        let schema_out = read_one(&e, "schema.ts", Mode::Auto);
        assert!(schema_out.contains(", generated)"), "{schema_out}");

        let hand_out = read_one(&e, "hand.rs", Mode::Auto);
        assert!(!hand_out.contains(", generated"), "{hand_out}");
        let raw_out = read_one(&e, "raw_test.rs", Mode::Auto);
        assert!(!raw_out.contains(", generated"), "{raw_out}");
        let md_out = read_one(&e, "README.md", Mode::Auto);
        assert!(!md_out.contains(", generated"), "{md_out}");

        assert!(is_generated_path(Path::new("types.generated.ts")));
        assert!(is_generated_path(Path::new("client.gen.go")));
        assert!(is_generated_path(Path::new("model.g.dart")));
        assert!(is_generated_path(Path::new("Form1.Designer.cs")));
        assert!(is_generated_path(Path::new("service_pb2.py")));
        assert!(!is_generated_path(Path::new("code_gen.py")));
        assert!(!is_generated_path(Path::new("global.d.ts")));

        assert!(has_generated_header(
            b"// <auto-generated>\nnamespace Foo {}\n",
            Some(LangId::CSharp)
        ));
        assert!(has_generated_header(
            b"# Generated by protoc. DO NOT EDIT!\nx = 1\n",
            Some(LangId::Python)
        ));
        assert!(!has_generated_header(
            b"# DO NOT EDIT\nlocal x = 1\n",
            Some(LangId::Lua)
        ));
        assert!(!has_generated_header(
            b"# DO NOT EDIT\nlocal x: number = 1\n",
            Some(LangId::Luau)
        ));
        assert!(!has_generated_header(
            format!("{}// DO NOT EDIT\n", "let x = 1;\n".repeat(65)).as_bytes(),
            Some(LangId::Rust)
        ));
    }

    #[test]
    fn outline_interrupted_by_request_limit_message() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("a.rs"), "pub fn work() -> i32 { 1 }\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "plain text\n").unwrap();
        let e = test_engine(dir.path());
        e.limits.cancel();

        let sym_out = read_one(&e, "a.rs#work", Mode::Auto);
        assert!(
            sym_out.contains("symbol outline interrupted by request limit"),
            "{sym_out}"
        );
        assert!(
            !sym_out.contains("no symbol index for this file type"),
            "{sym_out}"
        );

        let outline_out = read_one(&e, "a.rs", Mode::Outline);
        assert!(
            outline_out.contains("symbol outline interrupted by request limit"),
            "{outline_out}"
        );
        assert!(
            !outline_out.contains("no outline for this file type"),
            "{outline_out}"
        );

        let txt_sym = read_one(&e, "notes.txt#work", Mode::Auto);
        assert!(
            txt_sym.contains("no symbol index for this file type"),
            "{txt_sym}"
        );
        let txt_outline = read_one(&e, "notes.txt", Mode::Outline);
        assert!(
            txt_outline.contains("no outline for this file type"),
            "{txt_outline}"
        );
    }

    #[test]
    fn etag_markdown_and_json_edits_never_marked_cosmetic_only() {
        let dir = TempDir::new();
        let e = test_engine(dir.path());

        let md = dir.path().join("README.md");
        std::fs::write(&md, "# Title\n\npara one\n\n## Next\n\npara two\n").unwrap();
        let md_tag = etag_in(&read_one(&e, "README.md", Mode::Auto), "README.md");
        std::fs::write(&md, "# Title\n\n\npara one\n\n## Next\n\npara two\n").unwrap();
        let md_out = read_one(&e, &format!("README.md@{md_tag}"), Mode::Auto);
        assert!(!md_out.contains("formatting/comments only"), "{md_out}");

        let js = dir.path().join("cfg.json");
        std::fs::write(&js, "{\n  \"a\": 1,\n  \"b\": 2\n}\n").unwrap();
        let js_tag = etag_in(&read_one(&e, "cfg.json", Mode::Auto), "cfg.json");
        std::fs::write(&js, "{\n    \"a\": 1,\n    \"b\": 2\n}\n").unwrap();
        let js_out = read_one(&e, &format!("cfg.json@{js_tag}"), Mode::Auto);
        assert!(!js_out.contains("formatting/comments only"), "{js_out}");
    }
}
