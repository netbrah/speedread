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
use crate::outline::{Kind, Outline, SpanKind, Symbol, split_segments};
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

/// A definition hit: source, outline, symbol index.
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
            | "swiftmodule"
            | "swiftdoc"
            | "swiftsourceinfo"
            | "storyboardc"
            | "profdata"
            | "ipa"
            | "apk"
            | "aar"
            | "avif"
            | "tif"
            | "eot"
            | "avi"
            | "webm"
            | "ogg"
            | "flac"
            | "m4a"
            | "m4v"
            | "mkv"
            | "tar"
            | "lib"
            | "obj"
            | "pyo"
            | "pdb"
            | "sqlite3"
            | "realm"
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

pub(crate) const MAX_PATHS: usize = 100;

pub(crate) fn resolve_roots(e: &Engine, paths: &[String]) -> Result<Vec<PathBuf>, String> {
    if paths.len() > MAX_PATHS {
        return Err(format!(
            "Too many paths ({}; max {MAX_PATHS}). Pass a parent directory or use globs to narrow the search.\n",
            paths.len()
        ));
    }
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

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    let (sb, pb) = (s.as_bytes(), prefix.as_bytes());
    sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb)
}

fn ends_with_ci(s: &str, suffix: &str) -> bool {
    let (sb, pb) = (s.as_bytes(), suffix.as_bytes());
    sb.len() >= pb.len() && sb[sb.len() - pb.len()..].eq_ignore_ascii_case(pb)
}

fn contains_ci(s: &str, needle: &str) -> bool {
    let (sb, nb) = (s.as_bytes(), needle.as_bytes());
    if nb.is_empty() {
        return true;
    }
    if sb.len() < nb.len() {
        return false;
    }
    sb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn has_sep_test_token(name: &str) -> bool {
    let bytes = name.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b'.' | b'_' | b'-') {
            let rest = &bytes[i + 1..];
            for tok in [
                b"test.".as_slice(),
                b"tests.".as_slice(),
                b"unittest.".as_slice(),
                b"unittests.".as_slice(),
                b"spec.".as_slice(),
                b"specs.".as_slice(),
            ] {
                if rest.len() >= tok.len() && rest[..tok.len()].eq_ignore_ascii_case(tok) {
                    return true;
                }
            }
        }
    }
    false
}

fn split_dir_and_name(p: &str) -> (&str, &str) {
    match p.rfind(['/', '\\']) {
        Some(pos) => (&p[..pos], &p[pos + 1..]),
        None => ("", p),
    }
}

fn is_test_dir_seg(seg: &str) -> bool {
    eq_ci(seg, "test")
        || eq_ci(seg, "tests")
        || eq_ci(seg, "__tests__")
        || eq_ci(seg, "spec")
        || eq_ci(seg, "specs")
        || eq_ci(seg, "testing")
        || eq_ci(seg, "testdata")
        || eq_ci(seg, "mocks")
        || eq_ci(seg, "__mocks__")
        || eq_ci(seg, "stubs")
        || seg.ends_with("Tests")
        || ends_with_ci(seg, "_tests")
        || ends_with_ci(seg, "-tests")
}

fn is_non_prod_dir_seg(seg: &str) -> bool {
    eq_ci(seg, "examples")
        || eq_ci(seg, "samples")
        || eq_ci(seg, "fixtures")
        || eq_ci(seg, "benchmarks")
        || eq_ci(seg, "benches")
        || eq_ci(seg, "demos")
        || eq_ci(seg, "integration")
}

fn is_vendor_dir_seg(seg: &str) -> bool {
    eq_ci(seg, "vendor")
        || eq_ci(seg, "vendored")
        || eq_ci(seg, "third_party")
        || eq_ci(seg, "__generated__")
        || eq_ci(seg, "_generated")
        || eq_ci(seg, "generated")
        || eq_ci(seg, "dist")
        || eq_ci(seg, "build")
        || eq_ci(seg, "target")
}

pub(crate) fn is_test_path(p: &str) -> bool {
    let (dir, name) = split_dir_and_name(p);
    if dir
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .any(is_test_dir_seg)
    {
        return true;
    }
    if name.is_empty() {
        return false;
    }
    if starts_with_ci(name, "test_")
        || has_sep_test_token(name)
        || ends_with_ci(name, "tests.swift")
        || ends_with_ci(name, "test.java")
        || ends_with_ci(name, "test.kt")
    {
        return true;
    }
    if let Some((stem_part, _ext)) = name.rsplit_once('.') {
        for part in stem_part.split('.') {
            if part.ends_with("Test")
                || part.ends_with("Tests")
                || part.ends_with("Spec")
                || part.ends_with("Specs")
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn is_non_prod_dir(p: &str) -> bool {
    let (dir, _) = split_dir_and_name(p);
    dir.split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .any(is_non_prod_dir_seg)
}

pub(crate) fn is_vendor_or_generated_path(p: &str) -> bool {
    let (dir, name) = split_dir_and_name(p);
    if dir
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .any(is_vendor_dir_seg)
    {
        return true;
    }
    if name.is_empty() {
        return false;
    }
    eq_ci(name, "cargo.lock")
        || eq_ci(name, "package-lock.json")
        || eq_ci(name, "yarn.lock")
        || eq_ci(name, "pnpm-lock.yaml")
        || eq_ci(name, "go.sum")
        || eq_ci(name, "poetry.lock")
        || eq_ci(name, "uv.lock")
        || eq_ci(name, "gemfile.lock")
        || eq_ci(name, "composer.lock")
        || eq_ci(name, "pipfile.lock")
        || eq_ci(name, "flake.lock")
        || eq_ci(name, "bun.lock")
        || ends_with_ci(name, ".min.js")
        || ends_with_ci(name, ".min.css")
        || ends_with_ci(name, ".min.mjs")
        || ends_with_ci(name, ".min.cjs")
        || contains_ci(name, ".generated.")
        || contains_ci(name, ".gen.")
        || ends_with_ci(name, ".pb.go")
        || ends_with_ci(name, ".g.dart")
        || ends_with_ci(name, ".d.ts")
        || ends_with_ci(name, ".d.mts")
        || ends_with_ci(name, ".d.cts")
}

fn visit_words(raw: &str, mut f: impl FnMut(&str) -> bool) -> bool {
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= bytes.len() {
        let split = if i == bytes.len() {
            true
        } else {
            let b = bytes[i];
            !b.is_ascii_alphanumeric()
                || (i > start
                    && b.is_ascii_uppercase()
                    && (bytes[i - 1].is_ascii_lowercase()
                        || (bytes[i - 1].is_ascii_uppercase()
                            && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase))))
        };
        if split {
            if i > start && f(&raw[start..i]) {
                return true;
            }
            start = if i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                i
            } else {
                i + 1
            };
        }
        i += 1;
    }
    false
}

fn strip_regex_escapes(pattern: &str) -> String {
    let mut cleaned = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                if next.is_ascii_alphabetic() {
                    cleaned.push(' ');
                } else {
                    cleaned.push(next);
                }
            }
        } else {
            cleaned.push(c);
        }
    }
    cleaned
}

fn pattern_has_word(pattern: &str, targets: &[&str]) -> bool {
    let cleaned = strip_regex_escapes(pattern);
    visit_words(&cleaned, |w| targets.iter().any(|t| eq_ci(w, t)))
}

fn matches_target_path(p: &str, path_fn: fn(&str) -> bool, dir_fn: fn(&str) -> bool) -> bool {
    if path_fn(p) {
        return true;
    }
    let trimmed = p.trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    !last.is_empty() && dir_fn(last)
}

#[derive(Clone, Copy, Debug, Default)]
struct PathPolicy {
    waive_test: bool,
    waive_non_prod: bool,
    waive_vendor: bool,
}

impl PathPolicy {
    fn from_request(req: &SearchRequest) -> PathPolicy {
        const TEST_WORDS: &[&str] = &[
            "test",
            "tests",
            "testing",
            "unittest",
            "unittests",
            "spec",
            "specs",
            "bench",
            "benches",
            "benchmark",
            "benchmarks",
            "mock",
            "mocks",
            "example",
            "examples",
        ];
        const NON_PROD_WORDS: &[&str] = &[
            "bench",
            "benches",
            "benchmark",
            "benchmarks",
            "example",
            "examples",
            "sample",
            "samples",
            "fixture",
            "fixtures",
            "demo",
            "demos",
            "integration",
        ];
        let query_test = pattern_has_word(&req.pattern, TEST_WORDS);
        let query_non_prod = pattern_has_word(&req.pattern, NON_PROD_WORDS);
        let pos_globs = || req.globs.iter().filter(|g| !g.starts_with('!'));
        let waive_test = query_test
            || req
                .paths
                .iter()
                .any(|p| matches_target_path(p, is_test_path, is_test_dir_seg))
            || pos_globs().any(|g| matches_target_path(g, is_test_path, is_test_dir_seg));
        let waive_non_prod = query_non_prod
            || req
                .paths
                .iter()
                .any(|p| matches_target_path(p, is_non_prod_dir, is_non_prod_dir_seg))
            || pos_globs().any(|g| matches_target_path(g, is_non_prod_dir, is_non_prod_dir_seg));
        let waive_vendor = req
            .paths
            .iter()
            .any(|p| matches_target_path(p, is_vendor_or_generated_path, is_vendor_dir_seg))
            || pos_globs()
                .any(|g| matches_target_path(g, is_vendor_or_generated_path, is_vendor_dir_seg));
        PathPolicy {
            waive_test,
            waive_non_prod,
            waive_vendor,
        }
    }
}

fn extract_query_words(pattern: &str) -> Vec<String> {
    let cleaned = strip_regex_escapes(pattern);
    let mut words = Vec::new();
    visit_words(&cleaned, |w| {
        if w.len() >= 3 {
            let lower = w.to_ascii_lowercase();
            if !words.contains(&lower) {
                words.push(lower);
            }
        }
        words.len() >= 8
    });
    words
}

fn segment_matches_word(seg: &str, word: &str) -> bool {
    visit_words(seg, |w| eq_ci(w, word))
}

fn path_segment_score(rel: &str, words: &[String]) -> (u8, u8) {
    if words.is_empty() {
        return (0, 0);
    }
    let name = rel.rsplit(['/', '\\']).next().unwrap_or(rel);
    let stem = name.split('.').next().unwrap_or(name);
    let mut file_hits = 0u8;
    let mut total_hits = 0u8;
    for w in words {
        if segment_matches_word(stem, w) {
            file_hits = file_hits.saturating_add(1);
            total_hits = total_hits.saturating_add(1);
        } else if rel
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .any(|seg| segment_matches_word(seg, w))
        {
            total_hits = total_hits.saturating_add(1);
        }
    }
    (file_hits, total_hits)
}

fn is_stub_or_header_path(rel: &str) -> bool {
    let name = rel.rsplit(['/', '\\']).next().unwrap_or(rel);
    ends_with_ci(name, ".d.ts")
        || ends_with_ci(name, ".d.mts")
        || ends_with_ci(name, ".d.cts")
        || ends_with_ci(name, ".h")
        || ends_with_ci(name, ".hpp")
        || ends_with_ci(name, ".hh")
        || ends_with_ci(name, ".hxx")
        || ends_with_ci(name, ".pyi")
}

fn trim_ascii_end(b: &[u8]) -> &[u8] {
    let mut end = b.len();
    while end > 0 && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &b[..end]
}

fn body_def_rank(
    rel_path: &str,
    src: Option<&Arc<Source>>,
    o: Option<&Arc<Outline>>,
    sym: Option<usize>,
) -> u8 {
    let Some((o, i)) = o.zip(sym) else {
        return 1;
    };
    let s = &o.symbols[i];
    if s.collapse.is_some() {
        return 0;
    }
    if is_stub_or_header_path(rel_path) {
        return 2;
    }
    if matches!(s.kind, Kind::Function | Kind::Method | Kind::Constructor)
        && let Some(src) = src
        && s.end == s.def
        && let Some((_, line)) = source_line(src, s.def)
    {
        let trimmed = trim_ascii_end(line);
        if trimmed.ends_with(b";") && !trimmed.contains(&b'{') {
            return 2;
        }
    }
    1
}

fn pre_sort_bucket(rel: &str, path: &Path, policy: PathPolicy) -> u8 {
    if !policy.waive_vendor && is_vendor_or_generated_path(rel) {
        return 5;
    }
    let lang = crate::lang::detect(path, &[]);
    if lang == Some(LangId::Markdown) {
        return 4;
    }
    if !policy.waive_test && is_test_path(rel) {
        return 3;
    }
    if !policy.waive_non_prod && is_non_prod_dir(rel) {
        return 2;
    }
    if lang.is_some_and(|l| !l.is_structured_data()) {
        0
    } else {
        1
    }
}

fn pending_tier(rel: &str, path: &Path, policy: PathPolicy) -> HitTier {
    if !policy.waive_vendor && is_vendor_or_generated_path(rel) {
        return HitTier::Vendor;
    }
    if crate::lang::detect(path, &[]) == Some(LangId::Markdown) {
        return HitTier::Doc;
    }
    if !policy.waive_test && is_test_path(rel) {
        return HitTier::TestUsage;
    }
    if !policy.waive_non_prod && is_non_prod_dir(rel) {
        return HitTier::NonProdUsage;
    }
    HitTier::Plain
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HitTier {
    ProdExactDef,
    ProdDef,
    ProdUsage,
    ProdReExport,
    ProdImport,
    Plain,
    NonProdDef,
    NonProdUsage,
    TestDef,
    TestUsage,
    TestImport,
    ProdString,
    ProdComment,
    Doc,
    NonProdLiteral,
    TestLiteral,
    VendorDef,
    Vendor,
    VendorLiteral,
    Context,
}

#[derive(Clone, Copy, Debug)]
struct HitMeta {
    sym: Option<usize>,
    span: Option<HitSpanTag>,
    is_def: bool,
    def_rank: u8,
    tier: HitTier,
}

type RankedHit = (Hit, HitMeta);

struct AnalyzeCtx<'a> {
    matcher: &'a RegexMatcher,
    req: &'a SearchRequest,
    context: usize,
    policy: PathPolicy,
}

struct ParsedFile {
    file: FileHits,
    src: Option<Arc<Source>>,
    outline: Option<Arc<Outline>>,
    scopes: Option<ScopeIndex>,
    ranked: Vec<RankedHit>,
    best_tier: HitTier,
    best_def_rank: u8,
}

struct FileView<'a> {
    file: &'a FileHits,
    src: Option<&'a Arc<Source>>,
    outline: Option<&'a Arc<Outline>>,
    scopes: Option<&'a ScopeIndex>,
    ranked: &'a [RankedHit],
}

impl ParsedFile {
    fn view(&self) -> FileView<'_> {
        FileView {
            file: &self.file,
            src: self.src.as_ref(),
            outline: self.outline.as_ref(),
            scopes: self.scopes.as_ref(),
            ranked: &self.ranked,
        }
    }
}

enum SearchEntry {
    Parsed(ParsedFile),
    Pending(FileHits),
}

struct EntrySlot {
    entry: SearchEntry,
    tier: HitTier,
    def_rank: u8,
    path_score: (u8, u8),
    orig_idx: usize,
}

impl EntrySlot {
    fn file(&self) -> &FileHits {
        match &self.entry {
            SearchEntry::Parsed(p) => &p.file,
            SearchEntry::Pending(f) => f,
        }
    }
}

