//! The `search` tool and workspace-wide definition lookup.
//!
//! ripgrep's matcher and searcher run on the macOS walker's threads. Hits are
//! grouped under their innermost enclosing symbol, so an agent can go
//! straight from a hit to `read path#symbol` — or ask for `output=symbols`
//! and get those bodies in the same call. `output=auto` is one or the other:
//! [`resolve_auto`] inlines only when [`choose_auto`] says the bodies fit.

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use parking_lot::Mutex;
use rayon::prelude::*;

use crate::context::{self, ScopeIndex};
use crate::engine::Engine;
use crate::lang::LangId;
use crate::outline::{Kind, Outline, SpanKind, split_segments};
use crate::render::{self, push_num};
use crate::source::Source;
use crate::util::{plural, thousands};
use crate::walk::{self, WalkOpts};
use crate::workspace::PathError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Output {
    /// Matching lines grouped by file and enclosing symbol.
    #[default]
    Matches,
    /// Full source of every symbol containing a match.
    Symbols,
    /// Paths with match counts only.
    Files,
    /// Matching lines plus the header lines of the syntax that encloses
    /// them (loops, conditions, match arms …).
    Scopes,
    /// [`Matches`] or [`Symbols`], chosen by [`choose_auto`]. Not the default.
    Auto,
}

/// `output=symbols` inlines a body only when `end - start` is at most this.
/// The same cap decides which bodies `output=auto` counts toward the budget.
pub const SYMBOL_INLINE_MAX_SPAN: u32 = 200;

/// Shipped `output=auto` policy, from the sweep in
/// `evals/search_output_eval.py` (docs/specs/09-adaptive-search-output.md).
/// N=3 is the smallest count that inlines the tasks where inlining is cheaper.
/// K=25 is the conservative end of a tie: on that set every K from 25 to 100
/// made the same choices, and no task had 3 or fewer symbols whose bodies sat
/// between 25% and 100% of the budget.
pub const AUTO_MAX_SYMBOLS: usize = 3;
pub const AUTO_BUDGET_PERCENT: usize = 25;

/// What one search found, in the units [`choose_auto`] compares to the budget.
///
/// Token fields are [`Engine::estimate`] of the text `output=symbols` would
/// emit (the same counter [`Engine::enforce_budget`] cuts with), not a
/// client tokenizer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoCensus {
    /// Enclosing symbols of hit lines, including ones too long to inline.
    pub distinct: usize,
    /// Symbols `output=symbols` would inline (`span <= SYMBOL_INLINE_MAX_SPAN`).
    pub inlineable: usize,
    /// Numbered source lines of those inlined bodies, without file or symbol headers.
    pub body_tokens: usize,
    /// The full symbols-mode answer: preamble, headers, bodies, hit lines.
    pub response_tokens: usize,
    /// A file's symbols-mode rendering hit its per-file cap and dropped a later hit.
    pub per_file_overflow: bool,
    /// Every hit file was priced. An early exit is not complete.
    pub complete: bool,
}

/// Thresholds for [`choose_auto`]. `budget_percent` is K in "bodies within K% of the budget".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoPolicy {
    pub max_symbols: usize,
    pub budget_percent: usize,
}

/// Which concrete rendering `output=auto` collapses to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoChoice {
    /// Render with [`Output::Symbols`].
    Inline,
    /// Render with [`Output::Matches`].
    Matches,
}

impl AutoPolicy {
    /// The pair linked from the design note. Overridable for the sweep via
    /// `SPEEDREAD_AUTO_N` and `SPEEDREAD_AUTO_K` (not a supported flag).
    pub fn shipped() -> AutoPolicy {
        AutoPolicy {
            max_symbols: env_usize("SPEEDREAD_AUTO_N", AUTO_MAX_SYMBOLS),
            budget_percent: env_usize("SPEEDREAD_AUTO_K", AUTO_BUDGET_PERCENT).min(100),
        }
    }
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// `SPEEDREAD_AUTO_CENSUS=1` prices every hit file and prints one stderr line.
/// The choice still uses [`AutoPolicy::shipped`]; the print is the sweep's input.
fn census_probe() -> bool {
    std::env::var_os("SPEEDREAD_AUTO_CENSUS").is_some_and(|v| v == "1")
}

/// Inline only when the symbols-mode answer would show every inlined body
/// without the budget cutter or the per-file cap dropping one.
///
/// `body_tokens * 100 <= budget * K` is the tuned gate. `response_tokens <= budget`
/// is the existing budget contract: [`Engine::enforce_budget`] would otherwise
/// clip the tail (it allows budget + 5%, which this check does not spend).
pub fn choose_auto(c: &AutoCensus, budget_tokens: usize, p: AutoPolicy) -> AutoChoice {
    if !c.complete || c.per_file_overflow || c.inlineable == 0 || c.distinct > p.max_symbols {
        return AutoChoice::Matches;
    }
    if c.body_tokens.saturating_mul(100) > budget_tokens.saturating_mul(p.budget_percent) {
        return AutoChoice::Matches;
    }
    if c.response_tokens > budget_tokens {
        return AutoChoice::Matches;
    }
    AutoChoice::Inline
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Case {
    /// Case-insensitive unless the pattern has an uppercase letter.
    #[default]
    Smart,
    Sensitive,
    Insensitive,
}

/// A loaded file and its outline, prepared for rendering.
pub type DefHit = (Arc<Source>, Arc<Outline>, usize);

pub struct SearchRequest {
    pub pattern: String,
    pub paths: Vec<String>,
    pub globs: Vec<String>,
    pub literal: bool,
    pub word: bool,
    pub case: Case,
    pub context: usize,
    pub output: Output,
    pub budget: Option<usize>,
    pub max_matches: usize,
    pub ast: bool,
    pub lang: Option<String>,
    pub code_only: bool,
}

#[derive(Clone)]
pub(crate) struct Hit {
    pub(crate) line: u32,
    /// The line, or its first [`KEEP_LINE`] bytes when it is longer.
    pub(crate) text: Vec<u8>,
    pub(crate) is_match: bool,
    /// For a line longer than [`KEEP_LINE`]: the part shown around the match.
    pub(crate) long: Option<Box<Window>>,
}

/// The shown part of a long line; `before`/`after` say text was cut there.
#[derive(Clone)]
pub(crate) struct Window {
    text: Vec<u8>,
    before: bool,
    after: bool,
}

/// Longest line a text search buffers, per worker thread. A file with a
/// longer line is searched up to that line and reported (see
/// [`crate::walk::Limits::long_line`]): unbounded, one 200 MiB line costs
/// 200 MiB on every thread that meets it, kept for the life of the server.
pub(crate) const MAX_LINE_BYTES: usize = 4 << 20;

/// Bytes of a hit line kept: more than text output shows (a 300-byte
/// window) or JSON output carries (1,000 bytes).
const KEEP_LINE: usize = 4096;

/// The 300 bytes of a long line shown: from 100 before its first match.
fn window(text: &[u8], matcher: &RegexMatcher) -> (usize, usize) {
    let pos = matcher
        .find(text)
        .ok()
        .flatten()
        .map(|m| m.start())
        .unwrap_or(0);
    let start = pos.saturating_sub(100);
    (start, (start + 300).min(text.len()))
}

impl Hit {
    /// A hit for `full`, holding a bounded part of it however long it is.
    pub(crate) fn new(line: u32, full: &[u8], is_match: bool, matcher: &RegexMatcher) -> Hit {
        if full.len() <= KEEP_LINE {
            return Hit {
                line,
                text: full.to_vec(),
                is_match,
                long: None,
            };
        }
        let (start, end) = window(full, matcher);
        Hit {
            line,
            text: full[..KEEP_LINE].to_vec(),
            is_match,
            long: Some(Box::new(Window {
                text: full[start..end].to_vec(),
                before: start > 0,
                after: end < full.len(),
            })),
        }
    }
}

pub(crate) struct FileHits {
    pub(crate) path: PathBuf,
    pub(crate) hits: Vec<Hit>,
    pub(crate) matches: usize,
}

pub(crate) const MAX_HITS_PER_FILE: usize = 400;
/// Larger files are shown without enclosing-symbol grouping.
pub(crate) const MAX_GROUP_BYTES: usize = 1 << 20;

struct Collect<'a> {
    hits: Vec<Hit>,
    matches: usize,
    matcher: &'a RegexMatcher,
}
impl Sink for Collect<'_> {
    type Error = io::Error;

