//! Shared engine state: workspace, configuration and caches.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::imports::{MANIFEST_CACHE_BYTES, ManifestEntry, ManifestKey};
use crate::lang::LangId;
use crate::outline::{self, Outline};
use crate::source::{BigFile, MAX_IN_MEMORY, MAX_PARSE, Source, Stamp};
use crate::walk::{self, Limits, WalkOpts};
use crate::workspace::Workspace;

#[derive(Clone)]
pub struct Config {
    pub default_budget: usize,
    pub max_budget: usize,
    /// Bytes per token for byte-based sizing before the content-aware
    /// estimate (`tokens`) checks the result. See `Tokenizer`.
    pub bytes_per_token: f32,
    /// Files one walk may deliver before it stops and the answer is marked
    /// incomplete (0: unlimited).
    pub max_walk: u64,
    /// Wall-clock bound on a request's discovery (`None`: unlimited).
    pub deadline: Option<Duration>,
    /// Ceiling for cached content in total: half for file contents, a quarter
    /// each for outlines and for `path@etag` snapshots. Residency only: files
    /// and outlines are re-read on a miss, so search/read/trace/map answers do
    /// not depend on it (an evicted snapshot turns a diff into a full read).
    pub cache_bytes: usize,
}

/// Which tokenizer family budgets are calibrated to.
///
/// The content-aware estimate is fitted to the larger of o200k_base and the
/// legacy Claude tokenizer (evals/fit_estimator.py). Current Claude models
/// (4.7+) tokenize denser: exact counts recovered from real sessions
/// (evals/tokenizer_calibration.py) run 1.40× the estimate at the median for
/// speedread's own output (p90 1.49×) and 1.15× for plain numbered code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tokenizer {
    /// o200k / legacy Claude (the default for unknown clients).
    Legacy,
    /// Claude 4.7+ models.
    Claude,
    /// OpenAI o200k models (fewer tokens per byte than the estimate).
    OpenAi,
}

impl Tokenizer {
    pub fn parse(s: &str) -> Option<Tokenizer> {
        match s.trim().to_ascii_lowercase().as_str() {
            "legacy" | "default" | "o200k-or-legacy" => Some(Tokenizer::Legacy),
            "claude" | "anthropic" => Some(Tokenizer::Claude),
            "openai" | "o200k" | "gpt" | "codex" => Some(Tokenizer::OpenAi),
            _ => None,
        }
    }

    /// Tokenizer implied by an MCP client name, when the client only runs one
    /// model family.
    pub fn for_client(name: &str) -> Option<Tokenizer> {
        let n = name.to_ascii_lowercase();
        if n.contains("claude") {
            Some(Tokenizer::Claude)
        } else if n.contains("codex") || n.contains("openai") {
            Some(Tokenizer::OpenAi)
        } else {
            None
        }
    }

    /// (bytes per token for byte-based sizing, scale applied to estimates).
    pub fn params(self) -> (f32, f32) {
        match self {
            Tokenizer::Legacy => (2.6, 1.0),
            Tokenizer::Claude => (2.6 / 1.4, 1.4),
            Tokenizer::OpenAi => (3.6, 0.85),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            default_budget: 8000,
            // ~26 KB: inline in every client (Copilot CLI spills >30 KB to a
            // file; Claude Code warns above 10k tokens).
            max_budget: 10000,
            bytes_per_token: 2.6,
            max_walk: 1_000_000,
            deadline: Some(Duration::from_secs(10)),
            cache_bytes: 256 << 20,
        }
    }
}

/// Minimal LRU keyed map with a cost ceiling.
pub struct Lru<K, V> {
    map: HashMap<K, (V, u64, usize)>,
    order: BTreeMap<u64, K>,
    tick: u64,
    cost: usize,
    cap: usize,
}

impl<K: Hash + Eq + Clone, V: Clone> Lru<K, V> {
    pub fn new(cap: usize) -> Self {
        Lru {
            map: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            cost: 0,
            cap,
        }
    }