enum AutoSource<'a> {
    Parsed(&'a ParsedFile),
    Raw(&'a FileHits),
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

pub(crate) fn symbol_is_test(o: &Outline, mut i: usize) -> bool {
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

pub(crate) fn file_is_test(o: &Outline) -> bool {
    o.file_attrs.iter().any(|a| {
        a == "test"
            || a.strip_prefix("cfg(")
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(cfg_inner_has_test)
    })
}

fn is_deprecated_attr(attr: &str) -> bool {
    attr == "deprecated"
        || attr.starts_with("deprecated(")
        || attr.starts_with("deprecated =")
        || attr.starts_with("deprecated=")
        || attr.ends_with(".deprecated")
        || attr.contains(".deprecated(")
}

fn is_key_symbol_attr(attr: &str) -> bool {
    attr.starts_with("cfg(")
        || attr.starts_with("cfg_attr(")
        || attr.starts_with("target_feature(")
        || is_deprecated_attr(attr)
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
            || is_deprecated_attr(a)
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

fn source_line(src: &Source, row: u32) -> Option<(usize, &[u8])> {
    let &start = src.lines.get(row as usize)?;
    let start = start as usize;
    if start > src.data.len() {
        return None;
    }
    let mut end = src
        .lines
        .get(row as usize + 1)
        .map(|&x| x as usize)
        .unwrap_or(src.data.len())
        .min(src.data.len());
    if end > start && src.data[end - 1] == b'\n' {
        end -= 1;
    }
    if end > start && src.data[end - 1] == b'\r' {
        end -= 1;
    }
    Some((start, &src.data[start..end]))
}

fn trim_match_bounds(line: &[u8], mut s: usize, mut e: usize) -> (usize, usize) {
    while s < e && line[s].is_ascii_whitespace() {
        s += 1;
    }
    while e > s && line[e - 1].is_ascii_whitespace() {
        e -= 1;
    }
    (s, e)
}

fn span_kind_to_tag(k: SpanKind) -> HitSpanTag {
    match k {
        SpanKind::Comment | SpanKind::DirectiveComment => HitSpanTag::Comment,
        SpanKind::String => HitSpanTag::String,
        SpanKind::Import => HitSpanTag::Import,
        SpanKind::ReExport => HitSpanTag::ReExport,
    }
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

fn is_comment_or_string(o: &Outline, byte_off: usize) -> bool {
    matches!(
        o.span_kind_at(byte_off.min(u32::MAX as usize) as u32),
        Some(SpanKind::Comment | SpanKind::DirectiveComment | SpanKind::String)
    )
}

fn is_comment_span(o: &Outline, byte_off: usize) -> bool {
    matches!(
        o.span_kind_at(byte_off.min(u32::MAX as usize) as u32),
        Some(SpanKind::Comment | SpanKind::DirectiveComment)
    )
}

fn scan_balanced(
    o: &Outline,
    line_start: usize,
    line: &[u8],
    start: usize,
    open: u8,
    close: u8,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < line.len() {
        if !is_comment_or_string(o, line_start + i) {
            if line[i] == open {
                depth += 1;
            } else if line[i] == close {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
        }
        i += 1;
    }
    None
}

fn skip_inline_attrs(src: &Source, o: &Outline, line_start: usize, line: &[u8]) -> usize {
    let mut pos = 0;
    loop {
        while pos < line.len() && line[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= line.len() || is_comment_span(o, line_start + pos) {
            return line.len();
        }
        if line[pos..].starts_with(b"#[") {
            let Some(next) = scan_balanced(o, line_start, line, pos + 1, b'[', b']') else {
                return line.len();
            };
            pos = next;
            continue;
        }
        if line[pos] == b'@' && src.lang != Some(LangId::ObjC) {
            pos += 1;
            while pos < line.len()
                && (line[pos].is_ascii_alphanumeric() || matches!(line[pos], b'_' | b'.' | b'$'))
            {
                pos += 1;
            }
            let after_ident = pos;
            while pos < line.len() && line[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if pos < line.len() && line[pos] == b'(' {
                let Some(next) = scan_balanced(o, line_start, line, pos, b'(', b')') else {
                    return line.len();
                };
                pos = next;
            } else {
                pos = after_ident;
            }
            continue;
        }
        return pos;
    }
}

fn update_delim_depth(
    mut depth: i32,
    o: &Outline,
    line_start: usize,
    line: &[u8],
) -> (i32, Option<usize>) {
    let mut closed_at = None;
    for (i, &b) in line.iter().enumerate() {
        if is_comment_or_string(o, line_start + i) {
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = (depth - 1).max(0);
                if depth == 0 {
                    closed_at = Some(i + 1);
                }
            }
            _ => {}
        }
    }
    (depth, closed_at)
}

fn has_code_after(o: &Outline, line_start: usize, line: &[u8], from: usize) -> bool {
    let mut i = from;
    while i < line.len() && line[i].is_ascii_whitespace() {
        i += 1;
    }
    i < line.len() && !is_comment_span(o, line_start + i)
}

fn decl_header_line(src: &Source, o: &Outline, s: &Symbol) -> u32 {
    let mut row = s.def;
    let mut depth = 0i32;
    while row <= s.end {
        let Some((line_start, line)) = source_line(src, row) else {
            break;
        };
        if depth > 0 {
            let (next_depth, closed_at) = update_delim_depth(depth, o, line_start, line);
            depth = next_depth;
            if depth == 0
                && let Some(pos) = closed_at
                && has_code_after(o, line_start, line, pos)
            {
                return row;
            }
            row += 1;
            continue;
        }
        let leading = line.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let trimmed = &line[leading..];
        if trimmed.is_empty() || is_comment_span(o, line_start + leading) {
            row += 1;
            continue;
        }
        let is_attr = trimmed.starts_with(b"#[")
            || (trimmed.starts_with(b"@") && src.lang != Some(LangId::ObjC));
        if is_attr {
            let rest = skip_inline_attrs(src, o, line_start, line);
            if rest < line.len() {
                return row;
            }
            let (next_depth, _) = update_delim_depth(0, o, line_start + leading, trimmed);
            depth = next_depth;
            row += 1;
            continue;
        }
        return row;
    }
    s.def
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn word_at(line: &[u8], pos: usize, kw: &[u8]) -> bool {
    if !line[pos..].starts_with(kw) {
        return false;
    }
    let before_ok = pos == 0 || !is_ident_byte(line[pos - 1]);
    let end = pos + kw.len();
    let after_ok = end == line.len() || !is_ident_byte(line[end]);
    before_ok && after_ok
}

fn preceding_word_is(line: &[u8], pos: usize, kw: &[u8]) -> bool {
    let mut end = pos;
    while end > 0 && line[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if end < kw.len() || &line[end - kw.len()..end] != kw {
        return false;
    }
    end == kw.len() || !is_ident_byte(line[end - kw.len() - 1])
}

fn find_decl_name_span(
    src: &Source,
    o: &Outline,
    s: &Symbol,
    line_start: usize,
    line: &[u8],
) -> Option<(usize, usize)> {
    let name = if src.lang == Some(LangId::ObjC) {
        s.name
            .as_bytes()
            .split(|&b| b == b':')
            .next()
            .unwrap_or(b"")
    } else {
        s.name.as_bytes()
    };
    if name.is_empty() || name == b"_" {
        return None;
    }
    let mut scan_start = skip_inline_attrs(src, o, line_start, line);
    if scan_start >= line.len() {
        return None;
    }
    if src.lang == Some(LangId::Go) && word_at(line, scan_start, b"func") {
        let mut p = scan_start + 4;
        while p < line.len() && line[p].is_ascii_whitespace() {
            p += 1;
        }
        if p < line.len()
            && line[p] == b'('
            && let Some(after_recv) = scan_balanced(o, line_start, line, p, b'(', b')')
        {
            scan_start = after_recv;
        }
    } else if src.lang == Some(LangId::ObjC) && matches!(line[scan_start], b'-' | b'+') {
        let mut p = scan_start + 1;
        while p < line.len() && line[p].is_ascii_whitespace() {
            p += 1;
        }
        if p < line.len()
            && line[p] == b'('
            && let Some(after_ret) = scan_balanced(o, line_start, line, p, b'(', b')')
        {
            scan_start = after_ret;
        }
    }
    let mut header_end = line.len();
    let mut j = scan_start;
    while j < line.len() {
        if is_comment_span(o, line_start + j) {
            header_end = j;
            break;
        }
        if matches!(
            o.span_kind_at((line_start + j).min(u32::MAX as usize) as u32),
            Some(SpanKind::String)
        ) {
            j += 1;
            continue;
        }
        let b = line[j];
        if b == b'('
            && src.lang == Some(LangId::Rust)
            && preceding_word_is(line, j, b"pub")
            && let Some(after_vis) = scan_balanced(o, line_start, line, j, b'(', b')')
        {
            j = after_vis;
            continue;
        }
        if matches!(b, b'(' | b'{' | b'=' | b';' | b'<' | b'[') {
            header_end = j;
            break;
        }
        if b == b':' && !matches!(src.lang, Some(LangId::Lua | LangId::Luau | LangId::Bash)) {
            let prev_colon = j > 0 && line[j - 1] == b':';
            let next_colon = j + 1 < line.len() && line[j + 1] == b':';
            if !prev_colon && !next_colon {
                header_end = j;
                break;
            }
        }
        if word_at(line, j, b"extends") || word_at(line, j, b"implements") {
            header_end = j;
            break;
        }
        j += 1;
    }
    let header = &line[scan_start..header_end];
    let mut found = None;
    let mut off = 0;
    while off + name.len() <= header.len() {
        let Some(rel) = memchr::memmem::find(&header[off..], name) else {
            break;
        };
        let pos = scan_start + off + rel;
        let end = pos + name.len();
        let left_ok = pos == 0 || !is_ident_byte(line[pos - 1]);
        let right_ok = end == line.len() || !is_ident_byte(line[end]);
        if left_ok
            && right_ok
            && o.span_kind_at((line_start + pos).min(u32::MAX as usize) as u32)
                .is_none()
        {
            found = Some((pos, end));
        }
        off += rel + 1;
    }
    found
}

fn match_decl_name(
    src: &Source,
    o: &Outline,
    s: &Symbol,
    line0: u32,
    matcher: &RegexMatcher,
) -> Option<bool> {
    if matches!(
        s.kind,
        Kind::Impl | Kind::Heading | Kind::Key | Kind::Section
    ) {
        return None;
    }
    if decl_header_line(src, o, s) != line0 {
        return None;
    }
    let (line_start, line) = source_line(src, line0)?;
    let (ns, ne) = find_decl_name_span(src, o, s, line_start, line)?;
    let mut best: Option<bool> = None;
    let _ = matcher.find_iter(line, |m| {
        let (ms, me) = trim_match_bounds(line, m.start(), m.end());
        if ms < me && ms < ne && ns < me {
            let k1 = o.span_kind_at((line_start + ms).min(u32::MAX as usize) as u32);
            let k2 = o.span_kind_at((line_start + me - 1).min(u32::MAX as usize) as u32);
            if k1.is_none() && k2.is_none() {
                if ms == ns && me == ne {
                    best = Some(true);
                    return false;
                }
                best = Some(false);
            }
        }
        true
    });
    best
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
    let (start, line_bytes) = source_line(src, line0)?;
    if start >= src.data.len() {
        return None;
    }
    let mut best: Option<Option<HitSpanTag>> = None;
    let _ = matcher.find_iter(line_bytes, |m| {
        let (ms, me) = trim_match_bounds(line_bytes, m.start(), m.end());
        let tag = if ms < me {
            let k1 = o
                .span_kind_at((start + ms).min(u32::MAX as usize) as u32)
                .map(span_kind_to_tag);
            let k2 = o
                .span_kind_at((start + me - 1).min(u32::MAX as usize) as u32)
                .map(span_kind_to_tag);
            match (k1, k2) {
                (Some(t1), Some(t2)) => {
                    if span_tag_priority(Some(t1)) <= span_tag_priority(Some(t2)) {
                        Some(t1)
                    } else {
                        Some(t2)
                    }
                }
                _ => None,
            }
        } else {
            o.span_kind_at((start + m.start()).min(u32::MAX as usize) as u32)
                .map(span_kind_to_tag)
        };
        if best.is_none_or(|b| span_tag_priority(tag) < span_tag_priority(b)) {
            best = Some(tag);
        }
        tag.is_some()
    });
    best.flatten()
}

fn classify_hit(
    h: &Hit,
    rel_path: &str,
    path: &Path,
    src: Option<&Arc<Source>>,
    o: Option<&Arc<Outline>>,
    ctx: &AnalyzeCtx<'_>,
) -> HitMeta {
    let line0 = h.line.saturating_sub(1);
    let sym = o.and_then(|o| owner(o, line0));
    if !h.is_match {
        return HitMeta {
            sym,
            span: None,
            is_def: false,
            def_rank: 0,
            tier: HitTier::Context,
        };
    }
    let ast = ctx.req.ast;
    let matcher = ctx.matcher;
    let policy = ctx.policy;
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
    let vendor = !policy.waive_vendor && is_vendor_or_generated_path(rel_path);
    let ast_test = match (sym, o) {
        (Some(i), Some(o)) => symbol_is_test(o, i),
        (None, Some(o)) => file_is_test(o),
        _ => false,
    };
    let in_test = !policy.waive_test && (ast_test || is_test_path(rel_path));
    let non_prod = !policy.waive_non_prod && is_non_prod_dir(rel_path);
    let decl_match = if code && !ast && span.is_none() {
        match (sym, src, o) {
            (Some(i), Some(s), Some(o)) => match_decl_name(s, o, &o.symbols[i], line0, matcher),
            _ => None,
        }
    } else {
        None
    };
    let is_def = decl_match.is_some();
    let exact_def = decl_match == Some(true);
    let def_rank = if is_def {
        body_def_rank(rel_path, src, o, sym)
    } else {
        0
    };
    let tier = if vendor {
        if !code {
            HitTier::Vendor
        } else {
            match span {
                None if is_def => HitTier::VendorDef,
                Some(HitSpanTag::String | HitSpanTag::Comment) => HitTier::VendorLiteral,
                _ => HitTier::Vendor,
            }
        }
    } else if md {
        HitTier::Doc
    } else if in_test {
        if !code {
            HitTier::TestUsage
        } else {
            match span {
                None if is_def => HitTier::TestDef,
                None => HitTier::TestUsage,
                Some(HitSpanTag::ReExport | HitSpanTag::Import) => HitTier::TestImport,
                Some(HitSpanTag::String | HitSpanTag::Comment) => HitTier::TestLiteral,
            }
        }
    } else if non_prod {
        if !code {
            HitTier::NonProdUsage
        } else {
            match span {
                None if is_def => HitTier::NonProdDef,
                Some(HitSpanTag::String | HitSpanTag::Comment) => HitTier::NonProdLiteral,
                _ => HitTier::NonProdUsage,
            }
        }
    } else if !code {
        HitTier::Plain
    } else {
        match span {
            None if exact_def => HitTier::ProdExactDef,
            None if is_def => HitTier::ProdDef,
            None => HitTier::ProdUsage,
            Some(HitSpanTag::ReExport) => HitTier::ProdReExport,
            Some(HitSpanTag::Import) => HitTier::ProdImport,
            Some(HitSpanTag::String) => HitTier::ProdString,
            Some(HitSpanTag::Comment) => HitTier::ProdComment,
        }
    };
    HitMeta {
        sym,
        span,
        is_def,
        def_rank,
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
        if output == Output::Scopes {
            let mut buckets: Vec<(Option<usize>, Vec<RankedHit>)> = Vec::new();
            for hunk in hunks {
                let sym = hunk
                    .iter()
                    .find(|(h, _)| h.is_match)
                    .or_else(|| hunk.first())
                    .and_then(|(_, m)| m.sym);
                if let Some(s) = sym {
                    if let Some((_, b)) = buckets.iter_mut().find(|(k, _)| *k == Some(s)) {
                        b.extend(hunk);
                    } else {
                        buckets.push((Some(s), hunk));
                    }
                } else {
                    buckets.push((None, hunk));
                }
            }
            buckets.sort_by_key(|(_, g)| {
                let best = g
                    .iter()
                    .filter(|(h, _)| h.is_match)
                    .map(|(_, m)| m.tier)
                    .min()
                    .unwrap_or(HitTier::Context);
                let first = g.first().map(|(h, _)| h.line).unwrap_or(u32::MAX);
                (best, first)
            });
            return buckets.into_iter().flat_map(|(_, g)| g).collect();
        }
        hunks.sort_by_key(|g| {
            let best = g
                .iter()
                .filter(|(h, _)| h.is_match)
                .map(|(_, m)| m.tier)
                .min()
                .unwrap_or(HitTier::Context);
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
                g.sort_by_key(|(h, m)| (m.tier, m.def_rank, h.line));
            }
        }
    }
    groups.sort_by_key(|(_, g)| {
        let best = g
            .iter()
            .filter(|(h, _)| h.is_match)
            .map(|(_, m)| (m.tier, m.def_rank))
            .min()
            .unwrap_or((HitTier::Context, 0));
        let first = g.iter().map(|(h, _)| h.line).min().unwrap_or(u32::MAX);
        (best, first)
    });
    groups.into_iter().flat_map(|(_, g)| g).collect()
}

fn apply_code_only_filter(
    f: &mut FileHits,
    classified: &mut Vec<RankedHit>,
    context: usize,
) -> bool {
    let orig_match_hits = classified.iter().filter(|(h, _)| h.is_match).count();
    let kept_match_lines: Vec<u32> = classified
        .iter()
        .filter(|(h, m)| h.is_match && !m.span.is_some_and(HitSpanTag::is_non_code_literal))
        .map(|(h, _)| h.line)
        .collect();
    let kept_match_hits = kept_match_lines.len();
    let unseen = f.matches.saturating_sub(orig_match_hits);
    if kept_match_hits == 0 && unseen == 0 {
        return false;
    }
    let ctx = context as u32;
    let mut filtered = Vec::with_capacity(classified.len());
    for (mut h, mut m) in classified.drain(..) {
        if h.is_match && m.span.is_some_and(HitSpanTag::is_non_code_literal) {
            if context > 0
                && kept_match_lines
                    .iter()
                    .any(|&ml| h.line.abs_diff(ml) <= ctx)
            {
                h.is_match = false;
                m.span = None;
                m.is_def = false;
                m.tier = HitTier::Context;
                filtered.push((h, m));
            }
            continue;
        }
        if !h.is_match {
            if context > 0
                && kept_match_lines
                    .iter()
                    .any(|&ml| h.line.abs_diff(ml) <= ctx)
            {
                filtered.push((h, m));
            }
            continue;
        }
        filtered.push((h, m));
    }
    *classified = filtered;
    let dropped = orig_match_hits.saturating_sub(kept_match_hits);
    f.matches = f.matches.saturating_sub(dropped).max(kept_match_hits);
    f.matches > 0
}

fn analyze_file(
    mut f: FileHits,
    rel_path: &str,
    src: Option<Arc<Source>>,
    outline: Option<Arc<Outline>>,
    scopes: Option<ScopeIndex>,
    ctx: &AnalyzeCtx<'_>,
) -> Option<ParsedFile> {
    let raw = ordered_hits(&f);
    let mut classified: Vec<RankedHit> = raw
        .into_iter()
        .map(|h| {
            let meta = classify_hit(&h, rel_path, &f.path, src.as_ref(), outline.as_ref(), ctx);
            (h, meta)
        })
        .collect();
    if ctx.req.code_only
        && !ctx.req.ast
        && is_code_lang(src.as_ref())
        && outline.is_some()
        && !apply_code_only_filter(&mut f, &mut classified, ctx.context)
    {
        return None;
    }
    let (best_tier, best_def_rank) = classified
        .iter()
        .filter(|(h, _)| h.is_match)
        .map(|(_, m)| (m.tier, m.def_rank))
        .min()
        .unwrap_or((HitTier::Plain, 0));
    let ranked = rank_hits(classified, ctx.req.output);
    Some(ParsedFile {
        file: f,
        src,
        outline,
        scopes,
        ranked,
        best_tier,
        best_def_rank,
    })
}

pub(crate) fn filter_code_only_file(
    e: &Engine,
    mut f: FileHits,
    matcher: &RegexMatcher,
    req: &SearchRequest,
    context: usize,
) -> Option<(FileHits, Option<Arc<Outline>>)> {
    let src = e.load_text(&f.path).ok();
    let outline = if e.limits.expired() {
        None
    } else {
        src.as_ref()
            .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
            .and_then(|s| e.outline(s))
    };
    if !req.code_only || req.ast || !is_code_lang(src.as_ref()) || outline.is_none() {
        return Some((f, outline));
    }
    let rel = e.ws.display(&f.path);
    let ctx = AnalyzeCtx {
        matcher,
        req,
        context,
        policy: PathPolicy::from_request(req),
    };
    let raw = ordered_hits(&f);
    let mut classified: Vec<RankedHit> = raw
        .into_iter()
        .map(|h| {
            let meta = classify_hit(&h, &rel, &f.path, src.as_ref(), outline.as_ref(), &ctx);
            (h, meta)
        })
        .collect();
    if !apply_code_only_filter(&mut f, &mut classified, context) {
        return None;
    }
    f.hits = classified.into_iter().map(|(h, _)| h).collect();
    Some((f, outline))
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

fn elided_symbol_targets(
    ranked: &[RankedHit],
    o: Option<&Outline>,
    shown_syms: &[usize],
    output: Output,
) -> Vec<(String, u32)> {
    let Some(o) = o else {
        return Vec::new();
    };
    let mut seen: Vec<usize> = Vec::new();
    let mut targets: Vec<(String, u32)> = Vec::new();
    for (h, meta) in ranked {
        if !h.is_match {
            continue;
        }
        let Some(i) = meta.sym else {
            continue;
        };
        if (output == Output::Symbols && shown_syms.contains(&i))
            || seen.contains(&i)
            || o.symbols[i].kind == Kind::Heading
        {
            continue;
        }
        let qname = o.qualified_name(i);
        let name = if !qname.contains(char::is_whitespace) {
            qname
        } else if !o.symbols[i].name.contains(char::is_whitespace) {
            o.symbols[i].name.clone()
        } else {
            continue;
        };
        seen.push(i);
        targets.push((name, h.line));
        if targets.len() >= 5 {
            break;
        }
    }
    targets
}

fn push_file_elision_marker(
    out: &mut String,
    disp: &str,
    rest: usize,
    tail: &[RankedHit],
    o: Option<&Outline>,
    shown_syms: &[usize],
    output: Output,
) {
    let targets = elided_symbol_targets(tail, o, shown_syms, output);
    if !targets.is_empty() {
        let list = targets
            .iter()
            .map(|(n, line)| format!("{n}:{line}"))
            .collect::<Vec<_>>()
            .join(", ");
        let first = &targets[0].0;
        out.push_str(&format!(
            "⋯ {} more in this file (in {list}; read {disp}#{first})\n",
            plural(rest, "match"),
        ));
    } else {
        out.push_str(&format!(
            "⋯ {} more in this file (search with path={disp})\n",
            plural(rest, "match"),
        ));
    }
}

struct RenderedFile {
    text: String,
    hit_budget: bool,
    complete_syms: usize,
    windowed_or_cut: bool,
    sent_ranges: Vec<(u32, u32)>,
}

fn push_dedup_ref(out: &mut String, disp: &str, src: &Source, o: &Outline, i: usize) {
    let s = &o.symbols[i];
    out.push_str(&format!(
        "Already sent in this session (@{:016x}): {}:{}-{} ({})\n",
        src.etag(),
        disp,
        s.start + 1,
        s.end + 1,
        o.qualified_name(i),
    ));
}

fn render_file_checked(
    e: &Engine,
    v: &FileView<'_>,
    output: Output,
    matcher: &RegexMatcher,
    numbers_budget: usize,
    tokens_budget: usize,
) -> RenderedFile {
    let f = v.file;
    let src = v.src;
    let o = v.outline;
    let scopes = v.scopes;
    let ranked = v.ranked;
    let mut out = String::new();
    push_file_header(&mut out, e, f, src, o, output == Output::Files);
    if output == Output::Files {
        return RenderedFile {
            text: out,
            hit_budget: false,
            complete_syms: 0,
            windowed_or_cut: false,
            sent_ranges: Vec::new(),
        };
    }
    let mut tok_counter = crate::tokens::Counter::default();
    let track_tokens = tokens_budget < usize::MAX;
    if track_tokens {
        tok_counter.feed(out.as_bytes());
    }
    let mut shown_syms: Vec<usize> = Vec::new();
    let mut cur: Option<Option<usize>> = None;
    let mut shown_matches = 0usize;
    let mut hit_budget = false;
    let mut complete_syms = 0usize;
    let mut windowed_or_cut = false;
    let mut sent_ranges: Vec<(u32, u32)> = Vec::new();
    let dedup = output == Output::Symbols && crate::engine::dedup_enabled();
    let mut printed: std::collections::HashSet<u32> = ranked.iter().map(|(h, _)| h.line).collect();
    for (idx, (h, meta)) in ranked.iter().enumerate() {
        let before_hit = out.len();
        let sym = meta.sym;
        if output == Output::Symbols
            && let (Some(i), Some(o), Some(src)) = (sym, o, src)
        {
            let s = &o.symbols[i];
            if shown_syms.contains(&i) {
                continue;
            }
            if s.end.saturating_sub(s.start) <= SYMBOL_INLINE_MAX_SPAN {
                if shown_matches > 0 && out.len() > numbers_budget {
                    let rest = f.matches.saturating_sub(shown_matches);
                    if rest > 0 {
                        hit_budget = true;
                        push_file_elision_marker(
                            &mut out,
                            &e.ws.display(&f.path),
                            rest,
                            &ranked[idx..],
                            Some(o.as_ref()),
                            &shown_syms,
                            output,
                        );
                    }
                    break;
                }
                shown_syms.push(i);
                if dedup && e.range_was_sent(src, s.start, s.end) {
                    push_dedup_ref(&mut out, &e.ws.display(&f.path), src, o, i);
                } else {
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
                    complete_syms += 1;
                    if dedup {
                        sent_ranges.push((s.start, s.end));
                    }
                }
                if track_tokens {
                    tok_counter.feed(&out.as_bytes()[before_hit..]);
                }
                shown_matches += ranked
                    .iter()
                    .filter(|(x, m)| x.is_match && m.sym == Some(i))
                    .count();
                cur = Some(Some(i));
                continue;
            } else {
                windowed_or_cut = true;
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
                context::push_scope_line(&mut out, index, src, *r, true, 300);
                if k == 0 && dropped > 0 {
                    out.push_str(&format!("⋯ {} more\n", plural(dropped, "level")));
                }
            }
        }
        push_hit_line(&mut out, h, meta.span, matcher);
        if track_tokens {
            tok_counter.feed(&out.as_bytes()[before_hit..]);
        }
        let over_tokens = track_tokens
            && (tok_counter.tokens() * e.token_scale()).ceil() as usize > tokens_budget;
        if shown_matches > 0 && (out.len() > numbers_budget || over_tokens) {
            out.truncate(before_hit);
            let rest = f.matches.saturating_sub(shown_matches);
            if rest > 0 {
                hit_budget = true;
                push_file_elision_marker(
                    &mut out,
                    &e.ws.display(&f.path),
                    rest,
                    &ranked[idx..],
                    o.map(|x| x.as_ref()),
                    &shown_syms,
                    output,
                );
            }
            break;
        }
        if h.is_match {
            shown_matches += 1;
        }
    }
    if f.hits.len() >= MAX_HITS_PER_FILE
        && f.matches > shown_matches
        && !out.contains("more in this file")
    {
        if output == Output::Symbols {
            windowed_or_cut = true;
        }
        out.push_str(&format!(
            "⋯ {} more matches in this file\n",
            f.matches - shown_matches
        ));
    }
    if output == Output::Symbols && hit_budget {
        windowed_or_cut = true;
    }
    RenderedFile {
        text: out,
        hit_budget,
        complete_syms,
        windowed_or_cut,
        sent_ranges,
    }
}

fn line_slice_fits(
    e: &Engine,
    src: &Source,
    a: usize,
    b: usize,
    max_bytes: usize,
    max_tokens: usize,
) -> bool {
    let mut tmp = String::new();
    render::push_lines(&mut tmp, src, a, b, true, render::MAX_LINE, usize::MAX);
    tmp.len() <= max_bytes && e.estimate(tmp.as_bytes()) <= max_tokens
}

fn render_symbols_windowed(
    e: &Engine,
    v: &FileView<'_>,
    matcher: &RegexMatcher,
    max_bytes: usize,
    max_tokens: usize,
) -> RenderedFile {
    let f = v.file;
    let src = v.src;
    let o = v.outline;
    let ranked = v.ranked;
    let disp = e.ws.display(&f.path);
    let mut out = String::new();
    push_file_header(&mut out, e, f, src, o, false);
    let mut shown_syms: Vec<usize> = Vec::new();
    let mut shown_lines: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut shown_matches = 0usize;
    let mut emitted_elision = false;
    let mut complete_syms = 0usize;
    let mut windowed_or_cut = false;
    let mut sent_ranges: Vec<(u32, u32)> = Vec::new();
    let dedup = crate::engine::dedup_enabled();
    let multi_match = f.matches > 1;
    let (elision_byte_pad, elision_tok_pad) = if multi_match { (72, 40) } else { (12, 8) };
    for (idx, (h, meta)) in ranked.iter().enumerate() {
        if !h.is_match {
            continue;
        }
        if shown_matches > 0
            && (out.len() + 64 >= max_bytes || e.estimate(out.as_bytes()) + 24 >= max_tokens)
        {
            let rest = f.matches.saturating_sub(shown_matches);
            if rest > 0 {
                push_file_elision_marker(
                    &mut out,
                    &disp,
                    rest,
                    &ranked[idx..],
                    o.map(|x| x.as_ref()),
                    &shown_syms,
                    Output::Symbols,
                );
                emitted_elision = true;
            }
            break;
        }
        if let (Some(i), Some(o), Some(src)) = (meta.sym, o, src) {
            if shown_syms.contains(&i) || src.line_count() == 0 {
                continue;
            }
            let before_sym = out.len();
            let s = &o.symbols[i];
            let max_ln = src.line_count().saturating_sub(1);
            let start_line = (s.start as usize).min(max_ln);
            let end_line = (s.end as usize).min(max_ln).max(start_line);
            if dedup && e.range_was_sent(src, start_line as u32, end_line as u32) {
                push_dedup_ref(&mut out, &disp, src, o, i);
                if shown_matches > 0
                    && (out.len() > max_bytes || e.estimate(out.as_bytes()) > max_tokens)
                {
                    out.truncate(before_sym);
                    let rest = f.matches.saturating_sub(shown_matches);
                    if rest > 0 {
                        push_file_elision_marker(
                            &mut out,
                            &disp,
                            rest,
                            &ranked[idx..],
                            Some(o.as_ref()),
                            &shown_syms,
                            Output::Symbols,
                        );
                        emitted_elision = true;
                    }
                    break;
                }
                shown_syms.push(i);
                let mut covered = 0usize;
                for (x, m) in ranked {
                    if x.is_match && m.sym == Some(i) {
                        shown_lines.insert(x.line);
                        covered += 1;
                    }
                }
                shown_matches += covered.max(1);
                continue;
            }
            let has_def = ranked.iter().any(|(_, m)| m.sym == Some(i) && m.is_def);
            symbol_header(&mut out, o, i, has_def);
            let match_line0 = (h.line.saturating_sub(1) as usize).clamp(start_line, end_line);
            let mut win_start = match_line0.saturating_sub(5).max(start_line);
            let avail_bytes = max_bytes
                .saturating_sub(out.len())
                .saturating_sub(elision_byte_pad);
            let avail_tokens = max_tokens
                .saturating_sub(e.estimate(out.as_bytes()))
                .saturating_sub(elision_tok_pad);
            while win_start < match_line0
                && !line_slice_fits(e, src, win_start, match_line0, avail_bytes, avail_tokens)
            {
                win_start += 1;
            }
            if win_start > start_line {
                out.push_str("⋯\n");
            }
            let start_len = out.len();
            let mut last_line = win_start;
            let mut line_counter = crate::tokens::Counter::default();
            for ln in win_start..=end_line {
                let before = out.len();
                render::push_lines(&mut out, src, ln, ln, true, render::MAX_LINE, usize::MAX);
                let mut probe = line_counter.clone();
                probe.feed(&out.as_bytes()[before..]);
                let est = (probe.tokens() * e.token_scale()).ceil() as usize;
                if ln > match_line0 && (out.len() - start_len > avail_bytes || est > avail_tokens) {
                    out.truncate(before);
                    break;
                }
                line_counter = probe;
                last_line = ln;
            }
            if last_line < end_line {
                out.push_str("⋯\n");
            }
            if shown_matches > 0
                && (out.len() > max_bytes || e.estimate(out.as_bytes()) > max_tokens)
            {
                out.truncate(before_sym);
                let rest = f.matches.saturating_sub(shown_matches);
                if rest > 0 {
                    push_file_elision_marker(
                        &mut out,
                        &disp,
                        rest,
                        &ranked[idx..],
                        Some(o.as_ref()),
                        &shown_syms,
                        Output::Symbols,
                    );
                    emitted_elision = true;
                }
                break;
            }
            if win_start > start_line || last_line < end_line {
                windowed_or_cut = true;
            } else {
                complete_syms += 1;
            }
            if dedup {
                sent_ranges.push((win_start as u32, last_line as u32));
            }
            shown_syms.push(i);
            let mut covered = 0usize;
            for (x, m) in ranked {
                if x.is_match
                    && m.sym == Some(i)
                    && (win_start..=last_line).contains(&(x.line.saturating_sub(1) as usize))
                {
                    shown_lines.insert(x.line);
                    covered += 1;
                }
            }
            shown_matches += covered.max(1);
            continue;
        }
        let before_hit = out.len();
        push_hit_line(&mut out, h, meta.span, matcher);
        if shown_matches > 0 && (out.len() > max_bytes || e.estimate(out.as_bytes()) > max_tokens) {
            out.truncate(before_hit);
            let rest = f.matches.saturating_sub(shown_matches);
            if rest > 0 {
                push_file_elision_marker(
                    &mut out,
                    &disp,
                    rest,
                    &ranked[idx..],
                    o.map(|x| x.as_ref()),
                    &shown_syms,
                    Output::Symbols,
                );
                emitted_elision = true;
            }
            break;
        }
        shown_lines.insert(h.line);
        shown_matches += 1;
    }
    if !emitted_elision && f.matches > shown_matches {
        let rest = f.matches.saturating_sub(shown_matches);
        let omitted: Vec<RankedHit> = ranked
            .iter()
            .filter(|(x, _)| x.is_match && !shown_lines.contains(&x.line))
            .cloned()
            .collect();
        push_file_elision_marker(
            &mut out,
            &disp,
            rest,
            &omitted,
            o.map(|x| x.as_ref()),
            &[],
            Output::Matches,
        );
    }
    RenderedFile {
        text: out,
        hit_budget: emitted_elision || windowed_or_cut,
        complete_syms,
        windowed_or_cut: windowed_or_cut || emitted_elision || f.matches > shown_matches,
        sent_ranges,
    }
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

fn price_symbols_file(
    e: &Engine,
    v: &FileView<'_>,
    matcher: &RegexMatcher,
    per_file_cap: usize,
    quote: &mut SymbolQuote,
) -> bool {
    let o = v.outline.map(|o| o.as_ref());
    let owners = hit_owners_from_ranked(v.ranked);
    let dedup = crate::engine::dedup_enabled();
    if let (Some(src), Some(o)) = (v.src, o) {
        for &i in &owners {
            let s = &o.symbols[i];
            if s.end.saturating_sub(s.start) <= SYMBOL_INLINE_MAX_SPAN
                && (!dedup || !e.range_was_sent(src, s.start, s.end))
            {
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
    let rendered = render_file_checked(e, v, Output::Symbols, matcher, per_file_cap, usize::MAX);
    quote.response.push_str(&rendered.text);
    rendered.hit_budget
}

fn resolve_auto_sources<'a>(
    e: &Engine,
    sources: impl Iterator<Item = AutoSource<'a>>,
    preamble: &str,
    ctx: &AnalyzeCtx<'_>,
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
    for item in sources {
        let owned_src;
        let owned_outline;
        let owned_ranked;
        let view = match item {
            AutoSource::Parsed(p) => p.view(),
            AutoSource::Raw(f) => {
                owned_src = e.load_text(&f.path).ok();
                owned_outline = owned_src
                    .as_ref()
                    .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
                    .and_then(|s| e.outline(s));
                let rel = e.ws.display(&f.path);
                owned_ranked = rank_hits(
                    ordered_hits(f)
                        .into_iter()
                        .map(|h| {
                            let m = classify_hit(
                                &h,
                                &rel,
                                &f.path,
                                owned_src.as_ref(),
                                owned_outline.as_ref(),
                                ctx,
                            );
                            (h, m)
                        })
                        .collect(),
                    Output::Auto,
                );
                FileView {
                    file: f,
                    src: owned_src.as_ref(),
                    outline: owned_outline.as_ref(),
                    scopes: None,
                    ranked: &owned_ranked,
                }
            }
        };
        let owners = hit_owners_from_ranked(view.ranked);
        census.distinct += owners.len();
        census.inlineable += owners
            .iter()
            .filter(|&&i| {
                view.src.is_some()
                    && view.outline.is_some_and(|o| {
                        o.symbols[i].end.saturating_sub(o.symbols[i].start)
                            <= SYMBOL_INLINE_MAX_SPAN
                    })
            })
            .count();
        if !full && census.distinct > policy.max_symbols {
            finished = false;
            break;
        }
        if price_symbols_file(e, &view, ctx.matcher, per_file_cap, &mut quote) {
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
    req: &SearchRequest,
    budget_tokens: usize,
    max_bytes: usize,
) -> Output {
    let ctx = AnalyzeCtx {
        matcher,
        req,
        context: 0,
        policy: PathPolicy::from_request(req),
    };
    resolve_auto_sources(
        e,
        files.iter().map(AutoSource::Raw),
        preamble,
        &ctx,
        budget_tokens,
        max_bytes,
    )
}

fn no_matches_message(e: &Engine, req: &SearchRequest, scope: &str, searched: usize) -> String {
    let mut t = if e.limits.stopped().is_some() {
        format!(
            "Nothing matched /{}/ in the {} searched in {scope} before discovery stopped.",
            req.pattern,
            plural(searched, "file")
        )
    } else if searched == 0 && (!req.globs.is_empty() || !req.paths.is_empty()) {
        if !req.globs.is_empty() {
            format!(
                "No matches for /{}/ in {scope}: 0 files matched globs [{}] (.gitignored files skipped).",
                req.pattern,
                req.globs.join(", ")
            )
        } else {
            format!(
                "No matches for /{}/ in {scope}: 0 searchable files matched path filter (.gitignored files skipped).",
                req.pattern
            )
        }
    } else {
        format!(
            "No matches for /{}/ in {scope} ({} searched; .gitignored files skipped).",
            req.pattern,
            plural(searched, "file")
        )
    };
    if searched > 0 {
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
        } else if req.literal && (req.pattern.contains('|') || req.pattern.contains(' ')) {
            t.push_str(" Note: literal=true searches exact text (not regex alternation or keywords); omit literal=true for regex.");
        }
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
    ctx: &AnalyzeCtx<'_>,
    eager_scopes: bool,
) -> Option<ParsedFile> {
    let rel = e.ws.display(&f.path);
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
    analyze_file(f, &rel, src, outline, scopes, ctx)
}

fn dir_bucket(rel: &str) -> String {
    let mut parts = rel
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".");
    let Some(first) = parts.next() else {
        return "./".to_string();
    };
    let Some(second) = parts.next() else {
        return "./".to_string();
    };
    if parts.next().is_some() {
        format!("{first}/{second}/")
    } else {
        format!("{first}/")
    }
}

fn path_dir_rank(rel: &str, policy: PathPolicy) -> u8 {
    if !policy.waive_vendor && is_vendor_or_generated_path(rel) {
        3
    } else if !policy.waive_test && is_test_path(rel) {
        2
    } else if !policy.waive_non_prod && is_non_prod_dir(rel) {
        1
    } else {
        0
    }
}

fn slot_is_test_file(e: &Engine, slot: &EntrySlot) -> bool {
    let disp = e.ws.display(&slot.file().path);
    if is_test_path(&disp) {
        return true;
    }
    if matches!(
        slot.tier,
        HitTier::TestDef | HitTier::TestUsage | HitTier::TestImport | HitTier::TestLiteral
    ) {
        return true;
    }
    matches!(
        &slot.entry,
        SearchEntry::Parsed(p) if p.outline.as_ref().is_some_and(|o| file_is_test(o))
    )
}

fn format_dirs_summary(
    e: &Engine,
    items: &[(String, usize)],
    policy: PathPolicy,
    max_tokens: usize,
) -> String {
    if items.is_empty() {
        return String::new();
    }
    struct Acc {
        files: usize,
        matches: usize,
        rank: u8,
    }
    let mut map: std::collections::HashMap<String, Acc> = std::collections::HashMap::new();
    for (disp, matches) in items {
        let dir = dir_bucket(disp);
        let rank = path_dir_rank(disp, policy);
        map.entry(dir)
            .and_modify(|a| {
                a.files += 1;
                a.matches += *matches;
                a.rank = a.rank.min(rank);
            })
            .or_insert(Acc {
                files: 1,
                matches: *matches,
                rank,
            });
    }
    let mut buckets: Vec<(String, Acc)> = map.into_iter().collect();
    buckets.sort_by(|(da, a), (db, b)| {
        (
            a.rank,
            std::cmp::Reverse(a.matches),
            std::cmp::Reverse(a.files),
            da.as_str(),
        )
            .cmp(&(
                b.rank,
                std::cmp::Reverse(b.matches),
                std::cmp::Reverse(b.files),
                db.as_str(),
            ))
    });
    let mut line = String::from("dirs: ");
    for (i, (dir, acc)) in buckets.iter().enumerate() {
        let item = format!(
            "{}{} ({}, {})",
            if i > 0 { ", " } else { "" },
            dir,
            plural(acc.files, "file"),
            plural(acc.matches, "match")
        );
        if i > 0
            && (i >= 8 || e.estimate(line.as_bytes()) + e.estimate(item.as_bytes()) > max_tokens)
        {
            line.push_str(", …");
            break;
        }
        line.push_str(&item);
    }
    line.push('\n');
    line
}

fn counter_without_range(out: &str, range: (usize, usize)) -> crate::tokens::Counter {
    let mut c = crate::tokens::Counter::default();
    c.feed(&out.as_bytes()[..range.0]);
    c.feed(&out.as_bytes()[range.1..]);
    c
}

fn estimate_without_range(e: &Engine, out: &str, range: (usize, usize)) -> usize {
    (counter_without_range(out, range).tokens() * e.token_scale()).ceil() as usize
}

fn body_cut_before_limit(
    out: &str,
    skip: Option<(usize, usize)>,
    body_limit: f32,
    scale: f32,
    strip_dangling_headers: bool,
) -> usize {
    let bytes = out.as_bytes();
    let first_end = memchr::memchr(b'\n', bytes).map_or(bytes.len(), |i| i + 1);
    let mut c = crate::tokens::Counter::default();
    let mut cut = 0usize;
    let mut start = 0usize;
    while start < bytes.len() {
        if let Some((fs, fe)) = skip
            && start == fs
        {
            if cut == fs {
                cut = fe;
            }
            start = fe;
            continue;
        }
        let end = memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |i| start + i + 1);
        c.feed(&bytes[start..end]);
        if c.tokens() * scale > body_limit {
            break;
        }
        cut = end;
        start = end;
    }
    if cut < first_end {
        cut = first_end;
    }
    let min_keep = skip.map_or(first_end, |(_, fe)| fe.max(first_end));
    if strip_dangling_headers {
        while cut > min_keep {
            let prev = &out[..cut];
            let trimmed = prev.strip_suffix('\n').unwrap_or(prev);
            let last_start = trimmed.rfind('\n').map_or(0, |i| i + 1);
            let last_line = &trimmed[last_start..];
            if last_line.starts_with("==> ") || last_line.starts_with('[') {
                cut = last_start;
            } else {
                break;
            }
        }
    }
    cut
}

fn append_footer_within_budget(
    e: &Engine,
    out: &mut String,
    footer: &str,
    budget: usize,
    strip_dangling_headers: bool,
    flow_range: Option<(usize, usize)>,
) -> (usize, usize) {
    let mut pre_len = out.len();
    let limit = crate::engine::budget_limit(budget) as f32;
    let scale = e.token_scale();
    if footer.is_empty() {
        if let Some((fs, fe)) = flow_range
            && out[fe..].contains("==> ")
            && crate::tokens::estimate(out.as_bytes()) * scale > limit
        {
            let flow_len = fe - fs;
            if counter_without_range(out, (fs, fe)).tokens() * scale <= limit {
                out.drain(fs..fe);
                return (out.len(), flow_len);
            }
            let fit_limit = (limit - crate::tokens::FIT_TEXT_RESERVE).max(0.0);
            let cut_with =
                body_cut_before_limit(out, None, fit_limit, scale, strip_dangling_headers);
            if cut_with <= fe
                && body_cut_before_limit(
                    out,
                    Some((fs, fe)),
                    fit_limit,
                    scale,
                    strip_dangling_headers,
                ) > fe
            {
                out.drain(fs..fe);
                let (_, kept) = e.enforce_budget_kept(out, budget);
                return (kept, flow_len);
            }
        }
        return (e.enforce_budget_kept(out, budget).1, 0);
    }
    let mut full = crate::tokens::Counter::default();
    full.feed(out.as_bytes());
    full.feed(footer.as_bytes());
    if full.tokens() * scale <= limit {
        out.push_str(footer);
        return (pre_len, 0);
    }
    let trunc_marker = "⋯ truncated\n";
    let reserved = (crate::tokens::estimate(footer.as_bytes())
        + crate::tokens::estimate(trunc_marker.as_bytes()))
        * scale;
    let body_limit = (limit - reserved).max(0.0);
    let mut cut = body_cut_before_limit(out, None, body_limit, scale, strip_dangling_headers);
    let mut stripped_flow = 0usize;
    if let Some((fs, fe)) = flow_range
        && cut <= fe
        && out[fe..].contains("==> ")
    {
        let mut full_no_flow = counter_without_range(out, (fs, fe));
        full_no_flow.feed(footer.as_bytes());
        if full_no_flow.tokens() * scale <= limit {
            stripped_flow = fe - fs;
            out.drain(fs..fe);
            pre_len -= stripped_flow;
            out.push_str(footer);
            return (pre_len, stripped_flow);
        }
        if body_cut_before_limit(
            out,
            Some((fs, fe)),
            body_limit,
            scale,
            strip_dangling_headers,
        ) > fe
        {
            stripped_flow = fe - fs;
            out.drain(fs..fe);
            pre_len -= stripped_flow;
            cut = body_cut_before_limit(out, None, body_limit, scale, strip_dangling_headers);
        }
    }
    let kept = cut.min(pre_len);
    if cut < out.len() {
        out.truncate(cut);
        out.push_str(trunc_marker);
    }
    out.push_str(footer);
    let mut final_c = crate::tokens::Counter::default();
    final_c.feed(out.as_bytes());
    if final_c.tokens() * scale > limit {
        let (was_cut, kept_after) = e.enforce_budget_kept(out, budget);
        if was_cut {
            return (kept.min(kept_after), stripped_flow);
        }
    }
    (kept, stripped_flow)
}

fn tier_weight(tier: HitTier) -> usize {
    match tier {
        HitTier::ProdExactDef => 12,
        HitTier::ProdDef => 10,
        HitTier::ProdUsage | HitTier::ProdReExport => 7,
        HitTier::ProdImport | HitTier::Plain => 5,
        HitTier::NonProdDef
        | HitTier::NonProdUsage
        | HitTier::TestDef
        | HitTier::TestUsage
        | HitTier::TestImport => 3,
        HitTier::ProdString
        | HitTier::ProdComment
        | HitTier::Doc
        | HitTier::NonProdLiteral
        | HitTier::TestLiteral
        | HitTier::VendorDef
        | HitTier::Vendor
        | HitTier::VendorLiteral
        | HitTier::Context => 1,
    }
}

fn is_strong_prod(tier: HitTier) -> bool {
    matches!(
        tier,
        HitTier::ProdExactDef
            | HitTier::ProdDef
            | HitTier::ProdUsage
            | HitTier::ProdReExport
            | HitTier::ProdImport
            | HitTier::Plain
    )
}

fn is_weak_tail(tier: HitTier) -> bool {
    matches!(
        tier,
        HitTier::ProdString
            | HitTier::ProdComment
            | HitTier::Doc
            | HitTier::NonProdLiteral
            | HitTier::TestLiteral
            | HitTier::VendorDef
            | HitTier::Vendor
            | HitTier::VendorLiteral
    )
}

fn file_slot_weight(tier: HitTier, matches: usize) -> usize {
    let demand = 1 + (matches.max(1).ilog2() as usize).min(3);
    tier_weight(tier) * demand
}

#[derive(Clone, Copy)]
struct PackingBudget {
    remaining_bytes: usize,
    remaining_tokens: usize,
    max_bytes: usize,
    budget_tokens: usize,
    has_strong_prod: bool,
}

fn final_file_budget(
    remaining_bytes: usize,
    remaining_tokens: usize,
    output: Output,
) -> (usize, usize) {
    if output == Output::Symbols {
        (remaining_bytes.max(2000), usize::MAX)
    } else {
        (
            remaining_bytes.saturating_sub(96).max(240),
            remaining_tokens.saturating_sub(64).max(60),
        )
    }
}

fn per_file_budget(
    slot: &EntrySlot,
    rest: &[EntrySlot],
    pb: PackingBudget,
    output: Output,
) -> (usize, usize) {
    if rest.is_empty() {
        return final_file_budget(pb.remaining_bytes, pb.remaining_tokens, output);
    }
    if output == Output::Symbols {
        return (
            pb.remaining_bytes
                .min((pb.max_bytes / 2).max(2000))
                .max(600),
            usize::MAX,
        );
    }
    if pb.has_strong_prod && !is_strong_prod(slot.tier) {
        let footer_tok_reserve = (pb.budget_tokens / 4).min(115);
        let rem_b = pb.remaining_bytes.saturating_sub(96);
        let rem_t = pb
            .remaining_tokens
            .saturating_sub(footer_tok_reserve.saturating_add(56));
        if is_weak_tail(slot.tier) {
            let used_b = pb.max_bytes.saturating_sub(pb.remaining_bytes);
            let used_t = pb.budget_tokens.saturating_sub(pb.remaining_tokens);
            let cliff_b = (pb.max_bytes.saturating_mul(85) / 100)
                .saturating_sub(used_b)
                .saturating_sub(96);
            let cliff_t = (pb.budget_tokens.saturating_mul(85) / 100)
                .saturating_sub(used_t)
                .saturating_sub(56);
            return (
                (pb.max_bytes / 4).max(600).min(rem_b).min(cliff_b),
                (pb.budget_tokens / 4).max(200).min(rem_t).min(cliff_t),
            );
        }
        return (
            (pb.max_bytes / 3).max(800).min(rem_b),
            (pb.budget_tokens / 3).max(260).min(rem_t),
        );
    }
    let peers = &rest[..rest.len().min(7)];
    let slot_is_strong = is_strong_prod(slot.tier);
    let my_w = file_slot_weight(slot.tier, slot.file().matches);
    let mut total_w = my_w;
    let mut reserved_bytes = 0usize;
    let mut reserved_tokens = 0usize;
    let mut active_peers = 0usize;
    let mut has_tail_files = rest.len() > peers.len();
    for p in peers {
        let same_class = if slot_is_strong {
            is_strong_prod(p.tier)
        } else {
            !is_weak_tail(p.tier) || is_weak_tail(slot.tier)
        };
        if !same_class {
            has_tail_files = true;
            continue;
        }
        total_w += file_slot_weight(p.tier, p.file().matches);
        active_peers += 1;
        let m = p.file().matches.min(4);
        reserved_bytes += 96 + m * 80;
        reserved_tokens += 48 + m * 32;
    }
    let footer_tok_reserve = if has_tail_files || rest.len() >= 4 {
        (pb.budget_tokens / 4).min(115)
    } else {
        0
    };
    let usable_tokens = pb.remaining_tokens.saturating_sub(footer_tok_reserve);
    if active_peers == 0 {
        return (
            pb.remaining_bytes
                .min((pb.max_bytes * 3 / 4).max(1200))
                .max(240),
            usable_tokens
                .min((pb.budget_tokens * 3 / 4).max(400))
                .saturating_sub(48)
                .max(80),
        );
    }
    let equal_b_floor = pb.remaining_bytes / (active_peers + 1);
    let capped_b_reserve = reserved_bytes.min(equal_b_floor * active_peers);
    let after_b_reserve = pb.remaining_bytes.saturating_sub(capped_b_reserve);
    let weighted_b = pb.remaining_bytes.saturating_mul(my_w) / total_w.max(1);
    let byte_cap = weighted_b
        .min(after_b_reserve)
        .min(pb.max_bytes / 2)
        .max(220);

    let equal_t_floor = usable_tokens / (active_peers + 1);
    let capped_t_reserve = reserved_tokens.min(equal_t_floor * active_peers);
    let after_t_reserve = usable_tokens.saturating_sub(capped_t_reserve);
    let weighted_t = usable_tokens.saturating_mul(my_w) / total_w.max(1);
    let tok_cap = weighted_t
        .min(after_t_reserve)
        .min(pb.budget_tokens / 2)
        .saturating_sub(48)
        .max(60);

    (byte_cap, tok_cap)
}

fn slot_hit_symbols(slot: &EntrySlot, max_syms: usize) -> Vec<String> {
    let SearchEntry::Parsed(parsed) = &slot.entry else {
        return Vec::new();
    };
    let Some(o) = parsed.outline.as_ref() else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for (h, meta) in &parsed.ranked {
        if !h.is_match {
            continue;
        }
        let Some(i) = meta.sym else {
            continue;
        };
        if seen.contains(&i) || o.symbols[i].kind == Kind::Heading {
            continue;
        }
        let q = o.qualified_name(i);
        let label = if q.len() <= 28 && !q.contains(char::is_whitespace) {
            q
        } else if !o.symbols[i].name.contains(char::is_whitespace) {
            o.symbols[i].name.clone()
        } else {
            continue;
        };
        seen.push(i);
        out.push(label);
        if out.len() >= max_syms {
            break;
        }
    }
    out
}

const GROUP_MIN_PATHS: usize = 4;
const GROUP_MIN_PREFIX_BYTES: usize = 12;
const FILES_GROUP_LINE_WIDTH: usize = 8;
const DIAG_MAX_ALLOCS: usize = 64;

fn search_debug_enabled() -> bool {
    std::env::var_os("SPEEDREAD_SEARCH_DEBUG").is_some_and(|v| v == "1")
}

impl HitTier {
    fn label(self) -> &'static str {
        match self {
            HitTier::ProdExactDef => "prod_exact_def",
            HitTier::ProdDef => "prod_def",
            HitTier::ProdUsage => "prod_usage",
            HitTier::ProdReExport => "prod_re_export",
            HitTier::ProdImport => "prod_import",
            HitTier::Plain => "plain",
            HitTier::NonProdDef => "non_prod_def",
            HitTier::NonProdUsage => "non_prod_usage",
            HitTier::TestDef => "test_def",
            HitTier::TestUsage => "test_usage",
            HitTier::TestImport => "test_import",
            HitTier::ProdString => "prod_string",
            HitTier::ProdComment => "prod_comment",
            HitTier::Doc => "doc",
            HitTier::NonProdLiteral => "non_prod_literal",
            HitTier::TestLiteral => "test_literal",
            HitTier::VendorDef => "vendor_def",
            HitTier::Vendor => "vendor",
            HitTier::VendorLiteral => "vendor_literal",
            HitTier::Context => "context",
        }
    }
}

#[derive(serde::Serialize)]
struct FileAllocDiag {
    path: String,
    tier: &'static str,
    byte_cap: usize,
    token_cap: usize,
    emitted_bytes: usize,
    emitted_tokens: usize,
}

#[derive(serde::Serialize)]
struct SearchDiag {
    pattern: String,
    requested_output: Output,
    output: Output,
    budget_tokens: usize,
    max_bytes: usize,
    files_scanned: usize,
    files_matched: usize,
    parse_limit: usize,
    parsed_files: usize,
    pending_files: usize,
    tier_counts: std::collections::BTreeMap<&'static str, usize>,
    rendered_files: usize,
    overflow_files: usize,
    allocations: Vec<FileAllocDiag>,
    cutoff_reason: &'static str,
    final_bytes: usize,
    final_tokens: usize,
}

impl SearchDiag {
    fn new(
        req: &SearchRequest,
        budget_tokens: usize,
        max_bytes: usize,
        files_scanned: usize,
    ) -> Self {
        SearchDiag {
            pattern: req.pattern.clone(),
            requested_output: req.output,
            output: req.output,
            budget_tokens,
            max_bytes,
            files_scanned,
            files_matched: 0,
            parse_limit: RANK_PARSE_LIMIT,
            parsed_files: 0,
            pending_files: 0,
            tier_counts: std::collections::BTreeMap::new(),
            rendered_files: 0,
            overflow_files: 0,
            allocations: Vec::new(),
            cutoff_reason: "none",
            final_bytes: 0,
            final_tokens: 0,
        }
    }

    fn record_alloc(&mut self, alloc: FileAllocDiag) {
        if self.allocations.len() < DIAG_MAX_ALLOCS {
            self.allocations.push(alloc);
        }
    }

    fn emit(&mut self, e: &Engine, out: &str) {
        self.final_bytes = out.len();
        self.final_tokens = e.estimate(out.as_bytes());
        if let Ok(line) = serde_json::to_string(self) {
            eprintln!("{line}");
        }
    }
}

fn assign_dir_groups<'a>(paths: &[&'a str]) -> Vec<Option<&'a str>> {
    let mut assigned = vec![None; paths.len()];
    if paths.len() < GROUP_MIN_PATHS {
        return assigned;
    }
    let mut by_prefix: std::collections::HashMap<&'a str, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, &path) in paths.iter().enumerate() {
        for (idx, _) in path.match_indices('/') {
            let prefix = &path[..=idx];
            if prefix.len() >= GROUP_MIN_PREFIX_BYTES {
                by_prefix.entry(prefix).or_default().push(i);
            }
        }
    }
    let mut candidates: Vec<(&'a str, Vec<usize>)> = by_prefix
        .into_iter()
        .filter(|(_, idxs)| idxs.len() >= GROUP_MIN_PATHS)
        .collect();
    if candidates.is_empty() {
        return assigned;
    }
    candidates.sort_by(|(a, _), (b, _)| {
        (std::cmp::Reverse(a.len()), *a).cmp(&(std::cmp::Reverse(b.len()), *b))
    });
    for (prefix, idxs) in candidates {
        let free = idxs.iter().filter(|&&i| assigned[i].is_none()).count();
        if free >= GROUP_MIN_PATHS {
            for i in idxs {
                if assigned[i].is_none() {
                    assigned[i] = Some(prefix);
                }
            }
        }
    }
    assigned
}

fn render_overflow_flat(
    e: &Engine,
    overflow: &[EntrySlot],
    disps: &[String],
    output: Output,
    head: &str,
    suffix: &str,
    overflow_budget: usize,
) -> String {
    let mut t = String::from(head);
    for (i, a) in overflow.iter().enumerate() {
        let f = a.file();
        let sep = if i > 0 { ", " } else { "" };
        let disp = &disps[i];
        let base = format!("{sep}{disp} ({})", f.matches);
        let cur_toks = e.estimate(t.as_bytes());
        if i > 0 && cur_toks + e.estimate(base.as_bytes()) > overflow_budget {
            t.push_str(", …");
            break;
        }
        let mut chosen = base;
        if output != Output::Files {
            let syms = slot_hit_symbols(a, 3);
            for k in (1..=syms.len()).rev() {
                let cand = format!("{sep}{disp} ({}: {})", f.matches, syms[..k].join(", "));
                if cur_toks + e.estimate(cand.as_bytes()) <= overflow_budget {
                    chosen = cand;
                    break;
                }
            }
        }
        t.push_str(&chosen);
    }
    t.push_str(suffix);
    t
}

fn format_overflow_line(
    e: &Engine,
    overflow: &[EntrySlot],
    output: Output,
    budget: usize,
) -> String {
    let test_files = overflow.iter().filter(|a| slot_is_test_file(e, a)).count();
    let head = if test_files > 0 {
        format!("… {} more files ({} test): ", overflow.len(), test_files)
    } else {
        format!("… {} more files: ", overflow.len())
    };
    let suffix = ". Narrow with path/glob or raise budget.\n";
    let overflow_budget = (budget / 4)
        .min(90)
        .saturating_sub(e.estimate(suffix.as_bytes()));
    let disps: Vec<String> = overflow
        .iter()
        .map(|a| e.ws.display(&a.file().path))
        .collect();
    let disp_refs: Vec<&str> = disps.iter().map(String::as_str).collect();
    let groups = assign_dir_groups(&disp_refs);
    let flat = render_overflow_flat(e, overflow, &disps, output, &head, suffix, overflow_budget);
    if !groups.iter().any(Option::is_some) {
        return flat;
    }

    let mut t = head.clone();
    let body_start = t.len();
    let mut included: Vec<(usize, String)> = Vec::new();
    let mut emitted_groups: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut prev_was_group = false;
    let mut truncated = false;
    for i in 0..overflow.len() {
        match groups[i] {
            None => {
                let sep = if included.is_empty() {
                    ""
                } else if prev_was_group {
                    "; "
                } else {
                    ", "
                };
                let f = overflow[i].file();
                let base_payload = f.matches.to_string();
                let base = format!("{sep}{} ({base_payload})", disps[i]);
                let cur_toks = e.estimate(t.as_bytes());
                if !included.is_empty() && cur_toks + e.estimate(base.as_bytes()) > overflow_budget
                {
                    truncated = true;
                    break;
                }
                let mut payload = base_payload;
                let mut chosen = base;
                if output != Output::Files {
                    let syms = slot_hit_symbols(&overflow[i], 3);
                    for k in (1..=syms.len()).rev() {
                        let p = format!("{}: {}", f.matches, syms[..k].join(", "));
                        let cand = format!("{sep}{} ({p})", disps[i]);
                        if cur_toks + e.estimate(cand.as_bytes()) <= overflow_budget {
                            payload = p;
                            chosen = cand;
                            break;
                        }
                    }
                }
                t.push_str(&chosen);
                included.push((i, payload));
                prev_was_group = false;
            }
            Some(prefix) => {
                if !emitted_groups.insert(prefix) {
                    continue;
                }
                let group_sep = if included.is_empty() { "" } else { "; " };
                let mut group_started = false;
                for j in i..overflow.len() {
                    if groups[j] != Some(prefix) {
                        continue;
                    }
                    let f = overflow[j].file();
                    let leaf = disps[j].strip_prefix(prefix).unwrap_or(&disps[j]);
                    let item_prefix = if !group_started {
                        format!("{group_sep}{prefix}: ")
                    } else {
                        ", ".to_string()
                    };
                    let base_payload = f.matches.to_string();
                    let base = format!("{item_prefix}{leaf} ({base_payload})");
                    let cur_toks = e.estimate(t.as_bytes());
                    if !included.is_empty()
                        && cur_toks + e.estimate(base.as_bytes()) > overflow_budget
                    {
                        truncated = true;
                        break;
                    }
                    let mut payload = base_payload;
                    let mut chosen = base;
                    if output != Output::Files {
                        let syms = slot_hit_symbols(&overflow[j], 3);
                        for k in (1..=syms.len()).rev() {
                            let p = format!("{}: {}", f.matches, syms[..k].join(", "));
                            let cand = format!("{item_prefix}{leaf} ({p})");
                            if cur_toks + e.estimate(cand.as_bytes()) <= overflow_budget {
                                payload = p;
                                chosen = cand;
                                break;
                            }
                        }
                    }
                    t.push_str(&chosen);
                    included.push((j, payload));
                    group_started = true;
                    prev_was_group = true;
                }
                if truncated {
                    break;
                }
            }
        }
    }

    let grouped_body = &t[body_start..];
    let mut flat_same = String::new();
    for (k, (idx, payload)) in included.iter().enumerate() {
        if k > 0 {
            flat_same.push_str(", ");
        }
        flat_same.push_str(&disps[*idx]);
        flat_same.push_str(" (");
        flat_same.push_str(payload);
        flat_same.push(')');
    }
    if e.estimate(grouped_body.as_bytes()) + 2 < e.estimate(flat_same.as_bytes()) {
        if truncated {
            t.push_str(", …");
        }
        t.push_str(suffix);
        t
    } else {
        flat
    }
}

fn slot_file_tags(slot: &EntrySlot) -> String {
    let mut tags = String::new();
    match &slot.entry {
        SearchEntry::Parsed(p) => {
            if is_markdown(p.src.as_ref(), &p.file.path) {
                tags.push_str(" [doc]");
            }
            if let Some(o) = &p.outline {
                for attr in collect_file_attrs(o) {
                    tags.push_str(" [");
                    tags.push_str(attr);
                    tags.push(']');
                }
            }
        }
        SearchEntry::Pending(f) => {
            if is_markdown(None, &f.path) {
                tags.push_str(" [doc]");
            }
        }
    }
    tags
}

struct FilesRenderState<'a> {
    out: &'a mut String,
    rendered_files: &'a mut usize,
    rendered_strong_prod: &'a mut usize,
    rendered_summary: &'a mut Vec<(String, usize)>,
    overflow: &'a mut Vec<EntrySlot>,
    diag: &'a mut Option<SearchDiag>,
    stopped: bool,
    budget: usize,
    max_bytes: usize,
}

fn render_files_output(
    e: &Engine,
    entries: Vec<EntrySlot>,
    ctx: &AnalyzeCtx<'_>,
    state: &mut FilesRenderState<'_>,
) {
    let disps: Vec<String> = entries
        .iter()
        .map(|slot| e.ws.display(&slot.file().path))
        .collect();
    let disp_refs: Vec<&str> = disps.iter().map(String::as_str).collect();
    let mut groups: Vec<Option<String>> = assign_dir_groups(&disp_refs)
        .into_iter()
        .map(|g| g.map(str::to_string))
        .collect();
    let mut slots: Vec<Option<EntrySlot>> = entries.into_iter().map(Some).collect();
    let scale = e.token_scale();

    for i in 0..slots.len() {
        if slots[i].is_none() {
            continue;
        }
        if let Some(prefix) = groups[i].clone() {
            let members: Vec<usize> = (i..slots.len())
                .filter(|&j| slots[j].is_some() && groups[j].as_deref() == Some(prefix.as_str()))
                .collect();
            let out_tokens = e.estimate(state.out.as_bytes());
            let remaining_bytes = state.max_bytes.saturating_sub(state.out.len());
            let remaining_tokens = state.budget.saturating_sub(out_tokens);
            let mut grouped_buf = String::new();
            let mut flat_cmp = String::new();
            let mut tok_counter = crate::tokens::Counter::default();
            let mut fit_members: Vec<usize> = Vec::new();
            let mut cut_reason = "budget_bytes";
            for (k, &j) in members.iter().enumerate() {
                let slot = slots[j].as_ref().unwrap();
                let f = slot.file();
                let leaf = disps[j].strip_prefix(prefix.as_str()).unwrap_or(&disps[j]);
                let tags = slot_file_tags(slot);
                let sep = if k == 0 {
                    format!("{prefix}: ")
                } else if k % FILES_GROUP_LINE_WIDTH == 0 {
                    "\n  ".to_string()
                } else {
                    ", ".to_string()
                };
                let piece = format!("{sep}{leaf} ({}){tags}", f.matches);
                let mut probe = tok_counter.clone();
                probe.feed(piece.as_bytes());
                probe.feed(b"\n");
                let est = (probe.tokens() * scale).ceil() as usize;
                if *state.rendered_files > 0 || k > 0 {
                    if grouped_buf.len() + piece.len() + 1 > remaining_bytes {
                        cut_reason = "budget_bytes";
                        break;
                    }
                    if est > remaining_tokens {
                        cut_reason = "budget_tokens";
                        break;
                    }
                }
                grouped_buf.push_str(&piece);
                tok_counter.feed(piece.as_bytes());
                flat_cmp.push_str(&format!("{} ({}){tags}\n", disps[j], f.matches));
                fit_members.push(j);
            }
            if !grouped_buf.is_empty() {
                grouped_buf.push('\n');
            }
            let grouped_tokens = e.estimate(grouped_buf.as_bytes());
            let flat_tokens = e.estimate(flat_cmp.as_bytes());
            if fit_members.len() >= 2 && grouped_tokens + 2 < flat_tokens {
                let before_len = state.out.len();
                let (cut, was_cut) =
                    render::cut_lines(&grouped_buf, state.max_bytes.saturating_sub(before_len));
                state.out.push_str(cut);
                if was_cut {
                    state.out.push_str("⋯ truncated\n");
                }
                let emitted_bytes = state.out.len() - before_len;
                let mut first_tier = HitTier::Plain;
                for (k, &j) in fit_members.iter().enumerate() {
                    let slot = slots[j].take().unwrap();
                    if k == 0 {
                        first_tier = slot.tier;
                    }
                    if let SearchEntry::Parsed(p) = &slot.entry
                        && let Some(s) = &p.src
                    {
                        e.remember(s);
                    }
                    if state.stopped {
                        state
                            .rendered_summary
                            .push((disps[j].clone(), slot.file().matches));
                    }
                    *state.rendered_files += 1;
                    if is_strong_prod(slot.tier) {
                        *state.rendered_strong_prod += 1;
                    }
                }
                if let Some(d) = state.diag.as_mut() {
                    d.record_alloc(FileAllocDiag {
                        path: prefix,
                        tier: first_tier.label(),
                        byte_cap: remaining_bytes,
                        token_cap: remaining_tokens,
                        emitted_bytes,
                        emitted_tokens: e.estimate(&state.out.as_bytes()[before_len..]),
                    });
                }
                if fit_members.len() < members.len() {
                    if let Some(d) = state.diag.as_mut() {
                        d.cutoff_reason = cut_reason;
                    }
                    state.overflow.extend(slots.into_iter().flatten());
                    break;
                }
                continue;
            }
            for &j in &members {
                groups[j] = None;
            }
        }

        let slot = slots[i].take().unwrap();
        let remaining_bytes = state.max_bytes.saturating_sub(state.out.len());
        let tier = slot.tier;
        let (entry, src, matches, block) = match slot.entry {
            SearchEntry::Pending(f) if !ctx.req.code_only => {
                let src = e.load_text(&f.path).ok();
                let mut block = String::new();
                push_file_header(&mut block, e, &f, src.as_ref(), None, true);
                let matches = f.matches;
                (SearchEntry::Pending(f), src, matches, block)
            }
            SearchEntry::Pending(f) => {
                let Some(parsed) = load_and_analyze(e, f, ctx, false) else {
                    continue;
                };
                let mut block = String::new();
                push_file_header(
                    &mut block,
                    e,
                    &parsed.file,
                    parsed.src.as_ref(),
                    parsed.outline.as_ref(),
                    true,
                );
                let src = parsed.src.clone();
                let matches = parsed.file.matches;
                (SearchEntry::Parsed(parsed), src, matches, block)
            }
            SearchEntry::Parsed(parsed) => {
                let mut block = String::new();
                push_file_header(
                    &mut block,
                    e,
                    &parsed.file,
                    parsed.src.as_ref(),
                    parsed.outline.as_ref(),
                    true,
                );
                let src = parsed.src.clone();
                let matches = parsed.file.matches;
                (SearchEntry::Parsed(parsed), src, matches, block)
            }
        };
        if state.out.len() + block.len() > state.max_bytes && *state.rendered_files > 0 {
            if let Some(d) = state.diag.as_mut() {
                d.cutoff_reason = "budget_bytes";
            }
            state.overflow.push(EntrySlot {
                entry,
                tier: slot.tier,
                def_rank: slot.def_rank,
                path_score: slot.path_score,
                orig_idx: slot.orig_idx,
            });
            state.overflow.extend(slots.into_iter().flatten());
            break;
        }
        let before_len = state.out.len();
        let (cut, was_cut) = render::cut_lines(&block, remaining_bytes);
        state.out.push_str(cut);
        if was_cut {
            state.out.push_str("⋯ truncated\n");
        }
        if let Some(s) = &src {
            e.remember(s);
        }
        if state.stopped {
            state.rendered_summary.push((disps[i].clone(), matches));
        }
        *state.rendered_files += 1;
        if is_strong_prod(tier) {
            *state.rendered_strong_prod += 1;
        }
        if let Some(d) = state.diag.as_mut() {
            d.record_alloc(FileAllocDiag {
                path: disps[i].clone(),
                tier: tier.label(),
                byte_cap: remaining_bytes,
                token_cap: usize::MAX,
                emitted_bytes: state.out.len() - before_len,
                emitted_tokens: e.estimate(&state.out.as_bytes()[before_len..]),
            });
        }
    }
}

fn search_request(e: &Engine, req: &SearchRequest) -> String {
    let budget = e.budget(req.budget);
    let max_bytes = e.bytes_for(budget);
    if req.globs.len() > MAX_PATHS {
        return format!(
            "Too many globs ({}; max {MAX_PATHS}). Combine patterns (e.g. \"*.{{ts,tsx}}\") or narrow with paths.\n",
            req.globs.len()
        );
    }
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
    let mut diag: Option<SearchDiag> =
        search_debug_enabled().then(|| SearchDiag::new(req, budget, max_bytes, sc.searched));
    let scope = roots
        .iter()
        .map(|r| e.ws.display(r))
        .collect::<Vec<_>>()
        .join(", ");
    if let (Some(a), true) = (&ast, sc.files.is_empty()) {
        let out = a.nothing(e, &req.pattern, &scope);
        if let Some(d) = diag.as_mut() {
            d.cutoff_reason = "no_matches";
            d.emit(e, &out);
        }
        return out;
    }
    if sc.files.is_empty() {
        let out = no_matches_message(e, req, &scope, sc.searched);
        if let Some(d) = diag.as_mut() {
            d.cutoff_reason = "no_matches";
            d.emit(e, &out);
        }
        return out;
    }
    let policy = PathPolicy::from_request(req);
    let query_words = extract_query_words(&req.pattern);
    let ctx = AnalyzeCtx {
        matcher: &matcher,
        req,
        context,
        policy,
    };
    let eager_scopes = req.output == Output::Scopes && sc.files.len() <= 32;
    let mut indexed: Vec<(usize, FileHits)> = sc.files.into_iter().enumerate().collect();
    let parse_count = if req.code_only {
        indexed.len()
    } else {
        indexed.len().min(RANK_PARSE_LIMIT)
    };
    if indexed.len() > parse_count {
        indexed.sort_by_cached_key(|(idx, f)| {
            let rel = e.ws.display(&f.path);
            let bucket = pre_sort_bucket(&rel, &f.path, policy);
            let score = path_segment_score(&rel, &query_words);
            (bucket, std::cmp::Reverse(score), *idx)
        });
    }
    let tail = indexed.split_off(parse_count);
    let pending_count = tail.len();
    let code_only_dropped_files = AtomicUsize::new(0);
    let code_only_dropped_matches = AtomicUsize::new(0);
    let mut entries: Vec<EntrySlot> = indexed
        .into_par_iter()
        .filter_map(|(orig_idx, f)| {
            let orig_matches = f.matches;
            let rel = e.ws.display(&f.path);
            let path_score = path_segment_score(&rel, &query_words);
            let Some(parsed) = load_and_analyze(e, f, &ctx, eager_scopes) else {
                if req.code_only && !req.ast {
                    code_only_dropped_files.fetch_add(1, Ordering::Relaxed);
                    code_only_dropped_matches.fetch_add(orig_matches, Ordering::Relaxed);
                }
                return None;
            };
            let tier = parsed.best_tier;
            let def_rank = parsed.best_def_rank;
            Some(EntrySlot {
                entry: SearchEntry::Parsed(parsed),
                tier,
                def_rank,
                path_score,
                orig_idx,
            })
        })
        .collect();
    let parsed_count = entries.len();
    for (orig_idx, f) in tail {
        let rel = e.ws.display(&f.path);
        let tier = pending_tier(&rel, &f.path, policy);
        let path_score = path_segment_score(&rel, &query_words);
        entries.push(EntrySlot {
            entry: SearchEntry::Pending(f),
            tier,
            def_rank: 0,
            path_score,
            orig_idx,
        });
    }
    entries.sort_by_key(|a| {
        (
            a.tier,
            a.def_rank,
            std::cmp::Reverse(a.path_score),
            a.orig_idx,
        )
    });
    if let Some(d) = diag.as_mut() {
        d.files_matched = entries.len();
        d.parsed_files = parsed_count;
        d.pending_files = pending_count;
        for slot in &entries {
            *d.tier_counts.entry(slot.tier.label()).or_insert(0) += 1;
        }
    }
    if entries.is_empty() {
        if let Some(a) = &ast {
            let out = a.nothing(e, &req.pattern, &scope);
            if let Some(d) = diag.as_mut() {
                d.cutoff_reason = "no_matches";
                d.emit(e, &out);
            }
            return out;
        }
        let dropped_files = code_only_dropped_files.load(Ordering::Relaxed);
        let dropped_matches = code_only_dropped_matches.load(Ordering::Relaxed);
        if req.code_only && dropped_files > 0 {
            let out = format!(
                "0 code matches ({} in {} hidden by code_only=true) for /{}/ in {scope}.\n",
                plural(dropped_matches, "match"),
                plural(dropped_files, "file"),
                req.pattern
            );
            if let Some(d) = diag.as_mut() {
                d.cutoff_reason = "code_only_filtered";
                d.emit(e, &out);
            }
            return out;
        }
        let out = no_matches_message(e, req, &scope, sc.searched);
        if let Some(d) = diag.as_mut() {
            d.cutoff_reason = "no_matches";
            d.emit(e, &out);
        }
        return out;
    }
    let total: usize = entries.iter().map(|a| a.file().matches).sum();
    let mut out = format!(
        "{} in {} for {}{}\n",
        plural(total, "match"),
        plural(entries.len(), "file"),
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
    let mut flow_range: Option<(usize, usize)> = None;
    if !req.ast && req.output != Output::Files {
        let est_cap = (max_bytes / 2).max(2000);
        let mut est_bytes = out.len();
        let mut flow_files: Vec<crate::flow::FlowFile<'_>> = Vec::new();
        for (idx, slot) in entries.iter().enumerate() {
            let block_est = match &slot.entry {
                SearchEntry::Parsed(p) => {
                    let hit_bytes: usize = p
                        .ranked
                        .iter()
                        .map(|(h, _)| h.text.len().min(120) + 12)
                        .sum();
                    (hit_bytes + 64).min(est_cap)
                }
                SearchEntry::Pending(f) => (f.hits.len().saturating_mul(64) + 64).min(est_cap),
            };
            let likely_overflow = idx > 0 && est_bytes.saturating_add(block_est) > max_bytes;
            est_bytes = est_bytes.saturating_add(block_est);
            if let SearchEntry::Parsed(p) = &slot.entry
                && let (Some(src), Some(outline)) = (p.src.as_deref(), p.outline.as_deref())
            {
                let def_syms: Vec<usize> = p
                    .ranked
                    .iter()
                    .filter_map(|(h, m)| (h.is_match && m.is_def).then_some(m.sym).flatten())
                    .collect();
                if !def_syms.is_empty() {
                    flow_files.push(crate::flow::FlowFile {
                        path: &p.file.path,
                        src,
                        outline,
                        def_syms,
                        likely_overflow,
                    });
                }
            }
        }
        if let Some(flow_line) = crate::flow::build_search_flow(e, &flow_files, budget, max_bytes) {
            let start = out.len();
            out.push_str(&flow_line);
            flow_range = Some((start, out.len()));
        }
    }
    let output = if req.output == Output::Auto {
        let sources = entries.iter().map(|slot| match &slot.entry {
            SearchEntry::Parsed(p) => AutoSource::Parsed(p),
            SearchEntry::Pending(f) => AutoSource::Raw(f),
        });
        resolve_auto_sources(e, sources, &out, &ctx, budget, max_bytes)
    } else {
        req.output
    };
    if let Some(d) = diag.as_mut() {
        d.output = output;
    }
    let mut rendered_files = 0usize;
    let mut rendered_strong_prod = 0usize;
    let mut rendered_summary: Vec<(String, usize)> = Vec::new();
    let mut overflow: Vec<EntrySlot> = Vec::new();
    let mut total_complete_syms = 0usize;
    let mut any_symbols_windowed_or_cut = false;
    let mut pending_sent: Vec<(Arc<Source>, u32, u32, usize)> = Vec::new();

    if output == Output::Files {
        let mut files_state = FilesRenderState {
            out: &mut out,
            rendered_files: &mut rendered_files,
            rendered_strong_prod: &mut rendered_strong_prod,
            rendered_summary: &mut rendered_summary,
            overflow: &mut overflow,
            diag: &mut diag,
            stopped: sc.stopped,
            budget,
            max_bytes,
        };
        render_files_output(e, entries, &ctx, &mut files_state);
    } else {
        let mut iter = entries.into_iter();
        while let Some(slot) = iter.next() {
            let out_tokens = e.estimate(out.as_bytes());
            if rendered_files > 0
                && rendered_strong_prod > 0
                && is_weak_tail(slot.tier)
                && (out.len().saturating_mul(100) >= max_bytes.saturating_mul(65)
                    || out_tokens.saturating_mul(100) >= budget.saturating_mul(65))
            {
                if let Some(d) = diag.as_mut() {
                    d.cutoff_reason = "weak_tail_guard";
                }
                overflow.push(slot);
                overflow.extend(iter);
                break;
            }
            let remaining_bytes = max_bytes.saturating_sub(out.len());
            let remaining_tokens = budget.saturating_sub(out_tokens);
            let (mut file_byte_cap, mut file_tok_cap) = per_file_budget(
                &slot,
                iter.as_slice(),
                PackingBudget {
                    remaining_bytes,
                    remaining_tokens,
                    max_bytes,
                    budget_tokens: budget,
                    has_strong_prod: rendered_strong_prod > 0,
                },
                output,
            );
            let mut parsed = match slot.entry {
                SearchEntry::Parsed(p) => p,
                SearchEntry::Pending(f) => {
                    let Some(p) = load_and_analyze(e, f, &ctx, output == Output::Scopes) else {
                        continue;
                    };
                    p
                }
            };
            if output == Output::Scopes
                && parsed.scopes.is_none()
                && let Some(src) = parsed
                    .src
                    .as_ref()
                    .filter(|s| s.data.len() <= MAX_GROUP_BYTES)
                && let Some((_, Some(tree))) = e.outline_with_tree(src)
            {
                parsed.scopes = Some(ScopeIndex::build(&tree));
            }
            let mut rendered = render_file_checked(
                e,
                &parsed.view(),
                output,
                &matcher,
                file_byte_cap,
                file_tok_cap,
            );
            let mut out_tokens = out_tokens;
            let mut block_tokens = e.estimate(rendered.text.as_bytes());
            if rendered.hit_budget
                && iter.as_slice().is_empty()
                && let Some((fs, fe)) = flow_range
            {
                let flow_len = fe - fs;
                let no_flow_bytes = out.len() - flow_len;
                let no_flow_tokens = estimate_without_range(e, &out, (fs, fe));
                let (retry_byte_cap, retry_tok_cap) = final_file_budget(
                    max_bytes.saturating_sub(no_flow_bytes),
                    budget.saturating_sub(no_flow_tokens),
                    output,
                );
                let retry = render_file_checked(
                    e,
                    &parsed.view(),
                    output,
                    &matcher,
                    retry_byte_cap,
                    retry_tok_cap,
                );
                let retry_tokens = e.estimate(retry.text.as_bytes());
                if !retry.hit_budget
                    && no_flow_bytes + retry.text.len() <= max_bytes
                    && no_flow_tokens + retry_tokens <= budget
                {
                    out.drain(fs..fe);
                    for item in &mut pending_sent {
                        item.3 = item.3.saturating_sub(flow_len);
                    }
                    flow_range = None;
                    out_tokens = no_flow_tokens;
                    rendered = retry;
                    block_tokens = retry_tokens;
                    file_byte_cap = retry_byte_cap;
                    file_tok_cap = retry_tok_cap;
                }
            }
            if output == Output::Symbols
                && rendered_files == 0
                && (out.len() + rendered.text.len() > max_bytes
                    || out_tokens + block_tokens > budget)
            {
                let rescued = if iter.as_slice().is_empty()
                    && let Some((fs, fe)) = flow_range
                {
                    let no_flow_bytes = out.len() - (fe - fs);
                    let no_flow_tokens = estimate_without_range(e, &out, (fs, fe));
                    if no_flow_bytes + rendered.text.len() <= max_bytes
                        && no_flow_tokens + block_tokens <= budget
                    {
                        out.drain(fs..fe);
                        flow_range = None;
                        out_tokens = no_flow_tokens;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !rescued {
                    let (win_bytes, win_tokens) = if iter.as_slice().is_empty() {
                        (remaining_bytes, remaining_tokens)
                    } else {
                        (
                            remaining_bytes.saturating_mul(3) / 4,
                            (remaining_tokens.saturating_mul(3) / 4).max(80),
                        )
                    };
                    rendered =
                        render_symbols_windowed(e, &parsed.view(), &matcher, win_bytes, win_tokens);
                    block_tokens = e.estimate(rendered.text.as_bytes());
                }
            }
            let weak_cliff = rendered_strong_prod > 0
                && is_weak_tail(slot.tier)
                && ((out.len() + rendered.text.len()).saturating_mul(100)
                    > max_bytes.saturating_mul(85)
                    || (out_tokens + block_tokens).saturating_mul(100) > budget.saturating_mul(85));
            let mut over_bytes = out.len() + rendered.text.len() > max_bytes;
            let mut over_tokens = out_tokens + block_tokens > budget;
            if (over_bytes || over_tokens)
                && !weak_cliff
                && rendered_files > 0
                && iter.as_slice().is_empty()
                && let Some((fs, fe)) = flow_range
            {
                let flow_len = fe - fs;
                let no_flow_bytes = out.len() - flow_len;
                let no_flow_tokens = estimate_without_range(e, &out, (fs, fe));
                if no_flow_bytes + rendered.text.len() <= max_bytes
                    && no_flow_tokens + block_tokens <= budget
                {
                    out.drain(fs..fe);
                    for item in &mut pending_sent {
                        item.3 = item.3.saturating_sub(flow_len);
                    }
                    flow_range = None;
                    over_bytes = false;
                    over_tokens = false;
                }
            }
            if (over_bytes || over_tokens || weak_cliff) && rendered_files > 0 {
                if let Some(d) = diag.as_mut() {
                    d.cutoff_reason = if weak_cliff {
                        "weak_tail_cliff"
                    } else if over_bytes {
                        "budget_bytes"
                    } else {
                        "budget_tokens"
                    };
                }
                overflow.push(EntrySlot {
                    entry: SearchEntry::Parsed(parsed),
                    tier: slot.tier,
                    def_rank: slot.def_rank,
                    path_score: slot.path_score,
                    orig_idx: slot.orig_idx,
                });
                overflow.extend(iter);
                break;
            }
            if rendered_files == 0
                && let Some((fs, fe)) = flow_range
            {
                let has_hit = |s: &str| {
                    s.lines()
                        .any(|ln| !ln.starts_with("==> ") && !ln.starts_with('['))
                };
                let (probe_cut, probe_was_cut) =
                    render::cut_lines(&rendered.text, max_bytes.saturating_sub(out.len()));
                if probe_was_cut && !has_hit(probe_cut) {
                    let no_flow_len = out.len() - (fe - fs);
                    let (retry_cut, _) =
                        render::cut_lines(&rendered.text, max_bytes.saturating_sub(no_flow_len));
                    if has_hit(retry_cut) {
                        out.drain(fs..fe);
                        flow_range = None;
                    }
                }
            }
            let before_len = out.len();
            let (cut, was_cut) =
                render::cut_lines(&rendered.text, max_bytes.saturating_sub(before_len));
            out.push_str(cut);
            if was_cut {
                out.push_str("⋯ truncated\n");
            }
            let after_len = out.len();
            if output == Output::Symbols {
                if was_cut || rendered.windowed_or_cut {
                    any_symbols_windowed_or_cut = true;
                } else {
                    total_complete_syms += rendered.complete_syms;
                }
                if !was_cut
                    && !rendered.sent_ranges.is_empty()
                    && let Some(src) = &parsed.src
                {
                    for (start, end) in rendered.sent_ranges {
                        pending_sent.push((src.clone(), start, end, after_len));
                    }
                }
            }
            if let Some(s) = &parsed.src {
                e.remember(s);
            }
            if sc.stopped {
                rendered_summary.push((e.ws.display(&parsed.file.path), parsed.file.matches));
            }
            rendered_files += 1;
            if is_strong_prod(slot.tier) {
                rendered_strong_prod += 1;
            }
            if let Some(d) = diag.as_mut() {
                d.record_alloc(FileAllocDiag {
                    path: e.ws.display(&parsed.file.path),
                    tier: slot.tier.label(),
                    byte_cap: file_byte_cap,
                    token_cap: file_tok_cap,
                    emitted_bytes: after_len - before_len,
                    emitted_tokens: e.estimate(&out.as_bytes()[before_len..after_len]),
                });
            }
        }
    }

    let mut footer = String::new();
    if !overflow.is_empty() || sc.stopped {
        let dir_items: Vec<(String, usize)> = if !overflow.is_empty() {
            overflow
                .iter()
                .map(|a| {
                    let f = a.file();
                    (e.ws.display(&f.path), f.matches)
                })
                .collect()
        } else {
            rendered_summary
        };
        let dirs_budget = (budget / 4).min(70);
        let dirs_line = format_dirs_summary(e, &dir_items, policy, dirs_budget);
        if !overflow.is_empty() {
            footer.push_str(&format_overflow_line(e, &overflow, output, budget));
        }
        footer.push_str(&dirs_line);
    }
    if output == Output::Symbols && total_complete_syms > 0 && !any_symbols_windowed_or_cut {
        let note = if total_complete_syms == 1 {
            "[full]: complete symbol body shown (no follow-up read needed for this symbol).\n"
        } else {
            "[full]: complete symbol bodies shown (no follow-up read needed for these symbols).\n"
        };
        let limit = crate::engine::budget_limit(budget) as f32;
        let scale = e.token_scale();
        let mut probe = crate::tokens::Counter::default();
        probe.feed(out.as_bytes());
        probe.feed(note.as_bytes());
        probe.feed(footer.as_bytes());
        if probe.tokens() * scale <= limit {
            footer.insert_str(0, note);
        }
    }
    let (kept_body_len, stripped_flow) = append_footer_within_budget(
        e,
        &mut out,
        &footer,
        budget,
        output != Output::Files,
        flow_range,
    );
    if !pending_sent.is_empty() {
        for (src, start, end, end_byte) in pending_sent {
            if end_byte.saturating_sub(stripped_flow) <= kept_body_len {
                e.record_sent_range(&src, start, end);
            }
        }
    }
    if let Some(d) = diag.as_mut() {
        d.rendered_files = rendered_files;
        d.overflow_files = overflow.len();
        if d.cutoff_reason == "none" && sc.stopped {
            d.cutoff_reason = "scan_max_matches";
        }
        d.emit(e, &out);
    }
    out
}

struct RankedDef {
    src: Arc<Source>,
    o: Arc<Outline>,
    idx: usize,
    rank: i32,
}

fn module_segments(rel_path: &str, drop_index_leaf: bool) -> Vec<&str> {
    let mut segs: Vec<&str> = rel_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if let Some(last) = segs.last_mut()
        && let Some((stem, _)) = last.rsplit_once('.')
        && !stem.is_empty()
    {
        *last = stem;
    }
    if drop_index_leaf
        && segs
            .last()
            .is_some_and(|s| matches!(*s, "__init__" | "mod" | "index" | "lib"))
    {
        segs.pop();
    }
    segs
}

fn has_contiguous_subslice(haystack: &[&str], needle: &[&str], ci: bool) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| {
        w.iter().zip(needle).all(|(a, b)| {
            if ci {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        })
    })
}

fn find_module_qualified(o: &Outline, rel_path: &str, segs: &[&str]) -> Vec<usize> {
    if segs.len() < 2 {
        return Vec::new();
    }
    let mod_segs = module_segments(rel_path, true);
    let raw_segs = module_segments(rel_path, false);
    for case_insensitive in [false, true] {
        let eq = |a: &str, b: &str| {
            if case_insensitive {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        let hits: Vec<usize> = (0..o.symbols.len())
            .filter(|&i| {
                let chain = o.qualified(i);
                if chain.is_empty() {
                    return false;
                }
                let max_k = chain.len().min(segs.len() - 1);
                for k in (1..=max_k).rev() {
                    let trailing = &segs[segs.len() - k..];
                    let tail = &chain[chain.len() - k..];
                    let tail_ok = tail.iter().zip(trailing).all(|(a, b)| {
                        let a_base = a.split(':').next().unwrap_or(a);
                        eq(a, b) || eq(a_base, b)
                    });
                    if !tail_ok {
                        continue;
                    }
                    let leading = &segs[..segs.len() - k];
                    if has_contiguous_subslice(&mod_segs, leading, case_insensitive)
                        || (raw_segs.len() > mod_segs.len()
                            && has_contiguous_subslice(&raw_segs, leading, case_insensitive))
                    {
                        return true;
                    }
                }
                false
            })
            .collect();
        if !hits.is_empty() {
            return hits;
        }
    }
    Vec::new()
}

fn def_kind_rank(kind: Kind, exact: bool) -> i32 {
    let base = match kind {
        Kind::Class | Kind::Struct | Kind::Interface | Kind::Trait | Kind::Enum | Kind::Type => 0,
        Kind::Function | Kind::Method | Kind::Constructor => 1,
        Kind::Impl | Kind::Module => 2,
        _ => 3,
    };
    base + if exact { 0 } else { 4 }
}

fn sort_ranked_defs(e: &Engine, defs: &mut [RankedDef]) {
    defs.sort_by(|a, b| {
        let body = |h: &RankedDef| h.o.symbols[h.idx].collapse.is_none() as i32;
        let place = |h: &RankedDef| {
            let disp = e.ws.display(&h.src.path);
            let test = is_test_path(&disp) || symbol_is_test(&h.o, h.idx) || file_is_test(&h.o);
            (
                is_vendor_or_generated_path(&disp),
                test,
                is_non_prod_dir(&disp),
                h.src.path.components().count(),
            )
        };
        (
            a.rank,
            body(a),
            place(a),
            &a.src.path,
            a.o.symbols[a.idx].start,
        )
            .cmp(&(
                b.rank,
                body(b),
                place(b),
                &b.src.path,
                b.o.symbols[b.idx].start,
            ))
    });
}

/// Find definitions named `query` (optionally qualified by type or module path)
/// under `root`, returning up to `limit` hits, the total count, and a zero-I/O
/// near-match hint when a qualified query misses.
pub fn find_definitions_with_hints(
    e: &Engine,
    root: &Path,
    query: &str,
    limit: usize,
) -> (Vec<DefHit>, usize, Option<String>) {
    let raw_trimmed = query.trim().trim_end_matches("()");
    let norm_query = crate::util::normalize_query_spelling(query);
    let segs = split_segments(&norm_query);
    let Some(&last_seg) = segs.last() else {
        return (Vec::new(), 0, None);
    };
    let name = last_seg.split(':').next().unwrap_or(last_seg);
    if name.is_empty() {
        return (Vec::new(), 0, None);
    }
    let raw_segs = split_segments(raw_trimmed);
    let raw_last = raw_segs.last().copied().unwrap_or("");
    let has_arity = raw_trimmed
        .rsplit_once('/')
        .is_some_and(|(_, t)| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()));
    let mut search_names = vec![name.to_string()];
    if !has_arity && raw_last.contains(':') && !raw_last.ends_with(':') {
        let head = raw_last.split(':').next().unwrap_or("");
        if !head.is_empty() && head != name {
            search_names.push(head.to_string());
        }
    }
    let mut candidates = definition_candidates(e, root, &search_names);
    candidates.sort_unstable_by(|a, b| {
        use std::os::unix::ffi::OsStrExt;
        a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes())
    });
    let per_file: Vec<(Vec<RankedDef>, Vec<RankedDef>)> = candidates
        .par_iter()
        .filter_map(|p| {
            if e.limits.expired() {
                return None;
            }
            let src = e.load_text(p).ok()?;
            let o = e.outline(&src)?;
            let mut found = o.find(raw_trimmed);
            if found.is_empty() && norm_query != raw_trimmed {
                found = o.find(&norm_query);
            }
            if found.is_empty() && segs.len() > 1 {
                let rel = e.ws.display(p);
                found = find_module_qualified(&o, &rel, &segs);
            }
            let to_ranked = |indices: Vec<usize>| -> Vec<RankedDef> {
                indices
                    .into_iter()
                    .map(|idx| {
                        let s = &o.symbols[idx];
                        let exact = s.name == name || s.name == raw_last;
                        RankedDef {
                            src: src.clone(),
                            o: o.clone(),
                            idx,
                            rank: def_kind_rank(s.kind, exact),
                        }
                    })
                    .collect()
            };
            if !found.is_empty() {
                return Some((to_ranked(found), Vec::new()));
            }
            if segs.len() > 1 {
                let near = o.find(name);
                if !near.is_empty() {
                    return Some((Vec::new(), to_ranked(near)));
                }
            }
            None
        })
        .collect();
    let mut hits: Vec<RankedDef> = Vec::new();
    let mut near_hits: Vec<RankedDef> = Vec::new();
    for (primary, near) in per_file {
        hits.extend(primary);
        near_hits.extend(near);
    }
    if !hits.is_empty() {
        sort_ranked_defs(e, &mut hits);
        let total = hits.len();
        let out = hits
            .into_iter()
            .take(limit)
            .map(|h| (h.src, h.o, h.idx))
            .collect();
        return (out, total, None);
    }
    if near_hits.is_empty() {
        return (Vec::new(), 0, None);
    }
    sort_ranked_defs(e, &mut near_hits);
    let hint_limit = limit.clamp(1, 5);
    let mut seen: Vec<(PathBuf, u32, String)> = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    for h in near_hits {
        let qname = h.o.qualified_name(h.idx);
        let line = h.o.symbols[h.idx].start + 1;
        let key = (h.src.path.clone(), line, qname.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        hints.push(format!("{qname} ({}:{line})", e.ws.display(&h.src.path)));
        if hints.len() >= hint_limit {
            break;
        }
    }
    let hint = (!hints.is_empty()).then(|| format!("Did you mean: {}", hints.join(", ")));
    (Vec::new(), 0, hint)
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
    let (hits, total, _) = find_definitions_with_hints(e, root, query, limit);
    (hits, total)
}

/// Suggest matching workspace definitions when a qualified `#Owner.sym` lookup misses.
pub fn suggest_workspace_definitions(
    e: &Engine,
    root: &Path,
    query: &str,
    limit: usize,
) -> Option<String> {
    find_definitions_with_hints(e, root, query, limit).2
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

    #[test]
    fn path_classifiers_cover_test_non_prod_and_vendor_without_false_positives() {
        for p in [
            "tests/foo.rs",
            "src/test/foo.rs",
            "pkg/__tests__/app.tsx",
            "pkg/testdata/sample.json",
            "src/mocks/client.ts",
            "src/stubs/auth.go",
            "AppTests/Router.swift",
            "src/test_auth.py",
            "src/auth_test.go",
            "src/auth.test.ts",
            "src/auth-test.js",
            "src/auth.tests.cs",
            "src/auth_unittest.cc",
            "src/auth.spec.ts",
            "src/auth_spec.rb",
            "src/AuthTest.java",
            "src/AuthTests.swift",
            "src/AuthSpec.scala",
            "src/ButtonTest.tsx",
        ] {
            assert!(is_test_path(p), "expected test path: {p}");
        }
        for p in [
            "src/latest.rs",
            "src/contest.rs",
            "src/attest.go",
            "src/inspect.ts",
            "src/aspect.py",
            "src/testable.rs",
            "src/protests/handler.rs",
        ] {
            assert!(!is_test_path(p), "unexpected test path: {p}");
        }

        for p in [
            "examples/basic.rs",
            "samples/app.ts",
            "fixtures/data.json",
            "benchmarks/bench.go",
            "benches/search.rs",
            "demos/index.html",
            "integration/api.rs",
        ] {
            assert!(is_non_prod_dir(p), "expected non-prod dir: {p}");
        }
        for p in ["src/examples.rs", "src/integration.rs", "src/lib.rs"] {
            assert!(!is_non_prod_dir(p), "unexpected non-prod dir: {p}");
        }

        for p in [
            "Cargo.lock",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "go.sum",
            "assets/app.min.js",
            "assets/app.min.css",
            "src/types.generated.ts",
            "pkg/model.gen.go",
            "proto/api.pb.go",
            "lib/user.g.dart",
            "styles/btn.module.css.d.ts",
            "types/index.d.ts",
            "vendor/pkg/a.go",
            "vendored/lib.rs",
            "third_party/foo/bar.cc",
            "src/__generated__/schema.ts",
            "src/_generated/types.ts",
            "generated/api.rs",
            "dist/index.js",
            "build/output.js",
            "target/debug/out.rs",
        ] {
            assert!(
                is_vendor_or_generated_path(p),
                "expected vendor/generated path: {p}"
            );
        }
        for p in [
            "build.rs",
            "pkg/BUILD",
            "src/generator.rs",
            "src/gen.rs",
            "src/target.rs",
            "src/app.ts",
        ] {
            assert!(
                !is_vendor_or_generated_path(p),
                "unexpected vendor/generated path: {p}"
            );
        }
    }

    #[test]
    fn query_word_path_tiebreak_prefers_filename_and_segment_matches() {
        let words = extract_query_words(r"\bhttpRouter\b");
        assert_eq!(words, vec!["http", "router"]);
        let file_and_dir = path_segment_score("src/http/router.rs", &words);
        let file_only = path_segment_score("src/router.rs", &words);
        let dir_only = path_segment_score("src/http/handler.rs", &words);
        let none = path_segment_score("src/misc/app.rs", &words);
        assert!(file_and_dir > file_only && file_only > dir_only && dir_only > none);
    }

    #[test]
    fn skip_ext_covers_expanded_binary_formats() {
        for ext in [
            "swiftmodule",
            "swiftdoc",
            "swiftsourceinfo",
            "storyboardc",
            "profdata",
            "ipa",
            "apk",
            "aar",
            "avif",
            "tif",
            "eot",
            "avi",
            "webm",
            "ogg",
            "flac",
            "m4a",
            "m4v",
            "mkv",
            "tar",
            "lib",
            "obj",
            "pyo",
            "pdb",
            "sqlite3",
            "realm",
        ] {
            assert!(
                skip_ext(Path::new(&format!("assets/blob.{ext}"))),
                "expected skip_ext true for .{ext}"
            );
            assert!(
                skip_ext(Path::new(&format!(
                    "assets/BLOB.{}",
                    ext.to_ascii_uppercase()
                ))),
                "expected case-insensitive skip_ext true for .{ext}"
            );
        }
        assert!(!skip_ext(Path::new("src/main.rs")));
        assert!(!skip_ext(Path::new("src/App.swift")));
    }

    #[test]
    fn module_segments_drops_extension_and_index_leaves() {
        assert_eq!(
            module_segments("src/pkg/sub.rs", true),
            vec!["src", "pkg", "sub"]
        );
        assert_eq!(module_segments("src/pkg/mod.rs", true), vec!["src", "pkg"]);
        assert_eq!(
            module_segments("pkg/sub/__init__.py", true),
            vec!["pkg", "sub"]
        );
        assert_eq!(
            module_segments("packages/core/index.ts", true),
            vec!["packages", "core"]
        );
        assert_eq!(
            module_segments("crates/foo/src/lib.rs", true),
            vec!["crates", "foo", "src"]
        );
    }

    #[test]
    fn dir_grouping_enforces_min_count_min_prefix_and_token_guard() {
        let grouped = assign_dir_groups(&[
            "crates/foo/internal/bar/a.rs",
            "crates/foo/internal/bar/b.rs",
            "crates/foo/internal/bar/c.rs",
            "crates/foo/internal/bar/d.rs",
            "other/x.rs",
        ]);
        assert_eq!(
            grouped,
            vec![
                Some("crates/foo/internal/bar/"),
                Some("crates/foo/internal/bar/"),
                Some("crates/foo/internal/bar/"),
                Some("crates/foo/internal/bar/"),
                None,
            ]
        );

        let nested = assign_dir_groups(&[
            "crates/foo/internal/s1/a.rs",
            "crates/foo/internal/s2/b.rs",
            "crates/foo/internal/s3/c.rs",
            "crates/foo/internal/s4/d.rs",
        ]);
        assert_eq!(nested, vec![Some("crates/foo/internal/"); 4]);

        let short = assign_dir_groups(&["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"]);
        assert_eq!(short, vec![None; 4]);

        let few = assign_dir_groups(&[
            "crates/foo/internal/bar/a.rs",
            "crates/foo/internal/bar/b.rs",
            "crates/foo/internal/bar/c.rs",
        ]);
        assert_eq!(few, vec![None; 3]);

        let dir = std::env::temp_dir();
        let ws = crate::workspace::Workspace::new(vec![dir.clone()], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());
        let slots: Vec<EntrySlot> = (0..4)
            .map(|i| EntrySlot {
                entry: SearchEntry::Pending(FileHits {
                    path: dir.join(format!("abcdefghijk/file_{i}.rs")),
                    hits: Vec::new(),
                    matches: 2,
                }),
                tier: HitTier::ProdUsage,
                def_rank: 0,
                path_score: (0, 0),
                orig_idx: i,
            })
            .collect();
        let tight = format_overflow_line(&e, &slots, Output::Files, 80);
        assert!(
            !tight.contains("abcdefghijk/: "),
            "tight budget fitting only one file must stay flat: {tight}"
        );
        let wide = format_overflow_line(&e, &slots, Output::Files, 400);
        assert!(
            wide.contains("abcdefghijk/: file_0.rs (2), file_1.rs (2)"),
            "wide budget saving >2 tokens must group: {wide}"
        );
    }

    #[test]
    fn append_footer_within_budget_flow_rescue_and_preservation() {
        let dir = std::env::temp_dir();
        let ws = crate::workspace::Workspace::new(vec![dir], false, false).unwrap();
        let e = Engine::new(ws, crate::engine::Config::default());

        let pre = "2 matches in 1 file for /foo/\n";
        let fl = "flow: alpha_long_dispatch_handler -> beta_long_downstream_sink\n";
        let mut body =
            String::from("==> src/mod.rs @0123456789abcdef (2 matches)\n[1-40] fn alpha()\n");
        for i in 1..=20 {
            body.push_str(&format!(
                "{i}\tlet val_{i} = alpha_long_dispatch_handler({i});\n"
            ));
        }
        let mut out_full = format!("{pre}{fl}{body}");
        let flow_range = Some((pre.len(), pre.len() + fl.len()));
        let no_flow_tok = e.estimate(format!("{pre}{body}").as_bytes());
        let with_flow_tok = e.estimate(out_full.as_bytes());
        assert!(with_flow_tok > no_flow_tok + 4);
        let budget = (no_flow_tok * 20).div_ceil(21);
        assert!(
            crate::engine::budget_limit(budget) >= no_flow_tok
                && crate::engine::budget_limit(budget) < with_flow_tok
        );
        let (kept, stripped) =
            append_footer_within_budget(&e, &mut out_full, "", budget, true, flow_range);
        assert_eq!(
            stripped,
            fl.len(),
            "must drop flow: to avoid truncating fitting body"
        );
        assert_eq!(
            kept,
            out_full.len(),
            "body must remain untruncated:\n{out_full}"
        );
        assert!(!out_full.contains("⋯ truncated"), "{out_full}");

        let mut out_reserve = format!(
            "{pre}{fl}==> src/mod.rs @0123456789abcdef (2 matches)\n[1-40] fn alpha()\n1\t{}\n2\t{}\n",
            "x".repeat(480),
            "y".repeat(480)
        );
        let limit_target = e.estimate(
            format!(
                "{pre}{fl}==> src/mod.rs @0123456789abcdef (2 matches)\n[1-40] fn alpha()\n1\t{}\n",
                "x".repeat(480)
            )
            .as_bytes(),
        );
        let reserve_budget = ((limit_target + 10) * 20).div_ceil(21);
        let (_, _) = append_footer_within_budget(
            &e,
            &mut out_reserve,
            "",
            reserve_budget,
            true,
            Some((pre.len(), pre.len() + fl.len())),
        );
        if out_reserve.contains("flow: ") {
            assert!(
                out_reserve.contains("==> src/mod.rs"),
                "fit_text_kept 40-token reserve must not starve hits while leaving flow::\n{out_reserve}"
            );
        }

        let mid_footer = format!(
            "… 12 more files: {}\n",
            "src/sub/mod_file.rs (3), ".repeat(14)
        );
        let long_hit = format!("1\tlet x = alpha(\"{}\");\n", "a".repeat(320));
        let mut out_keep =
            format!("{pre}{fl}==> src/a.rs @0123456789abcdef (1 match)\n[1-1] fn a()\n{long_hit}");
        let (_, stripped_none) = append_footer_within_budget(
            &e,
            &mut out_keep,
            &mid_footer,
            200,
            true,
            Some((pre.len(), pre.len() + fl.len())),
        );
        assert_eq!(
            stripped_none, 0,
            "must not destroy flow: when removing it still rescues zero hits:\n{out_keep}"
        );
        assert!(out_keep.contains("flow: "), "{out_keep}");
    }
}