    fn matched(&mut self, _s: &Searcher, m: &SinkMatch<'_>) -> Result<bool, io::Error> {
        self.matches += 1;
        if self.hits.len() < MAX_HITS_PER_FILE {
            let line = m.line_number().unwrap_or(0) as u32;
            // Multi-line matches are not enabled; take the first line.
            let bytes = m.bytes();
            let end = memchr::memchr(b'\n', bytes).unwrap_or(bytes.len());
            self.hits
                .push(Hit::new(line, trim_cr(&bytes[..end]), true, self.matcher));
        }
        Ok(true)
    }

    fn context(&mut self, _s: &Searcher, c: &SinkContext<'_>) -> Result<bool, io::Error> {
        if self.hits.len() < MAX_HITS_PER_FILE {
            let line = c.line_number().unwrap_or(0) as u32;
            let bytes = c.bytes();
            let end = memchr::memchr(b'\n', bytes).unwrap_or(bytes.len());
            self.hits
                .push(Hit::new(line, trim_cr(&bytes[..end]), false, self.matcher));
        }
        Ok(true)
    }
}

/// Did a search stop because a line exceeds [`MAX_LINE_BYTES`]?
pub(crate) fn line_too_long(err: &io::Error) -> bool {
    err.to_string().contains("allocation limit")
}

/// Does `path` have a line matching `m`? Used to pick the files worth
/// parsing, so a line too long for the line-by-line search must not hide
/// what follows it: a file small enough to parse is then matched whole,
/// which costs its size once and no more. (Calling every such file a
/// match instead had each symbol lookup parse every minified bundle and
/// one-line data file in the tree, whatever the name.) A larger one counts
/// as a match; the search that reads it says where it stopped.
pub(crate) fn file_has(m: &RegexMatcher, path: &Path) -> bool {
    let mut found = false;
    // `sinks::Bytes` requires line numbers.
    let res = with_searcher(0, |s| {
        s.search_path(
            m,
            path,
            grep_searcher::sinks::Bytes(|_, _| {
                found = true;
                Ok(false)
            }),
        )
    });
    if found || !res.is_err_and(|e| line_too_long(&e)) {
        return found;
    }
    let parseable =
        std::fs::metadata(path).is_ok_and(|md| md.len() <= crate::source::MAX_PARSE as u64);
    if !parseable {
        return true;
    }
    // The pattern cannot match across a line break, so the whole file is
    // as good a haystack as its lines.
    std::fs::read(path).is_ok_and(|data| !matches!(m.find(&data), Ok(None)))
}

fn trim_cr(b: &[u8]) -> &[u8] {
    b.strip_suffix(b"\r").unwrap_or(b)
}

thread_local! {
    static SEARCHER: RefCell<Option<(usize, Searcher)>> = const { RefCell::new(None) };
}

fn with_searcher<R>(context: usize, f: impl FnOnce(&mut Searcher) -> R) -> R {
    SEARCHER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().is_none_or(|(c, _)| *c != context) {
            let s = SearcherBuilder::new()
                .line_number(true)
                .before_context(context)
                .after_context(context)
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .heap_limit(Some(MAX_LINE_BYTES))
                .build();
            *slot = Some((context, s));
        }
        f(&mut slot.as_mut().unwrap().1)
    })
}

/// Extensions that are never worth opening for a text search.
fn skip_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "icns"
            | "heic"
            | "tiff"
            | "bmp"
            | "pdf"
            | "zip"
            | "gz"
            | "tgz"
            | "xz"
            | "bz2"
            | "zst"
            | "7z"
            | "rar"
            | "dmg"
            | "pkg"
            | "a"
            | "o"
            | "so"
            | "dylib"
            | "rlib"
            | "wasm"
            | "class"
            | "jar"
            | "mp3"
            | "mp4"
            | "mov"
            | "wav"
            | "aiff"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "sqlite"
            | "db"
            | "car"
            | "nib"
            | "mlmodel"
            | "pyc"
            | "exe"
            | "dll"
            | "bin"
            | "psd"
            | "sketch"
    )
}

pub(crate) fn build_matcher(req: &SearchRequest) -> Result<RegexMatcher, String> {
    let mut b = RegexMatcherBuilder::new();
    b.line_terminator(Some(b'\n'))
        .fixed_strings(req.literal)
        .word(req.word);
    match req.case {
        Case::Smart => {
            b.case_smart(true);
        }
        Case::Insensitive => {
            b.case_insensitive(true);
        }
        Case::Sensitive => {}
    }
    b.build(&req.pattern).map_err(|err| {
        let msg = err.to_string();
        let first = msg.lines().last().unwrap_or(&msg).trim().to_string();
        format!(
            "Invalid regex /{}/: {first}. Pass literal=true to search for the exact text.\n",
            req.pattern
        )
    })
}

/// The matcher that windows long hit lines: the regex itself, or for a
/// structural search its literal word (the pattern is not a regex).
pub(crate) fn line_matcher(req: &SearchRequest) -> Result<RegexMatcher, String> {
    if !req.ast {
        return build_matcher(req);
    }
    let lit = crate::structural::literal(&req.pattern).unwrap_or(&req.pattern);
    crate::structural::literal_matcher(lit).map_err(|e| format!("{e}\n"))
}

pub(crate) struct Scan {
    pub(crate) files: Vec<FileHits>,
    pub(crate) searched: usize,
    pub(crate) stopped: bool,
}

/// Is this entry one a text search reads?
fn searchable(entry: &walk::Entry) -> bool {
    !entry.dataless && !skip_ext(&entry.path) && entry.size <= crate::source::MAX_IN_MEMORY * 4
}

pub(crate) fn scan(
    e: &Engine,
    roots: &[PathBuf],
    globs: &[String],
    matcher: &RegexMatcher,
    context: usize,
    max_matches: usize,
) -> Scan {
    scan_in(e, roots, globs, None, matcher, context, max_matches)
}

/// [`scan`] over files already found to match, instead of walking for them.
pub(crate) fn scan_files(
    e: &Engine,
    files: &[PathBuf],
    matcher: &RegexMatcher,
    context: usize,
    max_matches: usize,
) -> Scan {
    scan_in(e, &[], &[], Some(files), matcher, context, max_matches)
}