    pub fn get(&mut self, k: &K) -> Option<V> {
        let (v, t, _) = self.map.get_mut(k)?;
        self.order.remove(t);
        self.tick += 1;
        *t = self.tick;
        self.order.insert(self.tick, k.clone());
        Some(v.clone())
    }

    pub fn insert(&mut self, k: K, v: V, cost: usize) {
        if let Some((_, t, c)) = self.map.remove(&k) {
            self.order.remove(&t);
            self.cost -= c;
        }
        self.tick += 1;
        self.order.insert(self.tick, k.clone());
        self.map.insert(k, (v, self.tick, cost));
        self.cost += cost;
        while self.cost > self.cap && self.map.len() > 1 {
            let Some((&t, _)) = self.order.iter().next() else {
                break;
            };
            let key = self.order.remove(&t).unwrap();
            if let Some((_, _, c)) = self.map.remove(&key) {
                self.cost -= c;
            }
        }
    }
}

#[derive(Clone)]
pub enum Loaded {
    Text(Arc<Source>),
    Big(Arc<BigFile>),
}

/// Snapshot of a streamed file for append detection.
#[derive(Clone, Copy)]
pub struct BigSnap {
    pub len: u64,
    pub hash: u64,
    pub lines: u64,
    pub ends_nl: bool,
}

/// Cached relative file list of the primary root: (taken at, root, paths).
type FileListCache = Option<(Instant, PathBuf, Arc<Vec<String>>)>;

/// Minimum symbol line span eligible for session-level deduplication.
pub const DEDUP_MIN_LINES: u32 = 8;

const SENT_RANGE_CAP: usize = 256;
const MAX_RANGES_PER_FILE: usize = 64;

pub fn budget_limit(budget: usize) -> usize {
    budget + budget / 20
}

/// Whether session-level range deduplication is enabled via `SPEEDREAD_DEDUP=1`.
pub fn dedup_enabled() -> bool {
    std::env::var_os("SPEEDREAD_DEDUP").is_some_and(|v| v == "1")
}

type SentRangeMap = Lru<(PathBuf, u64), Vec<(u32, u32)>>;

/// Caches and calibration shared by every per-request view of an engine.
struct Shared {
    bpt: AtomicU32,
    /// Converts content-aware estimates to the client's tokenizer.
    token_scale: AtomicU32,
    tokenizer_pinned: std::sync::atomic::AtomicBool,
    sources: Mutex<Lru<PathBuf, Arc<Source>>>,
    outlines: Mutex<Lru<(u64, LangId), Arc<Outline>>>,
    snapshots: Mutex<Lru<u64, Arc<Source>>>,
    bigs: Mutex<Lru<PathBuf, Arc<BigFile>>>,
    big_snaps: Mutex<Lru<u64, BigSnap>>,
    files: Mutex<FileListCache>,
    sent_ranges: Mutex<SentRangeMap>,
    manifests: Mutex<Lru<ManifestKey, Arc<ManifestEntry>>>,
}

/// A workspace view plus shared state. [`Engine::scoped`] makes a view with a
/// different base directory for one request; caches are keyed by canonical
/// path and content, so views never see each other's files by mistake.
pub struct Engine {
    pub ws: Workspace,
    pub cfg: Config,
    /// Discovery limits of the request this view serves.
    pub limits: Arc<Limits>,
    shared: Arc<Shared>,
}