/// A whole-word pattern for any of `names`: `\b` only where a name itself
/// starts or ends with a word character (Ruby `valid?`, ObjC selectors).
pub(crate) fn word_pattern(names: &[String]) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    // One spelling per set of names, so the same question is recognised
    // however the names were collected.
    let mut names: Vec<&String> = names.iter().collect();
    names.sort();
    names.dedup();
    names
        .iter()
        .map(|n| {
            format!(
                "{}{}{}",
                if n.starts_with(is_word) { r"\b" } else { "" },
                regex_escape(n),
                if n.ends_with(is_word) { r"\b" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// The files under `root` that mention one of `names` as a whole word.
///
/// One walk per request and name set: the list is kept with the request, so
/// looking up a definition, its namesakes and its call sites reads the tree
/// once rather than three times. The list stops at [`walk::MAX_MENTIONS`]
/// files (or at a limit) and then says it is not complete.
pub(crate) fn mentions(e: &Engine, root: &Path, names: &[String]) -> Option<walk::Mentions> {
    let pattern = word_pattern(names);
    // A lookup of definitions alone reads only files that can hold one.
    let code_only = !e.limits.wants_all_mentions();
    if let Some(m) = e.limits.mentions(root, &pattern)
        && (code_only || !m.code_only)
    {
        return Some(m);
    }
    let wanted = |entry: &walk::Entry| {
        searchable(entry)
            && (!code_only
                || (entry.size <= crate::source::MAX_PARSE as u64
                    && crate::lang::detect(&entry.path, b"").is_some()))
    };
    let matcher = RegexMatcherBuilder::new()
        .line_terminator(Some(b'\n'))
        .build(&pattern)
        .ok()?;
    let out = Mutex::new(Vec::new());
    let full = AtomicBool::new(false);
    let before = e.limits.events();
    if root.is_file() {
        if file_has(&matcher, root) {
            out.lock().push(root.to_path_buf());
        }
    } else {
        let _ = walk::walk(root, &e.walk_opts(), |entry| {
            if !wanted(&entry) || !file_has(&matcher, &entry.path) {
                return true;
            }
            let mut found = out.lock();
            found.push(entry.path);
            if found.len() >= walk::MAX_MENTIONS {
                full.store(true, Ordering::Relaxed);
                return false;
            }
            true
        });
    }
    let mut files = out.into_inner();
    files.sort_unstable_by(|a, b| {
        use std::os::unix::ffi::OsStrExt;
        a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes())
    });
    let m = walk::Mentions {
        files: Arc::new(files),
        complete: !full.load(Ordering::Relaxed) && e.limits.events() == before,
        code_only,
    };
    e.limits.remember_mentions(root, &pattern, m.clone());
    Some(m)
}

/// The files among those mentioning `names` whose outlines are worth
/// parsing for a definition: a known language, a parseable size and, when
/// there are many, a definition-looking line. At most
/// [`walk::MAX_CANDIDATES`]; cutting the list short is reported.
pub(crate) fn definition_candidates(e: &Engine, root: &Path, names: &[String]) -> Vec<PathBuf> {
    let Some(m) = mentions(e, root, names) else {
        return Vec::new();
    };
    let mut candidates: Vec<PathBuf> = m
        .files
        .iter()
        .filter(|p| crate::lang::detect(p, b"").is_some())
        .cloned()
        .collect();
    prefilter_definitions(&mut candidates, names);
    candidates.retain(|p| {
        std::fs::metadata(p).is_ok_and(|md| md.len() <= crate::source::MAX_PARSE as u64)
    });
    // A walk stopped by a limit has said so itself; a list that filled up
    // has not.
    if m.files.len() >= walk::MAX_MENTIONS || candidates.len() > walk::MAX_CANDIDATES {
        e.limits.mark(walk::Stop::Candidates);
    }
    candidates.truncate(walk::MAX_CANDIDATES);
    candidates
}

fn scan_in(
    e: &Engine,
    roots: &[PathBuf],
    globs: &[String],
    known: Option<&[PathBuf]>,
    matcher: &RegexMatcher,
    context: usize,
    max_matches: usize,
) -> Scan {
    let out = Mutex::new(Vec::new());
    let total = AtomicUsize::new(0);
    let searched = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let search_one = |path: &Path| {
        searched.fetch_add(1, Ordering::Relaxed);
        let mut sink = Collect {
            hits: Vec::new(),
            matches: 0,
            matcher,
        };
        let res = with_searcher(context, |s| s.search_path(matcher, path, &mut sink));
        // A line over the limit ends the file's search there: what came
        // before it counts, and the request says the file was cut short.
        let long = res.as_ref().is_err_and(line_too_long);
        if long {
            e.limits.long_line(path);
        }
        if (res.is_ok() || long) && sink.matches > 0 {
            total.fetch_add(sink.matches, Ordering::Relaxed);
            out.lock().push(FileHits {
                path: path.to_path_buf(),
                hits: sink.hits,
                matches: sink.matches,
            });
        }
    };
    let visit = |path: &Path| -> bool {
        if total.load(Ordering::Relaxed) >= max_matches {
            stopped.store(true, Ordering::Relaxed);
            return false;
        }
        search_one(path);
        true
    };
    match known {
        // The files are already known (a walk of this request found them):
        // search just those.
        // The files are given in the caller's order of preference. Whole
        // chunks are searched, in order, until the limit is reached, so what
        // a limited scan keeps is the preferred files and the same ones on
        // every run (a walk keeps whichever it reaches first).
        Some(files) => {
            for part in files.chunks(256) {
                if total.load(Ordering::Relaxed) >= max_matches {
                    stopped.store(true, Ordering::Relaxed);
                    break;
                }
                if e.limits.expired() {
                    break;
                }
                part.par_iter().for_each(|p| search_one(p));
            }
        }
        None => {
            for root in roots {
                if root.is_file() {
                    visit(root);
                    continue;
                }
                let opts = WalkOpts {
                    globs: globs.to_vec(),
                    ..e.walk_opts()
                };
                let _ = walk::walk(root, &opts, |entry| {
                    if !searchable(&entry) {
                        return true;
                    }
                    visit(&entry.path)
                });
            }
        }
    }
    let mut files = out.into_inner();
    files.sort_unstable_by(|a, b| {
        use std::os::unix::ffi::OsStrExt;
        a.path
            .as_os_str()
            .as_bytes()
            .cmp(b.path.as_os_str().as_bytes())
    });
    Scan {
        files,
        searched: searched.load(Ordering::Relaxed),
        stopped: stopped.load(Ordering::Relaxed),
    }
}

/// The files under `roots` with a line matching `matcher`, in path order;
/// a text search that keeps no lines.
pub(crate) fn files_with(
    e: &Engine,
    roots: &[PathBuf],
    globs: &[String],
    matcher: &RegexMatcher,
) -> Vec<PathBuf> {
    let out = Mutex::new(Vec::new());
    for root in roots {
        if root.is_file() {
            if file_has(matcher, root) {
                out.lock().push(root.clone());
            }
            continue;
        }
        let opts = WalkOpts {
            globs: globs.to_vec(),
            ..e.walk_opts()
        };
        let _ = walk::walk(root, &opts, |entry| {
            if searchable(&entry) && file_has(matcher, &entry.path) {
                out.lock().push(entry.path);
            }
            true
        });
    }
    let mut files = out.into_inner();
    files.sort_unstable_by(|a, b| {
        use std::os::unix::ffi::OsStrExt;
        a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes())
    });
    files.dedup();
    files
}

pub(crate) fn resolve_roots(e: &Engine, paths: &[String]) -> Result<Vec<PathBuf>, String> {
    if paths.is_empty() {
        // The base exactly: never widened to its repository, never `/`.
        return e
            .ws
            .require_base()
            .map(|b| vec![b])
            .map_err(|msg| format!("search: {msg}\n"));
    }
    let mut roots = Vec::new();
    for p in paths {
        match e.ws.resolve(p) {
            Ok(r) => roots.push(r),
            Err(PathError::NotFound(_)) => {
                let files = e.file_list();
                let sugg = crate::workspace::suggest(p, &files, 3);
                let mut t = format!("Path not found: {p}");
                if !sugg.is_empty() {
                    t.push_str(&format!(". Did you mean: {}", sugg.join(", ")));
                }
                t.push('\n');
                return Err(t);
            }
            Err(PathError::Outside(r)) => {
                return Err(format!(
                    "Path outside the workspace: {} ({})\n",
                    r.display(),
                    crate::workspace::FENCE_HINT
                ));
            }
            Err(PathError::NoBase(msg)) => return Err(format!("search {p}: {msg}\n")),
        }
    }
    Ok(roots)
}

const RANK_PARSE_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitSpanTag {
    Comment,
    String,
    Import,
    ReExport,
}

impl HitSpanTag {
    fn label(self) -> &'static str {
        match self {
            HitSpanTag::Comment => "[comment]",
            HitSpanTag::String => "[string]",
            HitSpanTag::Import => "[import]",
            HitSpanTag::ReExport => "[re-export]",
        }
    }

    fn is_non_code_literal(self) -> bool {
        matches!(self, HitSpanTag::Comment | HitSpanTag::String)
    }
}

#[derive(Clone, Copy, Debug)]
struct HitMeta {
    sym: Option<usize>,
    span: Option<HitSpanTag>,
    is_def: bool,
    tier: u8,
}

type RankedHit = (Hit, HitMeta);
type AutoItem<'a> = (
    &'a FileHits,
    Option<Arc<Source>>,
    Option<Arc<Outline>>,
    Vec<RankedHit>,
);

struct AnalyzedFile {
    file: FileHits,
    src: Option<Arc<Source>>,
    outline: Option<Arc<Outline>>,
    scopes: Option<ScopeIndex>,
    ranked: Vec<RankedHit>,
    best_tier: u8,
    orig_idx: usize,
    parsed: bool,
}

fn is_code_lang(src: Option<&Arc<Source>>) -> bool {
    src.and_then(|s| s.lang)
        .is_some_and(|l| !l.is_structured_data())
}

fn is_markdown(src: Option<&Arc<Source>>, path: &Path) -> bool {
    match src {
        Some(s) => s.lang == Some(LangId::Markdown),
        None => crate::lang::detect(path, &[]) == Some(LangId::Markdown),
    }
}

fn symbol_is_test(o: &Outline, mut i: usize) -> bool {
    loop {
        if o.symbols[i].is_test {
            return true;
        }
        match o.symbols[i].parent {
            Some(p) => i = p as usize,
            None => return false,
        }
    }
}

fn cfg_inner_has_test(inner: &str) -> bool {
    let t = inner.trim();
    if t == "test" {
        return true;
    }
    let Some(args) = t.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in args.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if cfg_inner_has_test(&args[start..i]) {
                    return true;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    cfg_inner_has_test(&args[start..])
}

fn is_bare_cfg_test(attr: &str) -> bool {
    attr.strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
        .is_some_and(|inner| inner.trim() == "test")
}

fn file_is_test(o: &Outline) -> bool {
    o.file_attrs.iter().any(|a| {
        a == "test"
            || a.strip_prefix("cfg(")
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(cfg_inner_has_test)
    })
}

fn is_key_symbol_attr(attr: &str) -> bool {
    attr.starts_with("cfg(")
        || attr.starts_with("cfg_attr(")
        || attr.starts_with("target_feature(")
        || attr == "deprecated"
        || attr.starts_with("deprecated(")
        || attr.ends_with(".deprecated")
        || attr.contains(".deprecated(")
}

fn collect_symbol_attrs(o: &Outline, mut i: usize, is_test: bool) -> Vec<&str> {
    let mut out = Vec::new();
    loop {
        for a in &o.symbols[i].attrs {
            if !is_key_symbol_attr(a) {
                continue;
            }
            if is_test && is_bare_cfg_test(a) {
                continue;
            }
            if !out.contains(&a.as_str()) {
                out.push(a.as_str());
                if out.len() >= 3 {
                    return out;
                }
            }
        }
        match o.symbols[i].parent {
            Some(p) => i = p as usize,
            None => return out,
        }
    }
}

fn collect_file_attrs(o: &Outline) -> Vec<&str> {
    let has_go_build = o.file_attrs.iter().any(|a| a.starts_with("go:build"));
    let mut out = Vec::new();
    for a in &o.file_attrs {
        let keep = a.starts_with("go:build")
            || (!has_go_build && a.starts_with("+build"))
            || a.starts_with("cfg(")
            || a.starts_with("cfg_attr(")
            || a == "no_std"
            || a == "no_main"
            || a == "deprecated"
            || a.starts_with("deprecated(")
            || a.starts_with("feature(");
        if keep && !out.contains(&a.as_str()) {
            out.push(a.as_str());
            if out.len() >= 3 {
                break;
            }
        }
    }
    out
}

fn span_tag_priority(tag: Option<HitSpanTag>) -> u8 {
    match tag {
        None => 0,
        Some(HitSpanTag::ReExport) => 1,
        Some(HitSpanTag::Import) => 2,
        Some(HitSpanTag::String) => 3,
        Some(HitSpanTag::Comment) => 4,
    }
}

fn classify_line_span(
    src: &Source,
    o: &Outline,
    line0: u32,
    matcher: &RegexMatcher,
) -> Option<HitSpanTag> {
    if o.spans.is_empty() {
        return None;
    }
    let &start = src.lines.get(line0 as usize)?;
    let start = start as usize;
    if start >= src.data.len() {
        return None;
    }
    let mut end = src
        .lines
        .get(line0 as usize + 1)
        .map(|&x| x as usize)
        .unwrap_or(src.data.len())
        .min(src.data.len());
    if end > start && src.data[end - 1] == b'\n' {
        end -= 1;
    }
    if end > start && src.data[end - 1] == b'\r' {
        end -= 1;
    }
    let line_bytes = &src.data[start..end];
    let mut best: Option<Option<HitSpanTag>> = None;
    let _ = matcher.find_iter(line_bytes, |m| {
        let byte_off = (start + m.start()).min(u32::MAX as usize) as u32;
        let tag = o.span_kind_at(byte_off).map(|k| match k {
            SpanKind::Comment | SpanKind::DirectiveComment => HitSpanTag::Comment,
            SpanKind::String => HitSpanTag::String,
            SpanKind::Import => HitSpanTag::Import,
            SpanKind::ReExport => HitSpanTag::ReExport,
        });
        if best.is_none_or(|b| span_tag_priority(tag) < span_tag_priority(b)) {
            best = Some(tag);
        }
        tag.is_some()
    });
    best.flatten()
}

fn classify_hit(
    h: &Hit,
    path: &Path,
    src: Option<&Arc<Source>>,
    o: Option<&Arc<Outline>>,
    matcher: &RegexMatcher,
    ast: bool,
) -> HitMeta {
    let line0 = h.line.saturating_sub(1);
    let sym = o.and_then(|o| owner(o, line0));
    if !h.is_match {
        return HitMeta {
            sym,
            span: None,
            is_def: false,
            tier: u8::MAX,
        };
    }
    let code = is_code_lang(src);
    let md = is_markdown(src, path);
    let span = if code && !ast {
        match (src, o) {
            (Some(s), Some(o)) => classify_line_span(s, o, line0, matcher),
            _ => None,
        }
    } else {
        None
    };
    let in_test = match (sym, o) {
        (Some(i), Some(o)) => symbol_is_test(o, i),
        (None, Some(o)) => file_is_test(o),
        _ => false,
    };
    let is_def = code
        && span.is_none()
        && match (sym, o) {
            (Some(i), Some(o)) => {
                let s = &o.symbols[i];
                s.def == line0 && !matches!(s.kind, Kind::Heading | Kind::Key | Kind::Section)
            }
            _ => false,
        };
    let name_def = is_def
        && match (sym, o) {
            (Some(i), Some(o)) => {
                let s = &o.symbols[i];
                s.kind != Kind::Impl && matcher.is_match(s.name.as_bytes()).unwrap_or(false)
            }
            _ => false,
        };
    let tier = if md {
        11
    } else if !code {
        5
    } else if in_test {
        match span {
            None if is_def => 6,
            None => 7,
            Some(HitSpanTag::ReExport | HitSpanTag::Import) => 8,
            Some(HitSpanTag::String | HitSpanTag::Comment) => 12,
        }
    } else {
        match span {
            None if name_def => 0,
            None if is_def => 1,
            None => 2,
            Some(HitSpanTag::ReExport) => 3,
            Some(HitSpanTag::Import) => 4,
            Some(HitSpanTag::String) => 9,
            Some(HitSpanTag::Comment) => 10,
        }
    };
    HitMeta {
        sym,
        span,
        is_def,
        tier,
    }
}

fn rank_hits(hits: Vec<RankedHit>, output: Output) -> Vec<RankedHit> {
    if hits.len() <= 1 {
        return hits;
    }
    let has_context = hits.iter().any(|(h, _)| !h.is_match);
    if has_context {
        let mut hunks: Vec<Vec<RankedHit>> = Vec::new();
        for item in hits {
            let split = match hunks.last().and_then(|g| g.last()) {
                None => true,
                Some((prev_h, prev_m)) => {
                    item.0.line > prev_h.line.saturating_add(1)
                        || (prev_h.is_match && item.0.is_match && prev_m.sym != item.1.sym)
                }
            };
            if split {
                hunks.push(vec![item]);
            } else {
                hunks.last_mut().unwrap().push(item);
            }
        }
        hunks.sort_by_key(|g| {
            let best = g
                .iter()
                .filter(|(h, _)| h.is_match)
                .map(|(_, m)| m.tier)
                .min()
                .unwrap_or(u8::MAX);
            let first = g.first().map(|(h, _)| h.line).unwrap_or(u32::MAX);
            (best, first)
        });
        return hunks.into_iter().flatten().collect();
    }

    let mut groups: Vec<(Option<usize>, Vec<RankedHit>)> = Vec::new();
    for item in hits {
        if let Some(sym) = item.1.sym {
            if let Some((_, g)) = groups.iter_mut().find(|(s, _)| *s == Some(sym)) {
                g.push(item);
            } else {
                groups.push((Some(sym), vec![item]));
            }
        } else {
            groups.push((None, vec![item]));
        }
    }
    if output != Output::Scopes {
        for (sym, g) in &mut groups {
            if sym.is_some() && g.len() > 1 {
                g.sort_by_key(|(h, m)| (m.tier, h.line));
            }
        }
    }
    groups.sort_by_key(|(_, g)| {
        let best = g
            .iter()
            .filter(|(h, _)| h.is_match)
            .map(|(_, m)| m.tier)
            .min()
            .unwrap_or(u8::MAX);
        let first = g.iter().map(|(h, _)| h.line).min().unwrap_or(u32::MAX);
        (best, first)
    });
    groups.into_iter().flat_map(|(_, g)| g).collect()
}

#[allow(clippy::too_many_arguments)]
fn analyze_file(
    mut f: FileHits,
    src: Option<Arc<Source>>,
    outline: Option<Arc<Outline>>,
    scopes: Option<ScopeIndex>,
    matcher: &RegexMatcher,
    ast: bool,
    code_only: bool,
    context: usize,
    output: Output,
    orig_idx: usize,
) -> Option<AnalyzedFile> {
    let raw = ordered_hits(&f);
    let mut classified: Vec<RankedHit> = raw
        .into_iter()
        .map(|h| {
            let meta = classify_hit(&h, &f.path, src.as_ref(), outline.as_ref(), matcher, ast);
            (h, meta)
        })
        .collect();
    if code_only && !ast && is_code_lang(src.as_ref()) && outline.is_some() {
        let orig_match_hits = classified.iter().filter(|(h, _)| h.is_match).count();
        classified
            .retain(|(h, m)| !h.is_match || !m.span.is_some_and(HitSpanTag::is_non_code_literal));
        let kept_match_lines: Vec<u32> = classified
            .iter()
            .filter(|(h, _)| h.is_match)
            .map(|(h, _)| h.line)
            .collect();
        if kept_match_lines.is_empty() {
            return None;
        }
        if context > 0 {
            let ctx = context as u32;
            classified.retain(|(h, _)| {
                h.is_match
                    || kept_match_lines
                        .iter()
                        .any(|&ml| h.line.abs_diff(ml) <= ctx)
            });
        }
        let kept_match_hits = kept_match_lines.len();
        if f.hits.len() < MAX_HITS_PER_FILE {
            f.matches = kept_match_hits;
        } else {
            let dropped = orig_match_hits.saturating_sub(kept_match_hits);
            f.matches = f.matches.saturating_sub(dropped).max(kept_match_hits);
        }
    }
    let best_tier = classified
        .iter()
        .filter(|(h, _)| h.is_match)
        .map(|(_, m)| m.tier)
        .min()
        .unwrap_or(u8::MAX);
    let ranked = rank_hits(classified, output);
    Some(AnalyzedFile {
        file: f,
        src,
        outline,
        scopes,
        ranked,
        best_tier,
        orig_idx,
        parsed: true,
    })
}

fn push_hit_line(out: &mut String, h: &Hit, span: Option<HitSpanTag>, matcher: &RegexMatcher) {
    push_num(out, h.line as usize);
    out.push('\t');
    if let Some(w) = &h.long {
        if w.before {
            out.push('…');
        }
        render::push_text(out, &w.text, 300);
        if w.after {
            out.push('…');
        }
    } else if h.text.len() > 300 {
        let (start, end) = window(&h.text, matcher);
        if start > 0 {
            out.push('…');
        }
        render::push_text(out, &h.text[start..end], 300);
        if end < h.text.len() {
            out.push('…');
        }
    } else {
        render::push_text(out, &h.text, 300);
    }
    if let Some(tag) = span {
        out.push('\t');
        out.push_str(tag.label());
    }
    out.push('\n');
}

fn symbol_header(out: &mut String, o: &Outline, i: usize, is_def: bool) {
    let s = &o.symbols[i];
    out.push('[');
    push_num(out, s.start as usize + 1);
    out.push('-');
    push_num(out, s.end as usize + 1);
    out.push(']');
    if is_def {
        out.push_str(" [def]");
    }
    let is_test = symbol_is_test(o, i);
    if is_test {
        out.push_str(" [test]");
    }
    for attr in collect_symbol_attrs(o, i, is_test) {
        out.push_str(" [");
        out.push_str(attr);
        out.push(']');
    }
    out.push(' ');
    out.push_str(&s.label);
    if let Some(p) = s.parent {
        let parent = &o.symbols[p as usize];
        out.push_str(" (in ");
        if let Some(sig) = &parent.container_sig {
            out.push_str(sig);
        } else {
            out.push_str(&o.qualified_name(p as usize));
        }
        out.push(')');
    }
    out.push('\n');
}

fn owner(o: &Outline, line0: u32) -> Option<usize> {
    o.innermost_at(line0)
}

#[allow(clippy::too_many_arguments)]
fn render_file(
    e: &Engine,
    f: &FileHits,
    src: Option<&Arc<Source>>,
    o: Option<&Arc<Outline>>,
    scopes: Option<&ScopeIndex>,
    ranked: &[RankedHit],
    output: Output,
    matcher: &RegexMatcher,
    numbers_budget: usize,
) -> String {
    let mut out = String::new();
    push_file_header(&mut out, e, f, src, o, output == Output::Files);
    if output == Output::Files {
        return out;
    }
    let mut shown_syms: Vec<usize> = Vec::new();
    let mut cur: Option<Option<usize>> = None;
    let mut shown_matches = 0usize;
    let mut printed: std::collections::HashSet<u32> = ranked.iter().map(|(h, _)| h.line).collect();
    for (h, meta) in ranked {
        if out.len() > numbers_budget {
            let rest = f.matches.saturating_sub(shown_matches);
            if rest > 0 {
                out.push_str(&format!(
                    "⋯ {} more in this file (search with path={})\n",
                    plural(rest, "match"),
                    e.ws.display(&f.path)
                ));
            }
            break;
        }
        let sym = meta.sym;
        if output == Output::Symbols
            && let (Some(i), Some(o), Some(src)) = (sym, o, src)
        {
            let s = &o.symbols[i];
            if shown_syms.contains(&i) {
                continue;
            }
            if s.end.saturating_sub(s.start) <= SYMBOL_INLINE_MAX_SPAN {
                shown_syms.push(i);
                let has_def = ranked.iter().any(|(_, m)| m.sym == Some(i) && m.is_def);
                symbol_header(&mut out, o, i, has_def);
                render::push_lines(
                    &mut out,
                    src,
                    s.start as usize,
                    s.end as usize,
                    true,
                    render::MAX_LINE,
                    usize::MAX,
                );
                shown_matches += ranked
                    .iter()
                    .filter(|(x, m)| x.is_match && m.sym == Some(i))
                    .count();
                cur = Some(Some(i));
                continue;
            }
        }
        if cur != Some(sym) {
            if let (Some(i), Some(o)) = (sym, o) {
                let has_def = ranked.iter().any(|(_, m)| m.sym == Some(i) && m.is_def);
                symbol_header(&mut out, o, i, has_def);
            } else if matches!(cur, Some(Some(_))) {
                out.push_str("[top-level]\n");
            }
            cur = Some(sym);
        }
        if let (Some(index), Some(src)) = (scopes, src) {
            let row = h.line.saturating_sub(1);
            let mut rows = context::scope_rows(index, src, o.map(|o| &**o), row);
            rows.retain(|r| !printed.contains(&(r + 1)));
            let (rows, dropped) = context::cap(rows);
            for (k, r) in rows.iter().enumerate() {
                printed.insert(r + 1);
                render::push_lines(
                    &mut out,
                    src,
                    *r as usize,
                    *r as usize,
                    true,
                    300,
                    usize::MAX,
                );
                if k == 0 && dropped > 0 {
                    out.push_str(&format!("⋯ {} more\n", plural(dropped, "level")));
                }
            }
        }
        push_hit_line(&mut out, h, meta.span, matcher);
        if h.is_match {
            shown_matches += 1;
        }
    }
    if f.hits.len() >= MAX_HITS_PER_FILE
        && f.matches > shown_matches
        && !out.contains("more in this file")
    {
        out.push_str(&format!(
            "⋯ {} more matches in this file\n",
            f.matches - shown_matches
        ));
    }
    out
}

fn ordered_hits(f: &FileHits) -> Vec<Hit> {
    let mut hits = f.hits.clone();
    hits.sort_by_key(|h| (h.line, !h.is_match));
    hits.dedup_by_key(|h| h.line);
    hits
}

fn push_file_header(
    out: &mut String,
    e: &Engine,
    f: &FileHits,
    src: Option<&Arc<Source>>,
    o: Option<&Arc<Outline>>,
    counts_only: bool,
) {
    out.push_str("==> ");
    out.push_str(&e.ws.display(&f.path));
    if let Some(s) = src {
        out.push_str(&format!(" @{:016x}", s.etag()));
    }
    if counts_only {
        out.push_str(&format!(" ({})", f.matches));
    } else {
        out.push_str(&format!(" ({})", plural(f.matches, "match")));
    }
    if is_markdown(src, &f.path) {
        out.push_str(" [doc]");
    }
    if let Some(o) = o {
        for attr in collect_file_attrs(o) {
            out.push_str(" [");
            out.push_str(attr);
            out.push(']');
        }
    }
    out.push('\n');
}

fn hit_owners_from_ranked(ranked: &[RankedHit]) -> Vec<usize> {
    let mut owners = Vec::new();
    for (_, m) in ranked {
        if let Some(i) = m.sym
            && !owners.contains(&i)
        {
            owners.push(i);
        }
    }
    owners
}

struct SymbolQuote {
    body: String,
    response: String,
}

#[allow(clippy::too_many_arguments)]
fn price_symbols_file(
    e: &Engine,
    f: &FileHits,
    src: Option<&Arc<Source>>,
    outline: Option<&Arc<Outline>>,
    ranked: &[RankedHit],
    matcher: &RegexMatcher,
    per_file_cap: usize,
    quote: &mut SymbolQuote,
) -> bool {
    let o = outline.map(|o| o.as_ref());
    let owners = hit_owners_from_ranked(ranked);
    if let (Some(src), Some(o)) = (src, o) {
        for &i in &owners {
            let s = &o.symbols[i];
            if s.end.saturating_sub(s.start) <= SYMBOL_INLINE_MAX_SPAN {
                render::push_lines(
                    &mut quote.body,
                    src,
                    s.start as usize,
                    s.end as usize,
                    true,
                    render::MAX_LINE,
                    usize::MAX,
                );
            }
        }
    }
    let block = render_file(
        e,
        f,
        src,
        outline,
        None,
        ranked,
        Output::Symbols,
        matcher,
        per_file_cap,
    );
    let overflow = block.contains("more in this file (search with path=");
    quote.response.push_str(&block);
    overflow
}

fn resolve_auto_iter<'a>(
    e: &Engine,
    items: impl Iterator<Item = AutoItem<'a>>,
    preamble: &str,
    matcher: &RegexMatcher,
    budget_tokens: usize,
    max_bytes: usize,
) -> Output {
    let policy = AutoPolicy::shipped();
    let full = census_probe();
    let per_file_cap = (max_bytes / 2).max(2000);
    let mut quote = SymbolQuote {
        body: String::new(),
        response: String::from(preamble),
    };
    let mut census = AutoCensus {
        distinct: 0,
        inlineable: 0,
        body_tokens: 0,
        response_tokens: 0,
        per_file_overflow: false,
        complete: false,
    };
    let mut finished = true;
    for (f, src, outline, ranked) in items {
        let owners = hit_owners_from_ranked(&ranked);
        census.distinct += owners.len();
        census.inlineable += owners
            .iter()
            .filter(|&&i| {
                src.is_some()
                    && outline.as_ref().is_some_and(|o| {
                        o.symbols[i].end.saturating_sub(o.symbols[i].start)
                            <= SYMBOL_INLINE_MAX_SPAN
                    })
            })
            .count();
        if !full && census.distinct > policy.max_symbols {
            finished = false;
            break;
        }
        if price_symbols_file(
            e,
            f,
            src.as_ref(),
            outline.as_ref(),
            &ranked,
            matcher,
            per_file_cap,
            &mut quote,
        ) {
            census.per_file_overflow = true;
            if !full {
                finished = false;
                break;
            }
        }
        if full {
            continue;
        }
        census.body_tokens = e.estimate(quote.body.as_bytes());
        census.response_tokens = e.estimate(quote.response.as_bytes());
        if census.body_tokens.saturating_mul(100)
            > budget_tokens.saturating_mul(policy.budget_percent)
            || census.response_tokens > budget_tokens
        {
            finished = false;
            break;
        }
    }
    census.body_tokens = e.estimate(quote.body.as_bytes());
    census.response_tokens = e.estimate(quote.response.as_bytes());
    census.complete = finished;
    if full {
        eprintln!(
            "auto-census distinct={} inlineable={} body_tokens={} response_tokens={} overflow={} complete={}",
            census.distinct,
            census.inlineable,
            census.body_tokens,
            census.response_tokens,
            u8::from(census.per_file_overflow),
            u8::from(census.complete),
        );
    }
    match choose_auto(&census, budget_tokens, policy) {
        AutoChoice::Inline => Output::Symbols,
        AutoChoice::Matches => Output::Matches,
    }
}