impl Engine {
    pub fn new(ws: Workspace, cfg: Config) -> Engine {
        let total = cfg.cache_bytes.max(1 << 20);
        let shared = Shared {
            bpt: AtomicU32::new(cfg.bytes_per_token.to_bits()),
            token_scale: AtomicU32::new(1.0f32.to_bits()),
            tokenizer_pinned: std::sync::atomic::AtomicBool::new(false),
            sources: Mutex::new(Lru::new(total / 2)),
            // Bounded by bytes: a count bound let generated files with
            // thousands of symbols each hold over a gigabyte.
            outlines: Mutex::new(Lru::new(total / 4)),
            snapshots: Mutex::new(Lru::new(total / 4)),
            bigs: Mutex::new(Lru::new(64)),
            big_snaps: Mutex::new(Lru::new(1024)),
            files: Mutex::new(None),
            sent_ranges: Mutex::new(Lru::new(SENT_RANGE_CAP)),
            manifests: Mutex::new(Lru::new(MANIFEST_CACHE_BYTES)),
        };
        Engine {
            ws,
            limits: Arc::new(Limits::new(cfg.max_walk, cfg.deadline)),
            cfg,
            shared: Arc::new(shared),
        }
    }

    /// Walk options carrying this request's limits.
    pub fn walk_opts(&self) -> WalkOpts {
        WalkOpts {
            limits: Some(self.limits.clone()),
            ..Default::default()
        }
    }

    /// Append the one-line reasons when this request's answer is partial
    /// (discovery cut short, files not read to their end), so a partial
    /// answer is never mistaken for a complete one.
    pub fn note_incomplete(&self, out: &mut String) {
        if let Some(note) = self.limits.note()
            && !out.contains("incomplete: ")
        {
            push_note(out, &note);
        }
        if let Some(note) = self.long_note()
            && !out.ends_with(&format!("{note}\n"))
        {
            push_note(out, &note);
        }
    }

    /// The note for files a text search read only up to a line too long
    /// to buffer, if there were any in this request.
    pub fn long_note(&self) -> Option<String> {
        self.limits.long_note(|p| self.ws.display(p))
    }

    /// The same engine with `base_dir` as the base for one request (`None`
    /// keeps the default). Fails when the directory is not usable; the base
    /// is never guessed from the process working directory.
    pub fn scoped(&self, base_dir: Option<&str>) -> Result<Engine, String> {
        let ws = match base_dir.map(str::trim).filter(|d| !d.is_empty()) {
            Some(dir) => self.ws.with_base(dir)?,
            None => self.ws.clone(),
        };
        Ok(Engine {
            ws,
            // A fresh request: its own deadline, counters and cancel flag.
            limits: Arc::new(Limits::new(self.cfg.max_walk, self.cfg.deadline)),
            cfg: self.cfg.clone(),
            shared: self.shared.clone(),
        })
    }

    fn bpt(&self) -> f32 {
        f32::from_bits(self.shared.bpt.load(Ordering::Relaxed))
    }

    pub fn token_scale(&self) -> f32 {
        f32::from_bits(self.shared.token_scale.load(Ordering::Relaxed))
    }

    /// OpenAI tokenizers (o200k) need fewer tokens than the estimate's
    /// Claude-calibrated fit.
    pub fn set_token_scale(&self, v: f32) {
        self.shared
            .token_scale
            .store(v.to_bits(), Ordering::Relaxed);
    }

    /// Content-aware token estimate of rendered text.
    pub fn estimate(&self, text: &[u8]) -> usize {
        (crate::tokens::estimate(text) * self.token_scale()).ceil() as usize
    }

    /// Bytes per token for views of `src`: the configured ratio, or less for
    /// token-dense content (JSON, SVG, base64, CJK…). Never more optimistic
    /// than the configured ratio.
    pub fn bpt_for(&self, src: &Source, numbers: bool) -> f32 {
        let base = self.bpt();
        let raw = src.data.len() as f32;
        if raw < 256.0 {
            return base;
        }
        let n = src.line_count() as f32;
        let (num_bytes, num_tokens) = if numbers {
            let d = (n.max(1.0).log10().floor() + 1.0).max(1.0);
            (n * (d + 1.0), n * crate::tokens::line_number_tokens(d))
        } else {
            (0.0, 0.0)
        };
        let est = (src.est_tokens() + num_tokens) * self.token_scale();
        ((raw + num_bytes) / est.max(1.0)).min(base)
    }