pub(crate) fn resolve_auto(
    e: &Engine,
    files: &[FileHits],
    preamble: &str,
    matcher: &RegexMatcher,
    budget_tokens: usize,
    max_bytes: usize,
) -> Output {
    let iter = files.iter().map(|f| {
        let src = e.load_text(&f.path).ok();
        let outline = src
            .as_ref()
            .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
            .and_then(|s| e.outline(s));
        let ranked = rank_hits(
            ordered_hits(f)
                .into_iter()
                .map(|h| {
                    let m =
                        classify_hit(&h, &f.path, src.as_ref(), outline.as_ref(), matcher, false);
                    (h, m)
                })
                .collect(),
            Output::Auto,
        );
        (f, src, outline, ranked)
    });
    resolve_auto_iter(e, iter, preamble, matcher, budget_tokens, max_bytes)
}

fn no_matches_message(e: &Engine, req: &SearchRequest, scope: &str, searched: usize) -> String {
    let mut t = if e.limits.stopped().is_some() {
        format!(
            "Nothing matched /{}/ in the {} searched in {scope} before discovery stopped.",
            req.pattern,
            plural(searched, "file")
        )
    } else {
        format!(
            "No matches for /{}/ in {scope} ({} searched; .gitignored files skipped).",
            req.pattern,
            plural(searched, "file")
        )
    };
    if req.case == Case::Sensitive
        || (req.case == Case::Smart && req.pattern.chars().any(|c| c.is_uppercase()))
    {
        t.push_str(" Try case=insensitive.");
    }
    if !req.literal
        && req
            .pattern
            .contains(['(', '[', '.', '*', '+', '?', '|', '\\', '{'])
    {
        t.push_str(" Pattern is a regex; pass literal=true for exact text.");
    }
    t.push('\n');
    t
}

pub fn search(e: &Engine, req: &SearchRequest) -> String {
    let mut out = search_request(e, req);
    e.note_incomplete(&mut out);
    out
}

fn load_and_analyze(
    e: &Engine,
    f: FileHits,
    orig_idx: usize,
    matcher: &RegexMatcher,
    req: &SearchRequest,
    context: usize,
    eager_scopes: bool,
) -> Option<AnalyzedFile> {
    let src = e.load_text(&f.path).ok();
    let (outline, scopes) = if e.limits.expired() {
        (None, None)
    } else if eager_scopes {
        let both = src
            .as_ref()
            .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
            .and_then(|s| e.outline_with_tree(s));
        match both {
            Some((o, tree)) => (Some(o), tree.map(|t| ScopeIndex::build(&t))),
            None => (None, None),
        }
    } else {
        let o = src
            .as_ref()
            .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
            .and_then(|s| e.outline(s));
        (o, None)
    };
    analyze_file(
        f,
        src,
        outline,
        scopes,
        matcher,
        req.ast,
        req.code_only,
        context,
        req.output,
        orig_idx,
    )
}

fn search_request(e: &Engine, req: &SearchRequest) -> String {
    let budget = e.budget(req.budget);
    let max_bytes = e.bytes_for(budget);
    let matcher = match line_matcher(req) {
        Ok(m) => m,
        Err(msg) => return msg,
    };
    let roots = match resolve_roots(e, &req.paths) {
        Ok(r) => r,
        Err(msg) => return msg,
    };
    let context = if req.output == Output::Files {
        0
    } else {
        req.context.min(10)
    };
    let mut ast: Option<crate::structural::AstScan> = None;
    let sc = if req.ast {
        match crate::structural::scan(e, &roots, req, context) {
            Ok(mut a) => {
                let sc = std::mem::replace(
                    &mut a.scan,
                    Scan {
                        files: Vec::new(),
                        searched: 0,
                        stopped: false,
                    },
                );
                ast = Some(a);
                sc
            }
            Err(msg) => return msg,
        }
    } else {
        scan(
            e,
            &roots,
            &req.globs,
            &matcher,
            context,
            req.max_matches.max(1),
        )
    };
    let scope = roots
        .iter()
        .map(|r| e.ws.display(r))
        .collect::<Vec<_>>()
        .join(", ");
    if let (Some(a), true) = (&ast, sc.files.is_empty()) {
        return a.nothing(e, &req.pattern, &scope);
    }
    if sc.files.is_empty() {
        return no_matches_message(e, req, &scope, sc.searched);
    }
    let eager_scopes = req.output == Output::Scopes && sc.files.len() <= 32;
    let mut indexed: Vec<(usize, FileHits)> = sc.files.into_iter().enumerate().collect();
    let parse_count = if req.code_only {
        indexed.len()
    } else {
        indexed.len().min(RANK_PARSE_LIMIT)
    };
    if indexed.len() > parse_count {
        indexed.sort_by_key(|(idx, f)| {
            let md = crate::lang::detect(&f.path, &[]) == Some(LangId::Markdown);
            (md, *idx)
        });
    }
    let tail = indexed.split_off(parse_count);
    let mut analyzed: Vec<AnalyzedFile> = indexed
        .into_par_iter()
        .filter_map(|(orig_idx, f)| {
            load_and_analyze(e, f, orig_idx, &matcher, req, context, eager_scopes)
        })
        .collect();
    for (orig_idx, f) in tail {
        let best_tier = if crate::lang::detect(&f.path, &[]) == Some(LangId::Markdown) {
            11
        } else {
            5
        };
        analyzed.push(AnalyzedFile {
            file: f,
            src: None,
            outline: None,
            scopes: None,
            ranked: Vec::new(),
            best_tier,
            orig_idx,
            parsed: false,
        });
    }
    analyzed.sort_by_key(|a| (a.best_tier, a.orig_idx));
    if analyzed.is_empty() {
        if let Some(a) = &ast {
            return a.nothing(e, &req.pattern, &scope);
        }
        return no_matches_message(e, req, &scope, sc.searched);
    }
    let total: usize = analyzed.iter().map(|a| a.file.matches).sum();
    let mut out = format!(
        "{} in {} for {}{}\n",
        plural(total, "match"),
        plural(analyzed.len(), "file"),
        match &ast {
            Some(a) => a.title(&req.pattern),
            None => format!("/{}/", req.pattern),
        },
        if sc.stopped {
            format!(
                " (stopped at {}; narrow with path/glob)",
                thousands(req.max_matches)
            )
        } else {
            String::new()
        }
    );
    if let Some(a) = &ast {
        let more = a.caveats();
        if !more.is_empty() {
            out.push_str(more.trim_start());
            out.push('\n');
        }
    }
    let output = if req.output == Output::Auto {
        let iter = analyzed.iter().map(|a| {
            if a.parsed {
                (&a.file, a.src.clone(), a.outline.clone(), a.ranked.clone())
            } else {
                let src = e.load_text(&a.file.path).ok();
                let outline = src
                    .as_ref()
                    .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
                    .and_then(|s| e.outline(s));
                let ranked = rank_hits(
                    ordered_hits(&a.file)
                        .into_iter()
                        .map(|h| {
                            let m = classify_hit(
                                &h,
                                &a.file.path,
                                src.as_ref(),
                                outline.as_ref(),
                                &matcher,
                                req.ast,
                            );
                            (h, m)
                        })
                        .collect(),
                    Output::Auto,
                );
                (&a.file, src, outline, ranked)
            }
        });
        resolve_auto_iter(e, iter, &out, &matcher, budget, max_bytes)
    } else {
        req.output
    };
    let per_file_cap = (max_bytes / 2).max(2000);
    let mut rendered_files = 0usize;
    let mut consumed_idx = 0usize;
    for (k, a) in analyzed.iter_mut().enumerate() {
        if !a.parsed {
            let f = std::mem::replace(
                &mut a.file,
                FileHits {
                    path: PathBuf::new(),
                    hits: Vec::new(),
                    matches: 0,
                },
            );
            let Some(fresh) = load_and_analyze(
                e,
                f,
                a.orig_idx,
                &matcher,
                req,
                context,
                output == Output::Scopes,
            ) else {
                consumed_idx = k + 1;
                continue;
            };
            *a = fresh;
        }
        if output == Output::Scopes
            && a.scopes.is_none()
            && let Some(src) = a.src.as_ref().filter(|s| s.data.len() <= MAX_GROUP_BYTES)
            && let Some((_, Some(tree))) = e.outline_with_tree(src)
        {
            a.scopes = Some(ScopeIndex::build(&tree));
        }
        let block = render_file(
            e,
            &a.file,
            a.src.as_ref(),
            a.outline.as_ref(),
            a.scopes.as_ref(),
            &a.ranked,
            output,
            &matcher,
            per_file_cap,
        );
        if out.len() + block.len() > max_bytes && rendered_files > 0 {
            break;
        }
        let (cut, was_cut) = render::cut_lines(&block, max_bytes.saturating_sub(out.len()));
        out.push_str(cut);
        if was_cut {
            out.push_str("⋯ truncated\n");
        }
        if let Some(s) = &a.src {
            e.remember(s);
        }
        rendered_files += 1;
        consumed_idx = k + 1;
    }
    if consumed_idx < analyzed.len() {
        let rest = &analyzed[consumed_idx..];
        let mut t = format!("… {} more files: ", rest.len());
        for (i, a) in rest.iter().enumerate() {
            let item = format!(
                "{}{} ({})",
                if i > 0 { ", " } else { "" },
                e.ws.display(&a.file.path),
                a.file.matches
            );
            if out.len() + t.len() + item.len() > max_bytes + 400 {
                t.push_str(", …");
                break;
            }
            t.push_str(&item);
        }
        t.push_str(". Narrow with path/glob or raise budget.\n");
        out.push_str(&t);
    }
    e.enforce_budget(&mut out, budget);
    out
}