    /// Trim a finished response so its estimate fits `budget` (+5%).
    pub fn enforce_budget(&self, out: &mut String, budget: usize) -> bool {
        self.enforce_budget_kept(out, budget).0
    }

    /// Trim a finished response so its estimate fits `budget` (+5%), returning
    /// `(truncated, kept_bytes)` where `kept_bytes` excludes any appended notice.
    pub fn enforce_budget_kept(&self, out: &mut String, budget: usize) -> (bool, usize) {
        crate::tokens::fit_text_kept(out, budget_limit(budget), self.token_scale())
    }

    /// Calibrate budgets to a tokenizer family. Ignored once pinned (e.g. by
    /// `SPEEDREAD_TOKENIZER`), so client detection can't override the user.
    pub fn set_tokenizer(&self, t: Tokenizer, pin: bool) {
        if self.shared.tokenizer_pinned.load(Ordering::Relaxed) && !pin {
            return;
        }
        let (bpt, scale) = t.params();
        self.set_bytes_per_token(bpt);
        self.set_token_scale(scale);
        if pin {
            self.shared.tokenizer_pinned.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_bytes_per_token(&self, v: f32) {
        self.shared.bpt.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn tokens(&self, bytes: usize) -> usize {
        (bytes as f32 / self.bpt()).ceil() as usize
    }

    pub fn bytes_for(&self, tokens: usize) -> usize {
        (tokens as f32 * self.bpt()) as usize
    }

    pub fn budget(&self, requested: Option<usize>) -> usize {
        requested
            .unwrap_or(self.cfg.default_budget)
            .clamp(200, self.cfg.max_budget.max(200))
    }

    /// Load a file through the stamp-validated cache.
    pub fn load(&self, path: &Path) -> io::Result<Loaded> {
        let meta = std::fs::metadata(path)?;
        if meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "is a directory",
            ));
        }
        if !meta.is_file() {
            // FIFOs, sockets and devices would block or never end.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file (pipe, socket or device)",
            ));
        }
        let stamp = Stamp::of(&meta);
        if meta.len() > MAX_IN_MEMORY {
            if let Some(b) = self.shared.bigs.lock().get(&path.to_path_buf())
                && b.stamp == stamp
            {
                return Ok(Loaded::Big(b));
            }
            let b = Arc::new(BigFile::scan(path)?);
            self.shared
                .bigs
                .lock()
                .insert(path.to_path_buf(), b.clone(), 1);
            return Ok(Loaded::Big(b));
        }
        if let Some(s) = self.shared.sources.lock().get(&path.to_path_buf())
            && s.stamp == stamp
        {
            return Ok(Loaded::Text(s));
        }
        let s = Arc::new(Source::load(path)?);
        let cost = s.data.len() + s.lines.len() * 4 + 256;
        self.shared
            .sources
            .lock()
            .insert(path.to_path_buf(), s.clone(), cost);
        Ok(Loaded::Text(s))
    }

    pub fn load_text(&self, path: &Path) -> io::Result<Arc<Source>> {
        match self.load(path)? {
            Loaded::Text(s) => Ok(s),
            Loaded::Big(_) => Err(io::Error::other("file too large to load")),
        }
    }

    /// Outline plus the syntax tree, parsing once when the outline is not
    /// cached. The tree is not cached (trees are large; outlines are small).
    pub fn outline_with_tree(
        &self,
        src: &Source,
    ) -> Option<(Arc<Outline>, Option<tree_sitter::Tree>)> {
        let lang = src.lang?;
        if src.binary || src.data.len() > MAX_PARSE {
            return None;
        }
        let key = (src.hash, lang);
        if let Some(o) = self.shared.outlines.lock().get(&key) {
            let tree = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                outline::parse_tree_bounded(lang, &src.data, Some(&self.limits))
            }))
            .ok()
            .flatten();
            return Some((o, tree));
        }
        let (parsed, tree) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            outline::parse_outline_with_tree_bounded(
                lang,
                &src.data,
                &src.lines,
                Some(&self.limits),
            )
        }))
        .ok()
        .flatten()?;
        let o = Arc::new(parsed);
        let cost = o.heap_bytes();
        self.shared.outlines.lock().insert(key, o.clone(), cost);
        Some((o, tree))
    }

    /// Outline for a source (cached by content hash).
    pub fn outline(&self, src: &Source) -> Option<Arc<Outline>> {
        let lang = src.lang?;
        if src.binary || src.data.len() > MAX_PARSE {
            return None;
        }
        let key = (src.hash, lang);
        if let Some(o) = self.shared.outlines.lock().get(&key) {
            return Some(o);
        }
        // A parser bug on one odd file must not fail a whole batch.
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            outline::parse_outline_bounded(lang, &src.data, &src.lines, Some(&self.limits))
        }))
        .ok()
        .flatten()?;
        let o = Arc::new(parsed);
        let cost = o.heap_bytes();
        self.shared.outlines.lock().insert(key, o.clone(), cost);
        Some(o)
    }

    /// Remember content returned to the agent so `path@etag` can diff later.
    pub fn remember(&self, src: &Arc<Source>) {
        let cost = src.data.len() + 64;
        self.shared
            .snapshots
            .lock()
            .insert(src.etag(), src.clone(), cost);
    }

    pub fn snapshot(&self, etag: u64) -> Option<Arc<Source>> {
        self.shared.snapshots.lock().get(&etag)
    }

    pub fn remember_big(&self, b: &BigFile) {
        let snap = BigSnap {
            len: b.len,
            hash: b.hash,
            lines: b.lines,
            ends_nl: b.ends_nl,
        };
        self.shared.big_snaps.lock().insert(b.etag(), snap, 1);
    }

    pub fn big_snapshot(&self, etag: u64) -> Option<BigSnap> {
        self.shared.big_snaps.lock().get(&etag)
    }

    /// Record a 0-based inclusive line range sent in full for `src` when `SPEEDREAD_DEDUP=1`.
    pub fn record_sent_range(&self, src: &Source, start: u32, end: u32) {
        if !dedup_enabled() || start > end {
            return;
        }
        let key = (canonical_path_key(&src.path), src.etag());
        let mut guard = self.shared.sent_ranges.lock();
        let mut ranges = guard.get(&key).unwrap_or_default();
        merge_range(&mut ranges, start, end);
        guard.insert(key, ranges, 1);
    }

    /// True when `SPEEDREAD_DEDUP=1` and the 0-based inclusive range `start..=end`
    /// (at least [`DEDUP_MIN_LINES`] lines) was already sent for the same content `etag`.
    pub fn range_was_sent(&self, src: &Source, start: u32, end: u32) -> bool {
        if !dedup_enabled() || start > end {
            return false;
        }
        if end.saturating_sub(start).saturating_add(1) < DEDUP_MIN_LINES {
            return false;
        }
        let key = (canonical_path_key(&src.path), src.etag());
        let mut guard = self.shared.sent_ranges.lock();
        guard
            .get(&key)
            .is_some_and(|ranges| range_covered(&ranges, start, end))
    }

    pub(crate) fn manifest_get(&self, key: &ManifestKey) -> Option<Arc<ManifestEntry>> {
        self.shared.manifests.lock().get(key)
    }

    pub(crate) fn manifest_insert(&self, key: ManifestKey, entry: Arc<ManifestEntry>, cost: usize) {
        if cost <= MANIFEST_CACHE_BYTES {
            self.shared.manifests.lock().insert(key, entry, cost);
        }
    }

    /// Relative paths of all files under the base (cached briefly), for
    /// "did you mean" suggestions. Empty without a base: `/` is never walked.
    pub fn file_list(&self) -> Arc<Vec<String>> {
        let Some(root) = self.ws.base() else {
            return Arc::new(Vec::new());
        };
        {
            let g = self.shared.files.lock();
            if let Some((t, r, v)) = g.as_ref()
                && *r == root
                && t.elapsed() < Duration::from_secs(3)
            {
                return v.clone();
            }
        }
        let list = walk::list_files(&root, &self.walk_opts(), 250_000)
            .map(|(v, _)| {
                v.into_iter()
                    .filter_map(|e| {
                        e.path
                            .strip_prefix(&root)
                            .ok()
                            .map(|p| p.to_string_lossy().into_owned())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let list = Arc::new(list);
        *self.shared.files.lock() = Some((Instant::now(), root, list.clone()));
        list
    }
}

fn canonical_path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn merge_range(ranges: &mut Vec<(u32, u32)>, start: u32, end: u32) {
    ranges.push((start, end));
    ranges.sort_unstable();
    let mut write = 0usize;
    for read in 0..ranges.len() {
        let (s, e) = ranges[read];
        if write > 0 && s <= ranges[write - 1].1.saturating_add(1) {
            ranges[write - 1].1 = ranges[write - 1].1.max(e);
        } else {
            ranges[write] = (s, e);
            write += 1;
        }
    }
    ranges.truncate(write);
    if ranges.len() > MAX_RANGES_PER_FILE {
        let excess = ranges.len() - MAX_RANGES_PER_FILE;
        ranges.drain(..excess);
    }
}

fn range_covered(ranges: &[(u32, u32)], start: u32, end: u32) -> bool {
    ranges.iter().any(|&(a, b)| a <= start && end <= b)
}

fn push_note(out: &mut String, note: &str) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(note);
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_oldest_by_cost() {
        let mut l: Lru<u32, u32> = Lru::new(10);
        l.insert(1, 1, 4);
        l.insert(2, 2, 4);
        assert_eq!(l.get(&1), Some(1));
        l.insert(3, 3, 4);
        assert_eq!(l.get(&2), None);
        assert_eq!(l.get(&1), Some(1));
        assert_eq!(l.get(&3), Some(3));
    }

    #[test]
    fn tokenizer_profiles() {
        use Tokenizer::*;
        assert_eq!(Tokenizer::for_client("claude-code"), Some(Claude));
        assert_eq!(Tokenizer::for_client("Claude Desktop"), Some(Claude));
        assert_eq!(Tokenizer::for_client("codex-mcp-client"), Some(OpenAi));
        assert_eq!(Tokenizer::for_client("Visual Studio Code"), None);
        assert_eq!(Tokenizer::parse(" CLAUDE "), Some(Claude));
        assert_eq!(Tokenizer::parse("nope"), None);

        let dir = std::env::temp_dir();
        let ws = Workspace::new(vec![dir], false, false).unwrap();
        let e = Engine::new(ws, Config::default());
        let text = "fn parse(x: u32) -> u32 {\n    x + 1\n}\n".repeat(20);
        let base = e.estimate(text.as_bytes());
        let base_bytes = e.bytes_for(1000);
        e.set_tokenizer(Claude, false);
        let claude = e.estimate(text.as_bytes());
        assert!(
            (claude as f32 / base as f32 - 1.4).abs() < 0.02,
            "{claude} vs {base}"
        );
        assert!(e.bytes_for(1000) < base_bytes);
        // A pinned choice (SPEEDREAD_TOKENIZER) wins over client detection.
        e.set_tokenizer(Legacy, true);
        e.set_tokenizer(OpenAi, false);
        assert_eq!(e.estimate(text.as_bytes()), base);
    }

    #[test]
    fn sent_range_merging_and_coverage() {
        let mut ranges = Vec::new();
        merge_range(&mut ranges, 10, 20);
        merge_range(&mut ranges, 21, 30);
        assert_eq!(ranges, vec![(10, 30)]);
        assert!(range_covered(&ranges, 12, 25));
        assert!(!range_covered(&ranges, 9, 25));
        assert!(!range_covered(&ranges, 12, 31));
        merge_range(&mut ranges, 0, 5);
        assert_eq!(ranges, vec![(0, 5), (10, 30)]);
    }
}