/// Find definitions named `query` (optionally qualified) anywhere under
/// `root` (see `Workspace::lookup_root`): a fast word search narrows
/// candidate files, then outlines are parsed in parallel. Returns up to
/// `limit` hits and the total count.
pub fn find_definitions(
    e: &Engine,
    root: &Path,
    query: &str,
    limit: usize,
) -> (Vec<DefHit>, usize) {
    let segs = split_segments(query.trim_end_matches("()"));
    let Some(last) = segs.last() else {
        return (Vec::new(), 0);
    };
    // Files are found by the part before a `:` (`initWithFrame:style:`, a
    // `"test:unit"` key); a Lua method `Account:deposit` ranks by `deposit`.
    let name = if crate::outline::lua_method_query(last) {
        last.rsplit(':').next().unwrap_or(last)
    } else {
        last.split(':').next().unwrap_or(last)
    };
    let last = last.split(':').next().unwrap_or(last);
    if last.is_empty() {
        return (Vec::new(), 0);
    }
    let mut candidates = definition_candidates(e, root, &[last.to_string()]);
    candidates.sort_unstable_by(|a, b| {
        use std::os::unix::ffi::OsStrExt;
        a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes())
    });
    let mut hits: Vec<(Arc<Source>, Arc<Outline>, usize, i32)> = candidates
        .par_iter()
        .filter_map(|p| {
            if e.limits.expired() {
                return None;
            }
            let src = e.load_text(p).ok()?;
            let o = e.outline(&src)?;
            let found = o.find(query);
            if found.is_empty() {
                return None;
            }
            Some(
                found
                    .into_iter()
                    .map(|i| {
                        let s = &o.symbols[i];
                        let exact = s.name == name;
                        let rank = match s.kind {
                            Kind::Class
                            | Kind::Struct
                            | Kind::Interface
                            | Kind::Trait
                            | Kind::Enum
                            | Kind::Type => 0,
                            Kind::Function | Kind::Method | Kind::Constructor => 1,
                            Kind::Impl | Kind::Module => 2,
                            _ => 3,
                        } + if exact { 0 } else { 4 };
                        (src.clone(), o.clone(), i, rank)
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect();
    // Prefer definitions over declarations (e.g. C++ prototypes, Rust trait
    // signatures) by ranking bodies first, then by kind, then path.
    hits.sort_by(|a, b| {
        let body = |h: &(Arc<Source>, Arc<Outline>, usize, i32)| {
            h.1.symbols[h.2].collapse.is_none() as i32
        };
        // Then canonical locations first: non-test, shallower paths.
        let place = |h: &(Arc<Source>, Arc<Outline>, usize, i32)| {
            let disp = h.0.path.to_string_lossy();
            (
                crate::trace::is_test_path(&disp),
                h.0.path.components().count(),
            )
        };
        (a.3, body(a), place(a), &a.0.path, a.1.symbols[a.2].start).cmp(&(
            b.3,
            body(b),
            place(b),
            &b.0.path,
            b.1.symbols[b.2].start,
        ))
    });
    let total = hits.len();
    let out = hits
        .into_iter()
        .take(limit)
        .map(|(s, o, i, _)| (s, o, i))
        .collect();
    (out, total)
}

/// Lines that look like a definition of one of `names` in some supported
/// language (keyword forms, methods, assignments of functions, C++/ObjC
/// forms, data keys, headings). A recall-oriented prefilter only.
pub(crate) fn def_line_pattern(names: &[String]) -> String {
    let w = |c: char| c.is_alphanumeric() || c == '_';
    let alt = names
        .iter()
        .map(|n| {
            format!(
                "{}{}",
                regex_escape(n),
                if n.ends_with(w) { r"\b" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    let n = format!("(?:{alt})");
    [
        format!(
            r"\b(?:fn|func|def|function|class|struct|union|interface|trait|enum|type|typealias|protocol|extension|impl|module|namespace|object|record|actor|macro_rules!|const|static|let|var|val|alias|sub|proc)\s+(?:[\w$]+(?:\.|::?))*{n}"
        ),
        format!(r"\bfunc\s*\([^)]*\)\s*{n}"),
        // `type name(`, or `name(` alone at the start of a line. The second
        // is a statement call when the line has a `;` and no brace; without
        // that distinction every file that calls a C function as a statement
        // looks like it defines it, and all of them get parsed.
        format!(r"^\s*(?:[\w$@<>\[\],.*&:?]+\s+)+[*&]?{n}\s*(?:<[^()]*>)?\s*\("),
        format!(r"^\s*[*&]?{n}\s*(?:<[^()]*>)?\s*\((?:[^;\n]*|.*[{{}}].*)$"),
        format!(r"{n}\s*[:=]\s*(?:async\s+)?(?:function\b|\(|[\w$]+\s*=>|lambda\b)"),
        format!(r"::{n}\s*\("),
        format!(r"^\s*[-+]\s*\([^)]*\)\s*{n}"),
        format!(r"^\s*#\s*define\s+{n}"),
        format!(r#"^\s*"?{n}"?\s*[:=]"#),
        format!(r"^\s*\[+{n}"),
        format!(r"^#+\s.*{n}"),
    ]
    .join("|")
}

/// When a name is common (many candidate files), keep only files where it
/// appears on a definition-looking line before parsing their outlines.
pub(crate) fn prefilter_definitions(candidates: &mut Vec<PathBuf>, names: &[String]) {
    const THRESHOLD: usize = 200;
    if candidates.len() <= THRESHOLD {
        return;
    }
    let Ok(m) = RegexMatcherBuilder::new()
        .line_terminator(Some(b'\n'))
        .build(&def_line_pattern(names))
    else {
        return;
    };
    let keep: Vec<bool> = candidates.par_iter().map(|p| file_has(&m, p)).collect();
    let mut it = keep.into_iter();
    candidates.retain(|_| it.next().unwrap_or(true));
}

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use grep_matcher::Matcher;

    /// A line too long to buffer must neither hide a name behind it nor
    /// make the file a candidate for every name.
    #[test]
    fn a_very_long_line_neither_hides_a_name_nor_matches_every_name() {
        let dir = std::env::temp_dir().join(format!("speedread-file-has-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bundle.min.js");
        let mut data = b"var early = 1;\n".to_vec();
        data.extend(std::iter::repeat_n(b'x', MAX_LINE_BYTES + (1 << 20)));
        data.extend_from_slice(b" on_the_long_line \nfunction after_long() {}\n");
        std::fs::write(&path, data).unwrap();
        let has = |name: &str| {
            let m = RegexMatcherBuilder::new()
                .line_terminator(Some(b'\n'))
                .build(&word_pattern(&[name.to_string()]))
                .unwrap();
            file_has(&m, &path)
        };
        let seen = [
            has("early"),
            has("on_the_long_line"),
            has("after_long"),
            has("not_in_the_file"),
        ];
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(seen, [true, true, true, false]);
    }

    #[test]
    fn a_statement_call_is_not_a_definition_looking_line() {
        let m = RegexMatcherBuilder::new()
            .line_terminator(Some(b'\n'))
            .build(&def_line_pattern(&["mutex_lock".to_string()]))
            .unwrap();
        let looks = |line: &str| m.is_match(line.as_bytes()).unwrap();
        for def in [
            "void __sched mutex_lock(struct mutex *lock)",
            "mutex_lock(struct mutex *lock)",
            "mutex_lock(struct mutex *lock) {",
            "    mutex_lock(a,",
            "  mutex_lock(a, b) { return a.lock(b); }",
            "  mutex_lock<T>(a: T) {",
            "def mutex_lock(lock):",
            "fn mutex_lock(l: &Mutex) {",
            "#define mutex_lock(lock) __mutex_lock(lock)",
            "int mutex_lock(struct mutex *lock);",
            "    mutex_lock = function (l) {",
            "void Foo::mutex_lock(int x)",
            "    mutex_lock(lock)\r",
        ] {
            assert!(looks(def), "should look like a definition: {def}");
        }
        for call in [
            "\tmutex_lock(&dev->lock);",
            "    mutex_lock(&a); mutex_unlock(&a);",
            "\tmutex_lock(&dev->lock);\r",
            "        mutex_lock(&ctx->mu); /* held across the call */",
        ] {
            assert!(!looks(call), "is a call, not a definition: {call}");
        }
    }

    fn census(body: usize, response: usize, distinct: usize, inlineable: usize) -> AutoCensus {
        AutoCensus {
            distinct,
            inlineable,
            body_tokens: body,
            response_tokens: response,
            per_file_overflow: false,
            complete: true,
        }
    }

    /// The predicate, independent of the shipped N/K: equality inlines, one past either gate does not.
    #[test]
    fn choose_auto_boundary_is_the_closed_inequality() {
        let budget = 1000usize;
        let p = AutoPolicy {
            max_symbols: 2,
            budget_percent: 10,
        };
        // body * 100 <= budget * K, and response <= budget.
        let body_ok = (budget * p.budget_percent) / 100;
        assert_eq!(
            choose_auto(&census(body_ok, body_ok, 2, 2), budget, p),
            AutoChoice::Inline
        );
        assert_eq!(
            choose_auto(&census(body_ok + 1, body_ok + 1, 2, 2), budget, p),
            AutoChoice::Matches,
            "one token past K% of the budget stays matches"
        );
        assert_eq!(
            choose_auto(&census(body_ok, budget + 1, 2, 2), budget, p),
            AutoChoice::Matches,
            "a response the budget cutter would clip stays matches"
        );
        assert_eq!(
            choose_auto(&census(body_ok, body_ok, 3, 3), budget, p),
            AutoChoice::Matches,
            "one symbol past N stays matches"
        );
        assert_eq!(
            choose_auto(&census(0, 0, 0, 0), budget, p),
            AutoChoice::Matches,
            "nothing to inline"
        );
        let mut over = census(body_ok, body_ok, 2, 2);
        over.per_file_overflow = true;
        assert_eq!(choose_auto(&over, budget, p), AutoChoice::Matches);
        over.per_file_overflow = false;
        over.complete = false;
        assert_eq!(
            choose_auto(&over, budget, p),
            AutoChoice::Matches,
            "an unfinished census does not inline"
        );
        // A symbol too long to inline is distinct but not inlineable. With no
        // inlineable body there is nothing to spend the budget on.
        assert_eq!(
            choose_auto(&census(0, 40, 1, 0), budget, p),
            AutoChoice::Matches
        );
    }

    #[test]
    fn shipped_policy_uses_the_same_boundary() {
        let p = AutoPolicy {
            max_symbols: AUTO_MAX_SYMBOLS,
            budget_percent: AUTO_BUDGET_PERCENT,
        };
        assert!(
            (1..=32).contains(&p.max_symbols),
            "N is a handful of symbols, got {}",
            p.max_symbols
        );
        assert!(
            (25..=100).contains(&p.budget_percent),
            "K is a percent of the budget, got {}",
            p.budget_percent
        );
        let budget = 8000usize;
        let body_ok = (budget * p.budget_percent) / 100;
        let at = census(body_ok, body_ok, p.max_symbols, p.max_symbols);
        assert_eq!(choose_auto(&at, budget, p), AutoChoice::Inline);
        assert_eq!(
            choose_auto(
                &census(body_ok + 1, body_ok + 1, p.max_symbols, p.max_symbols),
                budget,
                p
            ),
            AutoChoice::Matches
        );
        assert_eq!(
            choose_auto(
                &census(body_ok, body_ok, p.max_symbols + 1, p.max_symbols + 1),
                budget,
                p
            ),
            AutoChoice::Matches
        );
    }
}
