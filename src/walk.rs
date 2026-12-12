//! Parallel, .gitignore-aware directory walking.
//!
//! On macOS this uses `getattrlistbulk(2)`, which returns name, type, size,
//! mtime, inode and flags for a whole batch of directory entries per syscall
//! instead of readdir + one lstat per entry (2.6–6.4× faster on APFS in
//! published measurements). Gitignore semantics come from the `ignore` crate's
//! matchers, but `.gitignore`/`.ignore` files are only opened when the
//! directory listing shows they exist (the `ignore` walker probes for them in
//! every directory). Dataless iCloud placeholders and firmlinks are skipped.
//! Other platforms fall back to `ignore::WalkParallel`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::{Override, OverrideBuilder};

/// Directory names that are never walked into unless they are the root.
pub const ALWAYS_SKIP: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".jj",
    ".DS_Store",
    "node_modules",
    "__pycache__",
    ".venv",
    ".build",
    "DerivedData",
    ".gradle",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    ".next",
    ".turbo",
    ".parcel-cache",
];

const VENV_MARKERS: &[&[&str]] = &[
    &["pyvenv.cfg"],
    &["bin", "activate"],
    &["Scripts", "activate"],
    &["conda-meta", "history"],
];

fn has_exact_case_file(dir: &Path, parts: &[&str]) -> bool {
    let mut full = dir.to_path_buf();
    for part in parts {
        full.push(part);
    }
    if !std::fs::metadata(&full).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut cur = dir.to_path_buf();
    for &part in parts {
        let Ok(rd) = std::fs::read_dir(&cur) else {
            return false;
        };
        let expected = std::ffi::OsStr::new(part);
        if !rd.filter_map(Result::ok).any(|e| e.file_name() == expected) {
            return false;
        }
        cur.push(part);
    }
    true
}

fn is_python_virtualenv(dir: &Path) -> bool {
    VENV_MARKERS
        .iter()
        .any(|parts| has_exact_case_file(dir, parts))
}

fn should_skip_dir(name: &std::ffi::OsStr, path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    if bytes.ends_with(b".xcframework") || bytes.ends_with(b".dSYM") {
        return true;
    }
    if bytes == b"env" || bytes == b"venv" {
        return is_python_virtualenv(path);
    }
    false
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub path: PathBuf,
    pub depth: usize,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i128,
    /// iCloud placeholder whose content is not on disk.
    pub dataless: bool,
    /// A symbolic link (only reported with `WalkOpts::include_symlinks`;
    /// never followed).
    pub symlink: bool,
}

#[derive(Clone, Debug, Default)]
pub struct WalkOpts {
    /// ripgrep-style globs: `*.rs` includes, `!tests/**` excludes.
    pub globs: Vec<String>,
    pub max_depth: Option<usize>,
    pub include_dirs: bool,
    /// Report symlinks as entries (for listings). Walks never follow them.
    pub include_symlinks: bool,
    /// The request's discovery limits (`None`: unbounded).
    pub limits: Option<Arc<Limits>>,
}

/// Which limit stopped discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// A walk delivered `max_entries` files.
    Entries,
    /// The request ran past its deadline.
    Deadline,
    /// The client cancelled the request.
    Cancelled,
    /// More files mention a name than a definition lookup examines.
    Candidates,
}

/// Upper bound on files that mention a name and are parsed to find its
/// definitions.
pub const MAX_CANDIDATES: usize = 5000;

/// Discovery limits of one request, shared by every walk it performs.
///
/// The entry limit applies to each walk (a trace walks the same tree several
/// times); the deadline and cancellation apply to the request as a whole.
/// When a limit fires the walk stops and [`Limits::stopped`] says why, so the
/// answer can state that it is incomplete instead of claiming absence.
#[derive(Debug)]
pub struct Limits {
    max_entries: u64,
    budget: Option<Duration>,
    started: Instant,
    cancel: AtomicBool,
    stop: AtomicU8,
    examined: AtomicU64,
    /// Files a text search read only up to a line too long to buffer.
    long_lines: AtomicU64,
    /// The first of them in path order, to name one.
    long_first: parking_lot::Mutex<Option<PathBuf>>,
    /// Times a limit was reached, whether or not it became the reported one.
    events: AtomicU64,
    /// Files found to mention a name, by root and pattern: a trace asks the
    /// same question of the same tree several times, and one walk answers it.
    mentions: parking_lot::Mutex<Vec<(MentionKey, Mentions)>>,
    /// Whether those lists should cover every searchable file (a trace also
    /// reads call sites from them) or only files that can hold a definition.
    all_mentions: AtomicBool,
}

type MentionKey = (PathBuf, String);

/// Upper bound on files remembered as mentioning a name.
pub const MAX_MENTIONS: usize = 20_000;

/// The files of a tree with a line matching a pattern, in path order.
#[derive(Clone, Debug)]
pub struct Mentions {
    pub files: std::sync::Arc<Vec<PathBuf>>,
    /// False when the walk stopped early (a limit, or [`MAX_MENTIONS`]).
    pub complete: bool,
    /// Only files in a known language and of a parseable size were read.
    pub code_only: bool,
}

enum Admit {
    All,
    Partial(usize),
    Stop,
}

impl Limits {
    /// `max_entries` per walk and `deadline` per request; 0 / `None` disable.
    pub fn new(max_entries: u64, deadline: Option<Duration>) -> Limits {
        Limits {
            max_entries,
            budget: deadline.filter(|d| !d.is_zero()),
            started: Instant::now(),
            cancel: AtomicBool::new(false),
            stop: AtomicU8::new(0),
            examined: AtomicU64::new(0),
            long_lines: AtomicU64::new(0),
            long_first: parking_lot::Mutex::new(None),
            events: AtomicU64::new(0),
            mentions: parking_lot::Mutex::new(Vec::new()),
            all_mentions: AtomicBool::new(false),
        }
    }

    /// This request will look for occurrences as well as definitions.
    pub(crate) fn want_all_mentions(&self) {
        self.all_mentions.store(true, Ordering::Relaxed);
    }

    pub(crate) fn wants_all_mentions(&self) -> bool {
        self.all_mentions.load(Ordering::Relaxed)
    }

    /// How many times a limit has been reached so far; unchanged across a
    /// walk means the walk saw everything.
    pub(crate) fn events(&self) -> u64 {
        self.events.load(Ordering::Relaxed)
    }

    pub(crate) fn mentions(&self, root: &Path, pattern: &str) -> Option<Mentions> {
        self.mentions
            .lock()
            .iter()
            .find(|((r, p), _)| r == root && p == pattern)
            .map(|(_, m)| m.clone())
    }

    pub(crate) fn remember_mentions(&self, root: &Path, pattern: &str, m: Mentions) {
        const KEPT: usize = 16;
        let mut all = self.mentions.lock();
        if all.len() < KEPT {
            all.push(((root.to_path_buf(), pattern.to_string()), m));
        }
    }

    pub fn unlimited() -> Limits {
        Limits::new(0, None)
    }

    /// Stop this request's walks at their next entry.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Record that discovery was cut short. The first reason is kept.
    pub fn mark(&self, why: Stop) {
        let code = match why {
            Stop::Entries => 1,
            Stop::Deadline => 2,
            Stop::Cancelled => 3,
            Stop::Candidates => 4,
        };
        // The first cause is the one reported, except that running out of
        // time (or being cancelled) outranks a count limit: after it nothing
        // more was examined, whatever limit was hit before.
        let hard = matches!(why, Stop::Deadline | Stop::Cancelled);
        self.events.fetch_add(1, Ordering::Relaxed);
        let mut cur = self.stop.load(Ordering::Relaxed);
        let first = loop {
            if !(cur == 0 || (hard && matches!(cur, 1 | 4))) {
                return;
            }
            match self
                .stop
                .compare_exchange_weak(cur, code, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break cur == 0,
                Err(now) => cur = now,
            }
        };
        if first {
            match why {
                Stop::Cancelled => STATS.cancelled.fetch_add(1, Ordering::Relaxed),
                _ => STATS.stopped.fetch_add(1, Ordering::Relaxed),
            };
        }
    }

    pub fn stopped(&self) -> Option<Stop> {
        match self.stop.load(Ordering::Relaxed) {
            1 => Some(Stop::Entries),
            2 => Some(Stop::Deadline),
            3 => Some(Stop::Cancelled),
            4 => Some(Stop::Candidates),
            _ => None,
        }
    }

    /// Files delivered to this request so far, over all its walks.
    pub fn examined(&self) -> u64 {
        self.examined.load(Ordering::Relaxed)
    }

    /// Deadline or cancellation reached (checked for every entry seen, also
    /// ones a glob filters out).
    pub(crate) fn expired(&self) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            self.mark(Stop::Cancelled);
            return true;
        }
        if let Some(b) = self.budget
            && self.started.elapsed() >= b
        {
            self.mark(Stop::Deadline);
            return true;
        }
        false
    }

    fn admit(&self, seen: &AtomicU64, n: usize) -> Admit {
        if self.expired() {
            return Admit::Stop;
        }
        if self.max_entries == 0 {
            self.examined.fetch_add(n as u64, Ordering::Relaxed);
            return Admit::All;
        }
        let prev = seen.fetch_add(n as u64, Ordering::Relaxed);
        if prev.saturating_add(n as u64) <= self.max_entries {
            self.examined.fetch_add(n as u64, Ordering::Relaxed);
            return Admit::All;
        }
        let take = self.max_entries.saturating_sub(prev) as usize;
        if take == 0 {
            self.mark(Stop::Entries);
            return Admit::Stop;
        }
        self.examined.fetch_add(take as u64, Ordering::Relaxed);
        Admit::Partial(take)
    }

    /// Record that a text search stopped in `path` at a line too long to
    /// buffer (`search::MAX_LINE_BYTES`).
    pub(crate) fn long_line(&self, path: &Path) {
        self.long_lines.fetch_add(1, Ordering::Relaxed);
        let mut first = self.long_first.lock();
        if first.as_deref().is_none_or(|f| path < f) {
            *first = Some(path.to_path_buf());
        }
    }

    /// One line for the end of a response, when files were not read to
    /// their end. `show` renders a path for the reader.
    pub fn long_note(&self, show: impl Fn(&Path) -> String) -> Option<String> {
        let n = self.long_lines.load(Ordering::Relaxed) as usize;
        let first = self.long_first.lock().clone()?;
        let limit = crate::search::MAX_LINE_BYTES >> 20;
        Some(if n == 1 {
            format!(
                "not fully searched: 1 file has a line longer than {limit} MiB and was read only up to it: {}",
                show(&first)
            )
        } else {
            format!(
                "not fully searched: {} files have a line longer than {limit} MiB and were read only up to it, e.g. {}",
                crate::util::thousands(n),
                show(&first)
            )
        })
    }

    /// One line for the end of a response, when discovery was cut short.
    pub fn note(&self) -> Option<String> {
        let n = crate::util::thousands(self.examined() as usize);
        Some(match self.stopped()? {
            Stop::Entries => format!(
                "incomplete: a walk stopped at its limit of {} files; results may be missing. Narrow with a path or glob.",
                crate::util::thousands(self.max_entries as usize)
            ),
            Stop::Deadline => format!(
                "incomplete: stopped after {} ms ({n} files examined); results may be missing. Narrow with a path or glob.",
                self.budget.map(|b| b.as_millis()).unwrap_or(0)
            ),
            Stop::Cancelled => format!("incomplete: cancelled ({n} files examined)."),
            Stop::Candidates => format!(
                "incomplete: the name is in more files than a lookup examines (at most {} searched, {} parsed); definitions may be missing. Qualify it (path#Name) or narrow with a path.",
                crate::util::thousands(MAX_MENTIONS),
                crate::util::thousands(MAX_CANDIDATES)
            ),
        })
    }
}

pub fn build_overrides(root: &Path, globs: &[String]) -> anyhow::Result<Option<Override>> {
    if globs.is_empty() {
        return Ok(None);
    }
    let mut b = OverrideBuilder::new(root);
    for g in globs {
        let g = g.trim();
        if !g.is_empty() {
            b.add(g)
                .map_err(|e| anyhow::anyhow!("invalid glob {g:?}: {e}"))?;
        }
    }
    Ok(Some(b.build()?))
}

/// Process-wide discovery counters. They make "this request did not walk"
/// a testable property (`SPEEDREAD_STATS=1` prints them on exit).
pub struct Stats {
    /// Directory walks started.
    pub walks: AtomicU64,
    /// Entries delivered to callers.
    pub entries: AtomicU64,
    /// Requests whose discovery hit a limit.
    pub stopped: AtomicU64,
    /// Requests cancelled by the client.
    pub cancelled: AtomicU64,
}

pub static STATS: Stats = Stats {
    walks: AtomicU64::new(0),
    entries: AtomicU64::new(0),
    stopped: AtomicU64::new(0),
    cancelled: AtomicU64::new(0),
};

impl Stats {
    /// `walks=… entries=… stopped=… cancelled=…`
    pub fn line(&self) -> String {
        format!(
            "walks={} entries={} stopped={} cancelled={}",
            self.walks.load(Ordering::Relaxed),
            self.entries.load(Ordering::Relaxed),
            self.stopped.load(Ordering::Relaxed),
            self.cancelled.load(Ordering::Relaxed)
        )
    }
}

/// Walk `root` in parallel; `f` is called for every file (and directory when
/// `include_dirs`), from multiple threads. Returning `false` stops the walk.
pub fn walk<F>(root: &Path, opts: &WalkOpts, f: F) -> anyhow::Result<()>
where
    F: Fn(Entry) -> bool + Sync,
{
    walk_batches(root, opts, |batch| batch.into_iter().all(&f))
}

/// Like [`walk`], but `f` receives each directory's accepted entries as one
/// batch (one call — and one lock, for collectors — per directory).
pub fn walk_batches<F>(root: &Path, opts: &WalkOpts, f: F) -> anyhow::Result<()>
where
    F: Fn(Vec<Entry>) -> bool + Sync,
{
    let overrides = build_overrides(root, &opts.globs)?;
    STATS.walks.fetch_add(1, Ordering::Relaxed);
    let limits = opts.limits.as_deref();
    if limits.is_some_and(|l| l.expired()) {
        return Ok(());
    }
    // Entries this walk has delivered (the entry limit is per walk).
    let seen = AtomicU64::new(0);
    let f = |mut batch: Vec<Entry>| {
        if batch.is_empty() {
            return true;
        }
        let mut hit_limit = false;
        if let Some(l) = limits {
            match l.admit(&seen, batch.len()) {
                Admit::All => {}
                Admit::Partial(take) => {
                    batch.truncate(take);
                    hit_limit = true;
                }
                Admit::Stop => return false,
            }
        }
        STATS
            .entries
            .fetch_add(batch.len() as u64, Ordering::Relaxed);
        let cont = f(batch);
        if hit_limit {
            if cont && let Some(l) = limits {
                l.mark(Stop::Entries);
            }
            return false;
        }
        cont
    };
    #[cfg(target_os = "macos")]
    if !use_portable() {
        fast::walk(root, opts, overrides, &f);
        return Ok(());
    }
    portable::walk(root, opts, overrides, &|e| f(vec![e]));
    Ok(())
}

/// `SPEEDREAD_WALKER=portable` selects the `ignore`-crate walker (benchmarks,
/// or an escape hatch on unusual filesystems).
#[cfg(target_os = "macos")]
fn use_portable() -> bool {
    static PORTABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PORTABLE.get_or_init(|| std::env::var("SPEEDREAD_WALKER").is_ok_and(|v| v == "portable"))
}

const MAX_GITFILE_BYTES: u64 = 4096;

struct GitInfo {
    exclude_dir: PathBuf,
    is_linked_worktree: bool,
}

fn read_small_line(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_GITFILE_BYTES).read_to_end(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf).ok()?;
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn is_git_common_dir(dir: &Path) -> bool {
    dir.join("HEAD").is_file()
        || dir.join("objects").is_dir()
        || dir.join("info").is_dir()
        || dir.join("config").is_file()
        || std::fs::canonicalize(dir)
            .ok()
            .and_then(|p| p.file_name().map(|n| n == ".git"))
            .unwrap_or(false)
}

fn inspect_git_file(dir: &Path) -> Option<GitInfo> {
    let line = read_small_line(&dir.join(".git"))?;
    let raw = line.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let gitdir = dir.join(raw);
    let commondir_file = gitdir.join("commondir");
    if commondir_file.is_file()
        && let Some(common_raw) = read_small_line(&commondir_file)
    {
        let common_dir = gitdir.join(common_raw);
        if common_dir.is_dir() {
            let is_linked_worktree = is_git_common_dir(&common_dir);
            return Some(GitInfo {
                exclude_dir: common_dir,
                is_linked_worktree,
            });
        }
    }
    Some(GitInfo {
        exclude_dir: gitdir,
        is_linked_worktree: false,
    })
}

fn inspect_git_dir(dir: &Path) -> Option<GitInfo> {
    let dot_git = dir.join(".git");
    let md = std::fs::metadata(&dot_git).ok()?;
    if md.is_dir() {
        Some(GitInfo {
            exclude_dir: dot_git,
            is_linked_worktree: false,
        })
    } else if md.is_file() {
        inspect_git_file(dir)
    } else {
        None
    }
}

fn load_exclude_matcher(root: &Path, exclude_file: &Path) -> Option<Gitignore> {
    if !exclude_file.is_file() {
        return None;
    }
    let mut b = GitignoreBuilder::new(root);
    let _ = b.add(exclude_file);
    b.build().ok().filter(|g| !g.is_empty())
}

#[cfg(target_os = "macos")]
struct IgnoreNode {
    parent: Option<Arc<IgnoreNode>>,
    /// Lowest precedence first.
    matchers: Vec<Gitignore>,
}

#[cfg(target_os = "macos")]
fn is_ignored(stack: &Option<Arc<IgnoreNode>>, path: &Path, is_dir: bool) -> bool {
    let mut cur = stack.as_ref();
    while let Some(node) = cur {
        for m in node.matchers.iter().rev() {
            match m.matched(path, is_dir) {
                Match::None => {}
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
            }
        }
        cur = node.parent.as_ref();
    }
    false
}

fn load_matcher(dir: &Path, files: &[&str]) -> Option<Gitignore> {
    let mut b = GitignoreBuilder::new(dir);
    let mut any = false;
    for f in files {
        let p = dir.join(f);
        if p.is_file() && b.add(&p).is_none() {
            any = true;
        }
    }
    if !any {
        return None;
    }
    b.build().ok().filter(|g| !g.is_empty())
}

/// Ignore matchers that apply above the walk root: the global excludes file,
/// then every `.gitignore` from the enclosing repository root down to (but
/// excluding) `root` itself.
/// The global excludes file (`core.excludesFile`), the base of every stack.
#[cfg(target_os = "macos")]
fn global_node() -> Option<Arc<IgnoreNode>> {
    let (global, _) = Gitignore::global();
    (!global.is_empty()).then(|| {
        Arc::new(IgnoreNode {
            parent: None,
            matchers: vec![global],
        })
    })
}

/// A repository root is an ignore boundary: rules from an enclosing
/// repository (a dotfiles repo in `~`, a monorepo around a nested checkout)
/// never apply inside it, exactly as in git.
#[cfg(target_os = "macos")]
fn initial_stack(root: &Path, global: Option<Arc<IgnoreNode>>) -> (Option<Arc<IgnoreNode>>, bool) {
    let mut node = global;
    if root.join(".git").exists() {
        return (node, false);
    }
    let mut ancestors: Vec<&Path> = Vec::new();
    let mut cur = root.parent();
    while let Some(p) = cur {
        ancestors.push(p);
        if p.join(".git").exists() {
            break;
        }
        cur = p.parent();
    }
    let in_git = ancestors.last().is_some_and(|p| p.join(".git").exists());
    if in_git {
        for dir in ancestors.into_iter().rev() {
            let mut matchers = Vec::new();
            if let Some(info) = inspect_git_dir(dir)
                && let Some(m) = load_exclude_matcher(dir, &info.exclude_dir.join("info/exclude"))
            {
                matchers.push(m);
            }
            if let Some(m) = load_matcher(dir, &[".gitignore"]) {
                matchers.push(m);
            }
            if let Some(m) = load_matcher(dir, &[".ignore"]) {
                matchers.push(m);
            }
            if !matchers.is_empty() {
                node = Some(Arc::new(IgnoreNode {
                    parent: node,
                    matchers,
                }));
            }
        }
    }
    (node, in_git)
}

#[cfg(target_os = "macos")]
mod fast {
    use std::cell::RefCell;
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;
    const SF_FIRMLINK: u32 = 0x0080_0000;
    const SF_DATALESS: u32 = 0x4000_0000;
    const BUF_SIZE: usize = 256 * 1024;
    /// Bytes of always-present fields before the optional file group.
    const FIXED: usize = 68;

    struct Raw {
        name: Vec<u8>,
        objtype: u32,
        flags: u32,
        mtime_ns: i128,
        size: u64,
    }

    thread_local! {
        static BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; BUF_SIZE]);
    }

    fn rd_u32(b: &[u8], o: usize) -> u32 {
        u32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
    }
    fn rd_i32(b: &[u8], o: usize) -> i32 {
        i32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
    }
    fn rd_i64(b: &[u8], o: usize) -> i64 {
        i64::from_ne_bytes(b[o..o + 8].try_into().unwrap())
    }

    /// List a directory with getattrlistbulk. Record layout with
    /// FSOPT_PACK_INVAL_ATTRS (common attributes always present, 4-byte aligned):
    /// len u32 | returned attribute_set 20B | error u32 | name attrreference 8B |
    /// objtype u32 | modtime timespec 16B | flags u32 | fileid u64 | [datalength i64]
    /// The file group (datalength) is only packed for non-directories, so it is
    /// read only when the returned attribute set says it is present.
    fn list_dir(dir: &Path) -> std::io::Result<Vec<Raw>> {
        match list_dir_bulk(dir) {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOTSUP) | Some(libc::EINVAL) | Some(libc::ENOSYS)
                ) =>
            {
                list_dir_readdir(dir)
            }
            other => other,
        }
    }

    /// Fallback for filesystems without getattrlistbulk support.
    fn list_dir_readdir(dir: &Path) -> std::io::Result<Vec<Raw>> {
        use std::os::unix::fs::MetadataExt;
        let mut out = Vec::new();
        for ent in std::fs::read_dir(dir)? {
            let Ok(ent) = ent else { continue };
            let Ok(md) = ent.metadata() else { continue };
            let ft = md.file_type();
            out.push(Raw {
                name: ent.file_name().as_bytes().to_vec(),
                objtype: if ft.is_dir() {
                    VDIR
                } else if ft.is_file() {
                    VREG
                } else {
                    0
                },
                flags: 0,
                mtime_ns: md.mtime() as i128 * 1_000_000_000 + md.mtime_nsec() as i128,
                size: md.len(),
            });
        }
        Ok(out)
    }

    fn list_dir_bulk(dir: &Path) -> std::io::Result<Vec<Raw>> {
        let c = CString::new(dir.as_os_str().as_bytes())?;
        // SAFETY: valid NUL-terminated path.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: attrlist is a plain C struct; zero is a valid initial state.
        let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
        al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        al.commonattr = libc::ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_ERROR
            | libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_FLAGS
            | libc::ATTR_CMN_FILEID;
        al.fileattr = libc::ATTR_FILE_DATALENGTH;
        let mut out = Vec::new();
        let res = BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            loop {
                // SAFETY: fd is an open directory, buffers are valid for their lengths.
                let n = unsafe {
                    libc::getattrlistbulk(
                        fd,
                        &mut al as *mut libc::attrlist as *mut libc::c_void,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                        libc::FSOPT_PACK_INVAL_ATTRS as u64,
                    )
                };
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                if n == 0 {
                    return Ok(());
                }
                let mut off = 0usize;
                for _ in 0..n {
                    if off + FIXED > buf.len() {
                        break;
                    }
                    let b = &buf[off..];
                    let len = rd_u32(b, 0) as usize;
                    if len < FIXED || off + len > buf.len() {
                        break;
                    }
                    let rec = &b[..len];
                    let err = rd_u32(rec, 24);
                    let name_off = rd_i32(rec, 28);
                    let name_len = rd_u32(rec, 32) as usize;
                    let name_start = (28i64 + name_off as i64) as usize;
                    off += len;
                    if err != 0 || name_len == 0 || name_start + name_len > len {
                        continue;
                    }
                    let name = &rec[name_start..name_start + name_len - 1];
                    if name == b"." || name == b".." {
                        continue;
                    }
                    let objtype = rd_u32(rec, 36);
                    let secs = rd_i64(rec, 40);
                    let nsecs = rd_i64(rec, 48);
                    let flags = rd_u32(rec, 56);
                    let returned_file = rd_u32(rec, 16);
                    let size =
                        if returned_file & libc::ATTR_FILE_DATALENGTH != 0 && len >= FIXED + 8 {
                            rd_i64(rec, FIXED).max(0) as u64
                        } else {
                            0
                        };
                    out.push(Raw {
                        name: name.to_vec(),
                        objtype,
                        flags,
                        mtime_ns: secs as i128 * 1_000_000_000 + nsecs as i128,
                        size,
                    });
                }
            }
        });
        // SAFETY: closing the fd we opened.
        unsafe { libc::close(fd) };
        res.map(|_| out)
    }

    struct Ctx<'a, F> {
        f: &'a F,
        overrides: Option<Override>,
        global: Option<Arc<IgnoreNode>>,
        stop: AtomicBool,
        max_depth: Option<usize>,
        include_dirs: bool,
        include_symlinks: bool,
    }

    pub(super) fn walk<F>(root: &Path, opts: &WalkOpts, overrides: Option<Override>, f: &F)
    where
        F: Fn(Vec<Entry>) -> bool + Sync,
    {
        let ctx = Ctx {
            f,
            overrides,
            global: global_node(),
            stop: AtomicBool::new(false),
            max_depth: opts.max_depth,
            include_dirs: opts.include_dirs,
            include_symlinks: opts.include_symlinks,
        };
        let (stack, in_git) = initial_stack(root, ctx.global.clone());
        let ctx = &ctx;
        rayon::in_place_scope(|s| {
            s.spawn(move |s| process(s, ctx, root.to_path_buf(), 1, stack, in_git, None));
        });
    }

    fn process<'s, F>(
        s: &rayon::Scope<'s>,
        ctx: &'s Ctx<'s, F>,
        dir: PathBuf,
        depth: usize,
        parent: Option<Arc<IgnoreNode>>,
        in_git: bool,
        dir_entry: Option<Entry>,
    ) where
        F: Fn(Vec<Entry>) -> bool + Sync,
    {
        if ctx.stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut entries) = list_dir(&dir) else {
            if let Some(de) = dir_entry
                && !(ctx.f)(vec![de])
            {
                ctx.stop.store(true, Ordering::Relaxed);
            }
            return;
        };
        let mut batch: Vec<Entry> =
            Vec::with_capacity(entries.len() + usize::from(dir_entry.is_some()));
        // Deterministic order within a directory (APFS returns hash order).
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let git_entry = entries.iter().find(|e| e.name == b".git");
        let git_info = git_entry.and_then(|e| match e.objtype {
            VDIR => Some(GitInfo {
                exclude_dir: dir.join(".git"),
                is_linked_worktree: false,
            }),
            VREG => inspect_git_file(&dir),
            _ => inspect_git_dir(&dir),
        });
        if depth > 1 && in_git && git_info.as_ref().is_some_and(|g| g.is_linked_worktree) {
            return;
        }
        if let Some(de) = dir_entry {
            batch.push(de);
        }
        let has = |n: &[u8]| entries.iter().any(|e| e.name == n);
        let git = git_info.is_some();
        let (gi, ig) = (has(b".gitignore"), has(b".ignore"));
        let child_in_git = in_git || git;
        // A nested repository starts a fresh stack (global excludes only).
        let parent = if git { ctx.global.clone() } else { parent };
        let stack = if git || gi || ig {
            let mut matchers = Vec::new();
            if let Some(info) = &git_info
                && let Some(m) = load_exclude_matcher(&dir, &info.exclude_dir.join("info/exclude"))
            {
                matchers.push(m);
            }
            if gi && let Some(m) = load_matcher(&dir, &[".gitignore"]) {
                matchers.push(m);
            }
            if ig && let Some(m) = load_matcher(&dir, &[".ignore"]) {
                matchers.push(m);
            }
            if matchers.is_empty() {
                parent
            } else {
                Some(Arc::new(IgnoreNode { parent, matchers }))
            }
        } else {
            parent
        };
        for e in entries {
            if ctx.stop.load(Ordering::Relaxed) {
                return;
            }
            let is_dir = e.objtype == VDIR;
            let is_link = e.objtype == VLNK;
            if !is_dir && e.objtype != VREG && !(is_link && ctx.include_symlinks) {
                continue;
            }
            let name = OsStr::from_bytes(&e.name);
            if ALWAYS_SKIP.iter().any(|s| name == OsStr::new(s)) {
                continue;
            }
            let path = dir.join(name);
            if is_dir && should_skip_dir(name, &path) {
                continue;
            }
            let decided = match &ctx.overrides {
                Some(ov) => match ov.matched(&path, is_dir) {
                    Match::Ignore(_) => continue,
                    Match::Whitelist(_) => true,
                    Match::None => false,
                },
                None => false,
            };
            if !decided && is_ignored(&stack, &path, is_dir) {
                continue;
            }
            let entry = Entry {
                path,
                depth,
                is_dir,
                size: e.size,
                mtime_ns: e.mtime_ns,
                dataless: e.flags & SF_DATALESS != 0,
                symlink: is_link,
            };
            if is_dir {
                if e.flags & SF_FIRMLINK != 0 {
                    continue;
                }
                if ctx.max_depth.is_none_or(|m| depth < m) {
                    let st = stack.clone();
                    let p = entry.path.clone();
                    let emit = ctx.include_dirs.then_some(entry);
                    s.spawn(move |s| process(s, ctx, p, depth + 1, st, child_in_git, emit));
                } else if ctx.include_dirs
                    && !(child_in_git
                        && inspect_git_file(&entry.path).is_some_and(|g| g.is_linked_worktree))
                {
                    batch.push(entry);
                }
            } else {
                batch.push(entry);
            }
        }
        if !batch.is_empty() && !(ctx.f)(batch) {
            ctx.stop.store(true, Ordering::Relaxed);
        }
    }
}

mod portable {
    use std::os::unix::fs::MetadataExt;

    use ignore::{WalkBuilder, WalkState};

    use super::*;

    fn enclosing_git_root(root: &Path) -> Option<PathBuf> {
        let mut cur = Some(root);
        while let Some(p) = cur {
            if p.join(".git").exists() {
                return Some(p.to_path_buf());
            }
            cur = p.parent();
        }
        None
    }

    fn has_git_ancestor_within(path: &Path, stop_at: &Path) -> bool {
        let mut cur = path.parent();
        while let Some(p) = cur {
            if p.join(".git").exists() {
                return true;
            }
            if p == stop_at {
                break;
            }
            cur = p.parent();
        }
        false
    }

    struct RepoBoundary {
        root: PathBuf,
        exclude: Option<Gitignore>,
    }

    fn local_ignore_decision(
        path: &Path,
        is_dir: bool,
        boundary_root: &Path,
        cache: &parking_lot::RwLock<HashMap<PathBuf, Vec<Gitignore>>>,
    ) -> Option<bool> {
        let mut cur = path.parent();
        while let Some(dir) = cur {
            let decision = {
                let guard = cache.read();
                guard.get(dir).map(|matchers| {
                    for m in matchers.iter().rev() {
                        match m.matched(path, is_dir) {
                            Match::None => {}
                            Match::Whitelist(_) => return Some(true),
                            Match::Ignore(_) => return Some(false),
                        }
                    }
                    None
                })
            };
            let decided = match decision {
                Some(res) => res,
                None => {
                    let mut matchers = Vec::new();
                    if let Some(m) = load_matcher(dir, &[".gitignore"]) {
                        matchers.push(m);
                    }
                    if let Some(m) = load_matcher(dir, &[".ignore"]) {
                        matchers.push(m);
                    }
                    let mut res = None;
                    for m in matchers.iter().rev() {
                        match m.matched(path, is_dir) {
                            Match::None => {}
                            Match::Whitelist(_) => {
                                res = Some(true);
                                break;
                            }
                            Match::Ignore(_) => {
                                res = Some(false);
                                break;
                            }
                        }
                    }
                    cache.write().insert(dir.to_path_buf(), matchers);
                    res
                }
            };
            if decided.is_some() {
                return decided;
            }
            if dir == boundary_root {
                break;
            }
            cur = dir.parent();
        }
        None
    }

    pub(super) fn walk<F>(root: &Path, opts: &WalkOpts, overrides: Option<Override>, f: &F)
    where
        F: Fn(Entry) -> bool + Sync,
    {
        let mut b = WalkBuilder::new(root);
        let repo_root = enclosing_git_root(root);
        let root_in_git = repo_root.is_some();
        let mut initial_boundaries = Vec::new();
        let mut initial_active = false;
        if let Some(repo) = &repo_root {
            let exclude = inspect_git_dir(repo).and_then(|info| {
                load_exclude_matcher(repo, &info.exclude_dir.join("info/exclude"))
            });
            if exclude.is_some() {
                initial_active = true;
            }
            initial_boundaries.push(RepoBoundary {
                root: repo.clone(),
                exclude,
            });
        }
        let boundaries = Arc::new(parking_lot::RwLock::new(initial_boundaries));
        let has_active_exclude = Arc::new(AtomicBool::new(initial_active));
        let local_ignores: Arc<parking_lot::RwLock<HashMap<PathBuf, Vec<Gitignore>>>> =
            Arc::new(parking_lot::RwLock::new(HashMap::new()));
        let ov_for_filter = overrides.clone();
        let root_owned = root.to_path_buf();
        let boundaries_f = boundaries.clone();
        let has_active_exclude_f = has_active_exclude.clone();
        let local_ignores_f = local_ignores.clone();
        b.hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(false)
            .ignore(true)
            // A root that is itself a repository ignores enclosing repos' rules.
            .parents(!root.join(".git").exists())
            .require_git(false)
            .follow_links(false)
            .max_depth(opts.max_depth)
            .filter_entry(move |e| {
                if e.depth() > 0
                    && ALWAYS_SKIP
                        .iter()
                        .any(|s| e.file_name() == std::ffi::OsStr::new(s))
                {
                    return false;
                }
                let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
                if e.depth() > 0 && is_dir && should_skip_dir(e.file_name(), e.path()) {
                    return false;
                }
                if e.depth() > 0 && has_active_exclude_f.load(Ordering::Acquire) {
                    let whitelisted = ov_for_filter
                        .as_ref()
                        .is_some_and(|ov| ov.matched(e.path(), is_dir).is_whitelist());
                    if !whitelisted {
                        let excluded_in = {
                            let list = boundaries_f.read();
                            list.iter()
                                .filter(|b| e.path() != b.root && e.path().starts_with(&b.root))
                                .max_by_key(|b| b.root.as_os_str().len())
                                .and_then(|b| {
                                    b.exclude
                                        .as_ref()
                                        .filter(|gi| gi.matched(e.path(), is_dir).is_ignore())
                                        .map(|_| b.root.clone())
                                })
                        };
                        if let Some(boundary_root) = excluded_in
                            && local_ignore_decision(
                                e.path(),
                                is_dir,
                                &boundary_root,
                                &local_ignores_f,
                            ) != Some(true)
                        {
                            return false;
                        }
                    }
                }
                if e.depth() > 0
                    && is_dir
                    && let Some(info) = inspect_git_dir(e.path())
                {
                    if info.is_linked_worktree
                        && (root_in_git || has_git_ancestor_within(e.path(), &root_owned))
                    {
                        return false;
                    }
                    let exclude =
                        load_exclude_matcher(e.path(), &info.exclude_dir.join("info/exclude"));
                    let active = exclude.is_some();
                    boundaries_f.write().push(RepoBoundary {
                        root: e.path().to_path_buf(),
                        exclude,
                    });
                    if active {
                        has_active_exclude_f.store(true, Ordering::Release);
                    }
                }
                true
            });
        if let Some(ov) = overrides {
            b.overrides(ov);
        }
        let stop = AtomicBool::new(false);
        let include_dirs = opts.include_dirs;
        let include_symlinks = opts.include_symlinks;
        let limits = opts.limits.as_deref();
        b.build_parallel().run(|| {
            let stop = &stop;
            Box::new(move |res| {
                // Checked for every entry, so a glob that filters everything
                // out cannot outrun the deadline or a cancellation.
                if stop.load(Ordering::Relaxed) || limits.is_some_and(|l| l.expired()) {
                    return ignore::WalkState::Quit;
                }
                let Ok(e) = res else {
                    return WalkState::Continue;
                };
                if e.depth() == 0 {
                    return WalkState::Continue;
                }
                let Some(ft) = e.file_type() else {
                    return WalkState::Continue;
                };
                let is_dir = ft.is_dir();
                let is_link = ft.is_symlink();
                if !(is_dir || ft.is_file() || (is_link && include_symlinks)) {
                    return WalkState::Continue;
                }
                if is_dir && !include_dirs {
                    return WalkState::Continue;
                }
                let md = e.metadata().ok();
                let entry = Entry {
                    path: e.path().to_path_buf(),
                    depth: e.depth(),
                    is_dir,
                    size: md.as_ref().map(|m| m.len()).unwrap_or(0),
                    mtime_ns: md
                        .as_ref()
                        .map(|m| m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128)
                        .unwrap_or(0),
                    dataless: false,
                    symlink: is_link,
                };
                if f(entry) {
                    WalkState::Continue
                } else {
                    stop.store(true, Ordering::Relaxed);
                    WalkState::Quit
                }
            })
        });
    }
}

/// Collect all files under `root` (sorted bytewise), up to `limit`.
pub fn list_files(
    root: &Path,
    opts: &WalkOpts,
    limit: usize,
) -> anyhow::Result<(Vec<Entry>, bool)> {
    let out = parking_lot::Mutex::new(Vec::new());
    let truncated = AtomicBool::new(false);
    walk_batches(root, opts, |batch| {
        let mut v = out.lock();
        let room = limit.saturating_sub(v.len());
        if batch.len() > room {
            v.extend(batch.into_iter().take(room));
            truncated.store(true, Ordering::Relaxed);
            return false;
        }
        v.extend(batch);
        true
    })?;
    let mut v = out.into_inner();
    sort_by_path(&mut v);
    Ok((v, truncated.load(Ordering::Relaxed)))
}

/// Bytewise path order: deterministic and far cheaper than `Path::cmp`,
/// which re-parses components on every comparison.
pub fn sort_by_path(v: &mut [Entry]) {
    use std::os::unix::ffi::OsStrExt;
    v.sort_unstable_by(|a, b| {
        a.path
            .as_os_str()
            .as_bytes()
            .cmp(b.path.as_os_str().as_bytes())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn running_out_of_time_outranks_a_count_limit() {
        let l = Limits::unlimited();
        l.mark(Stop::Candidates);
        assert_eq!(l.stopped(), Some(Stop::Candidates));
        l.mark(Stop::Entries);
        assert_eq!(
            l.stopped(),
            Some(Stop::Candidates),
            "first count limit wins"
        );
        l.mark(Stop::Deadline);
        assert_eq!(l.stopped(), Some(Stop::Deadline));
        l.mark(Stop::Candidates);
        l.mark(Stop::Cancelled);
        assert_eq!(l.stopped(), Some(Stop::Deadline), "a hard stop is final");
    }

    #[test]
    fn walks_respecting_gitignore_and_globs() {
        let dir = std::env::temp_dir().join(format!("speedread-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/nested")).unwrap();
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".gitignore"), "target/\n*.log\n!keep.log\n").unwrap();
        fs::write(dir.join("src/nested/.gitignore"), "secret.txt\n").unwrap();
        for f in [
            "src/a.rs",
            "src/nested/b.rs",
            "src/nested/secret.txt",
            "target/debug/out.rs",
            "node_modules/x/i.js",
            "debug.log",
            "keep.log",
            "README.md",
            ".github-like",
        ] {
            fs::write(dir.join(f), "x\n").unwrap();
        }
        let root = dir.canonicalize().unwrap();
        let (files, _) = list_files(&root, &WalkOpts::default(), 1000).unwrap();
        let rel: Vec<String> = files
            .iter()
            .map(|e| {
                e.path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            rel,
            vec![
                ".github-like",
                ".gitignore",
                "README.md",
                "keep.log",
                "src/a.rs",
                "src/nested/.gitignore",
                "src/nested/b.rs"
            ]
        );
        // A nested repository is not subject to the outer repo's rules.
        fs::create_dir_all(dir.join("inner/.git")).unwrap();
        fs::write(dir.join("inner/.gitignore"), "").unwrap();
        fs::write(dir.join("inner/app.log"), "x\n").unwrap();
        #[cfg(target_os = "macos")]
        if !use_portable() {
            let (files, _) = list_files(&root, &WalkOpts::default(), 1000).unwrap();
            assert!(files.iter().any(|e| e.path.ends_with("inner/app.log")));
        }
        let (files, _) = list_files(&root.join("inner"), &WalkOpts::default(), 1000).unwrap();
        assert!(files.iter().any(|e| e.path.ends_with("inner/app.log")));
        fs::remove_dir_all(dir.join("inner")).unwrap();
        let opts = WalkOpts {
            globs: vec!["*.rs".into()],
            ..Default::default()
        };
        let (files, _) = list_files(&root, &opts, 1000).unwrap();
        assert_eq!(files.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn entry_limit_admits_partial_directory_batches() {
        let dir = std::env::temp_dir().join(format!("speedread-walk-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("small")).unwrap();
        fs::create_dir_all(dir.join("big")).unwrap();
        for name in ["a.txt", "b.txt"] {
            fs::write(dir.join("small").join(name), "small\n").unwrap();
        }
        for i in 0..20 {
            fs::write(dir.join("big").join(format!("f{i:02}.txt")), "big\n").unwrap();
        }
        let root = dir.canonicalize().unwrap();
        let walk_with = |path: &Path, max_entries: u64, caller_limit: usize| {
            let limits = Arc::new(Limits::new(max_entries, None));
            let opts = WalkOpts {
                limits: Some(limits.clone()),
                ..Default::default()
            };
            let (files, truncated) = list_files(path, &opts, caller_limit).unwrap();
            (files, truncated, limits)
        };

        let (files, truncated, limits) = walk_with(&root.join("big"), 10, 1000);
        assert_eq!(files.len(), 10);
        assert!(!truncated);
        assert_eq!(limits.examined(), 10);
        assert_eq!(limits.stopped(), Some(Stop::Entries));

        let (files, truncated, limits) = walk_with(&root, 10, 1000);
        assert_eq!(files.len(), 10);
        assert!(!truncated);
        assert_eq!(limits.examined(), 10);
        assert_eq!(limits.stopped(), Some(Stop::Entries));

        let (files, truncated, limits) = walk_with(&root.join("big"), 20, 1000);
        assert_eq!(files.len(), 20);
        assert!(!truncated);
        assert_eq!(limits.examined(), 20);
        assert_eq!(limits.stopped(), None);

        let (files, truncated, limits) = walk_with(&root, 21, 1000);
        assert_eq!(files.len(), 21);
        assert!(!truncated);
        assert_eq!(limits.examined(), 21);
        assert_eq!(limits.stopped(), Some(Stop::Entries));

        let (files, truncated, limits) = walk_with(&root.join("big"), 10, 5);
        assert_eq!(files.len(), 5);
        assert!(truncated);
        assert_eq!(limits.stopped(), None);

        fs::remove_dir_all(&dir).unwrap();
    }

    fn collect_walk(target: &Path, portable_only: bool) -> Vec<String> {
        let mut out: Vec<Entry> = Vec::new();
        let collected = parking_lot::Mutex::new(&mut out);
        let opts = WalkOpts::default();
        if portable_only {
            portable::walk(target, &opts, None, &|e| {
                collected.lock().push(e);
                true
            });
        } else {
            #[cfg(target_os = "macos")]
            fast::walk(target, &opts, None, &|batch| {
                collected.lock().extend(batch);
                true
            });
            #[cfg(not(target_os = "macos"))]
            portable::walk(target, &opts, None, &|e| {
                collected.lock().push(e);
                true
            });
        }
        sort_by_path(&mut out);
        out.into_iter()
            .map(|e| {
                e.path
                    .strip_prefix(target)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn temp_walk_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("speedread-walk-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn linked_worktree_honors_commondir_exclude_and_gitignore_negation() {
        let root = temp_walk_dir("wt-exclude");
        fs::create_dir_all(root.join("main/.git/info")).unwrap();
        fs::write(
            root.join("main/.git/info/exclude"),
            "*.excluded\n/root-only.tmp\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("main/.git/worktrees/wt1")).unwrap();
        fs::write(root.join("main/.git/worktrees/wt1/commondir"), "../..\n").unwrap();
        fs::create_dir_all(root.join("wt1/sub")).unwrap();
        fs::write(
            root.join("wt1/.git"),
            "gitdir: ../main/.git/worktrees/wt1\n",
        )
        .unwrap();
        fs::write(root.join("wt1/.gitignore"), "!keep.excluded\n").unwrap();
        fs::write(root.join("wt1/app.rs"), "pub fn wt1_file() {}\n").unwrap();
        fs::write(root.join("wt1/drop.excluded"), "excluded\n").unwrap();
        fs::write(root.join("wt1/keep.excluded"), "kept\n").unwrap();
        fs::write(root.join("wt1/root-only.tmp"), "excluded\n").unwrap();
        fs::write(root.join("wt1/sub/root-only.tmp"), "kept\n").unwrap();
        fs::write(root.join("wt1/sub/nested.excluded"), "excluded\n").unwrap();

        for portable_only in [false, true] {
            let mode = if portable_only { "portable" } else { "native" };
            let wt1 = collect_walk(&root.join("wt1"), portable_only);
            assert!(wt1.iter().any(|p| p == "app.rs"), "{mode}: {wt1:?}");
            assert!(wt1.iter().any(|p| p == "keep.excluded"), "{mode}: {wt1:?}");
            assert!(
                wt1.iter().any(|p| p == "sub/root-only.tmp"),
                "{mode}: {wt1:?}"
            );
            assert!(!wt1.iter().any(|p| p == "drop.excluded"), "{mode}: {wt1:?}");
            assert!(!wt1.iter().any(|p| p == "root-only.tmp"), "{mode}: {wt1:?}");
            assert!(
                !wt1.iter().any(|p| p == "sub/nested.excluded"),
                "{mode}: {wt1:?}"
            );

            let wt1_sub = collect_walk(&root.join("wt1/sub"), portable_only);
            assert!(
                wt1_sub.iter().any(|p| p == "root-only.tmp"),
                "{mode}: {wt1_sub:?}"
            );
            assert!(
                !wt1_sub.iter().any(|p| p == "nested.excluded"),
                "{mode}: {wt1_sub:?}"
            );
        }

        assert!(
            inspect_git_dir(&root.join("wt1"))
                .unwrap()
                .is_linked_worktree
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nested_linked_worktrees_skipped_at_depth_gt_0_and_walked_at_depth_0() {
        let root = temp_walk_dir("wt-nested");
        fs::create_dir_all(root.join("main/.git/info")).unwrap();
        fs::write(root.join("main/.git/info/exclude"), "*.excluded\n").unwrap();
        fs::write(root.join("main/src.rs"), "pub fn main_file() {}\n").unwrap();

        fs::create_dir_all(root.join("main/.git/worktrees/nested-x")).unwrap();
        fs::write(
            root.join("main/.git/worktrees/nested-x/commondir"),
            "../..\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("main/.claude/worktrees/x")).unwrap();
        fs::write(
            root.join("main/.claude/worktrees/x/.git"),
            format!(
                "gitdir: {}\n",
                root.join("main/.git/worktrees/nested-x").display()
            ),
        )
        .unwrap();
        fs::write(
            root.join("main/.claude/worktrees/x/dup.rs"),
            "fn dup() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("main/.claude/worktrees/x/hidden.excluded"),
            "excluded\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("main/.git/modules/sub/worktrees/s1")).unwrap();
        fs::write(
            root.join("main/.git/modules/sub/HEAD"),
            "ref: refs/heads/main\n",
        )
        .unwrap();
        fs::write(
            root.join("main/.git/modules/sub/worktrees/s1/commondir"),
            "../..\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("main/.claude/worktrees/sub-wt")).unwrap();
        fs::write(
            root.join("main/.claude/worktrees/sub-wt/.git"),
            "gitdir: ../../../.git/modules/sub/worktrees/s1\n",
        )
        .unwrap();
        fs::write(
            root.join("main/.claude/worktrees/sub-wt/dup2.rs"),
            "fn dup2() {}\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("bare-repo/worktrees/bw")).unwrap();
        fs::write(root.join("bare-repo/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join("bare-repo/worktrees/bw/commondir"), "../..\n").unwrap();
        fs::create_dir_all(root.join("main/.claude/worktrees/bare-wt")).unwrap();
        fs::write(
            root.join("main/.claude/worktrees/bare-wt/.git"),
            format!(
                "gitdir: {}\n",
                root.join("bare-repo/worktrees/bw").display()
            ),
        )
        .unwrap();
        fs::write(
            root.join("main/.claude/worktrees/bare-wt/bare.rs"),
            "fn bare() {}\n",
        )
        .unwrap();

        for portable_only in [false, true] {
            let mode = if portable_only { "portable" } else { "native" };
            let main_files = collect_walk(&root.join("main"), portable_only);
            assert!(
                main_files.iter().any(|p| p == "src.rs"),
                "{mode}: {main_files:?}"
            );
            assert!(
                !main_files.iter().any(|p| p.contains(".claude/worktrees/x")),
                "{mode}: {main_files:?}"
            );
            assert!(
                !main_files
                    .iter()
                    .any(|p| p.contains(".claude/worktrees/sub-wt")),
                "{mode}: {main_files:?}"
            );
            assert!(
                !main_files
                    .iter()
                    .any(|p| p.contains(".claude/worktrees/bare-wt")),
                "{mode}: {main_files:?}"
            );

            let direct = collect_walk(&root.join("main/.claude/worktrees/x"), portable_only);
            assert_eq!(direct, vec!["dup.rs"], "{mode}: {direct:?}");
        }

        assert!(
            inspect_git_dir(&root.join("main/.claude/worktrees/bare-wt"))
                .unwrap()
                .is_linked_worktree
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn submodules_are_not_skipped_and_honor_own_exclude_and_negation() {
        let root = temp_walk_dir("wt-submodules");
        fs::create_dir_all(root.join("main/.git/modules/vendor-lib/info")).unwrap();
        fs::write(
            root.join("main/.git/modules/vendor-lib/info/exclude"),
            "*.subexcl\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("main/vendor/lib")).unwrap();
        fs::write(
            root.join("main/vendor/lib/.git"),
            "gitdir: ../../.git/modules/vendor-lib\n",
        )
        .unwrap();
        fs::write(root.join("main/vendor/lib/.gitignore"), "!keep.subexcl\n").unwrap();
        fs::write(root.join("main/vendor/lib/mod.rs"), "pub fn sub() {}\n").unwrap();
        fs::write(root.join("main/vendor/lib/skip.subexcl"), "excluded\n").unwrap();
        fs::write(root.join("main/vendor/lib/keep.subexcl"), "kept\n").unwrap();

        fs::create_dir_all(root.join("main/.git/modules/worktrees/child")).unwrap();
        fs::create_dir_all(root.join("main/worktrees/child")).unwrap();
        fs::write(
            root.join("main/worktrees/child/.git"),
            "gitdir: ../../.git/modules/worktrees/child\n",
        )
        .unwrap();
        fs::write(root.join("main/worktrees/child/ok.rs"), "pub fn ok() {}\n").unwrap();

        assert!(
            !inspect_git_dir(&root.join("main/vendor/lib"))
                .unwrap()
                .is_linked_worktree
        );
        assert!(
            !inspect_git_dir(&root.join("main/worktrees/child"))
                .unwrap()
                .is_linked_worktree
        );

        for portable_only in [false, true] {
            let mode = if portable_only { "portable" } else { "native" };
            let main_files = collect_walk(&root.join("main"), portable_only);
            assert!(
                main_files.iter().any(|p| p == "vendor/lib/mod.rs"),
                "{mode}: {main_files:?}"
            );
            assert!(
                main_files.iter().any(|p| p == "vendor/lib/keep.subexcl"),
                "{mode}: {main_files:?}"
            );
            assert!(
                !main_files.iter().any(|p| p == "vendor/lib/skip.subexcl"),
                "{mode}: {main_files:?}"
            );
            assert!(
                main_files.iter().any(|p| p == "worktrees/child/ok.rs"),
                "{mode}: {main_files:?}"
            );
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn non_git_parent_walks_child_worktrees_with_exclude_and_negation() {
        let root = temp_walk_dir("wt-parent");
        fs::create_dir_all(root.join("main/.git/info")).unwrap();
        fs::write(root.join("main/.git/info/exclude"), "*.excluded\n").unwrap();
        fs::create_dir_all(root.join("main/.git/worktrees/wt2")).unwrap();
        fs::write(root.join("main/.git/worktrees/wt2/commondir"), "../..\n").unwrap();
        fs::create_dir_all(root.join("main/.git/worktrees/wt2-inner")).unwrap();
        fs::write(
            root.join("main/.git/worktrees/wt2-inner/commondir"),
            "../..\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("parent/wt2/.claude/worktrees/inner")).unwrap();
        fs::write(
            root.join("parent/wt2/.git"),
            "gitdir: ../../main/.git/worktrees/wt2\n",
        )
        .unwrap();
        fs::write(root.join("parent/wt2/.gitignore"), "!keep.excluded\n").unwrap();
        fs::write(root.join("parent/wt2/kept.rs"), "pub fn wt2_fn() {}\n").unwrap();
        fs::write(root.join("parent/wt2/drop.excluded"), "excluded\n").unwrap();
        fs::write(root.join("parent/wt2/keep.excluded"), "kept\n").unwrap();
        fs::write(
            root.join("parent/wt2/.claude/worktrees/inner/.git"),
            format!(
                "gitdir: {}\n",
                root.join("main/.git/worktrees/wt2-inner").display()
            ),
        )
        .unwrap();
        fs::write(
            root.join("parent/wt2/.claude/worktrees/inner/dup.rs"),
            "fn dup() {}\n",
        )
        .unwrap();

        for portable_only in [false, true] {
            let mode = if portable_only { "portable" } else { "native" };
            let files = collect_walk(&root.join("parent"), portable_only);
            assert!(
                files.iter().any(|p| p == "wt2/kept.rs"),
                "{mode}: {files:?}"
            );
            assert!(
                files.iter().any(|p| p == "wt2/keep.excluded"),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p == "wt2/drop.excluded"),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.contains(".claude/worktrees/inner")),
                "{mode}: {files:?}"
            );
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn outer_info_exclude_does_not_leak_into_nested_repos_or_submodules() {
        let root = temp_walk_dir("wt-boundary");
        fs::create_dir_all(root.join("main/.git/info")).unwrap();
        fs::write(root.join("main/.git/info/exclude"), "*.excluded\n").unwrap();
        fs::create_dir_all(root.join("main/.git/worktrees/wt1")).unwrap();
        fs::write(root.join("main/.git/worktrees/wt1/commondir"), "../..\n").unwrap();
        fs::create_dir_all(root.join("main/.git/modules/sub")).unwrap();

        fs::create_dir_all(root.join("wt1/inner/.git")).unwrap();
        fs::write(
            root.join("wt1/.git"),
            "gitdir: ../main/.git/worktrees/wt1\n",
        )
        .unwrap();
        fs::write(root.join("wt1/drop.excluded"), "excluded\n").unwrap();
        fs::write(root.join("wt1/inner/keep.excluded"), "nested repo\n").unwrap();

        fs::create_dir_all(root.join("wt1/vendor/sub")).unwrap();
        fs::write(
            root.join("wt1/vendor/sub/.git"),
            "gitdir: ../../../main/.git/modules/sub\n",
        )
        .unwrap();
        fs::write(root.join("wt1/vendor/sub/keep.excluded"), "submodule\n").unwrap();

        fs::create_dir_all(root.join("parent/wt2/inner/.git")).unwrap();
        fs::create_dir_all(root.join("main/.git/worktrees/wt2")).unwrap();
        fs::write(root.join("main/.git/worktrees/wt2/commondir"), "../..\n").unwrap();
        fs::write(
            root.join("parent/wt2/.git"),
            "gitdir: ../../main/.git/worktrees/wt2\n",
        )
        .unwrap();
        fs::write(root.join("parent/wt2/drop.excluded"), "excluded\n").unwrap();
        fs::write(root.join("parent/wt2/inner/keep.excluded"), "nested\n").unwrap();

        for portable_only in [false, true] {
            let mode = if portable_only { "portable" } else { "native" };
            let wt1 = collect_walk(&root.join("wt1"), portable_only);
            assert!(!wt1.iter().any(|p| p == "drop.excluded"), "{mode}: {wt1:?}");
            assert!(
                wt1.iter().any(|p| p == "inner/keep.excluded"),
                "{mode}: {wt1:?}"
            );
            assert!(
                wt1.iter().any(|p| p == "vendor/sub/keep.excluded"),
                "{mode}: {wt1:?}"
            );

            let parent = collect_walk(&root.join("parent"), portable_only);
            assert!(
                !parent.iter().any(|p| p == "wt2/drop.excluded"),
                "{mode}: {parent:?}"
            );
            assert!(
                parent.iter().any(|p| p == "wt2/inner/keep.excluded"),
                "{mode}: {parent:?}"
            );
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn env_venv_content_verified_and_apple_bundles_skipped_below_root() {
        let root = temp_walk_dir("env-bundles");
        fs::create_dir_all(root.join("pkg/env")).unwrap();
        fs::write(root.join("pkg/env/config.go"), "package env\n").unwrap();
        fs::create_dir_all(root.join("src/env/scripts")).unwrap();
        fs::write(root.join("src/env/index.ts"), "export const x = 1;\n").unwrap();
        fs::write(root.join("src/env/scripts/activate"), "# not Scripts\n").unwrap();

        fs::create_dir_all(root.join("env/lib")).unwrap();
        fs::write(root.join("env/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(root.join("env/lib/site.py"), "x = 1\n").unwrap();

        fs::create_dir_all(root.join("venv/bin")).unwrap();
        fs::write(root.join("venv/bin/activate"), "export VIRTUAL_ENV=1\n").unwrap();
        fs::write(root.join("venv/lib.py"), "x = 1\n").unwrap();

        fs::create_dir_all(root.join("win/venv/Scripts")).unwrap();
        fs::write(root.join("win/venv/Scripts/activate"), "rem win\n").unwrap();
        fs::write(root.join("win/venv/mod.py"), "x = 1\n").unwrap();

        fs::create_dir_all(root.join("conda/env/conda-meta")).unwrap();
        fs::write(root.join("conda/env/conda-meta/history"), "==> init\n").unwrap();
        fs::write(root.join("conda/env/pkg.py"), "x = 1\n").unwrap();

        fs::create_dir_all(root.join("Vendor/Foo.xcframework/ios-arm64")).unwrap();
        fs::write(
            root.join("Vendor/Foo.xcframework/ios-arm64/Foo.h"),
            "void foo(void);\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("build/App.dSYM/Contents/Resources/DWARF")).unwrap();
        fs::write(
            root.join("build/App.dSYM/Contents/Resources/DWARF/App"),
            "sym\n",
        )
        .unwrap();

        for portable_only in [false, true] {
            let mode = if portable_only { "portable" } else { "native" };
            let files = collect_walk(&root, portable_only);
            assert!(
                files.iter().any(|p| p == "pkg/env/config.go"),
                "{mode}: {files:?}"
            );
            assert!(
                files.iter().any(|p| p == "src/env/index.ts"),
                "{mode}: {files:?}"
            );
            assert!(
                files.iter().any(|p| p == "src/env/scripts/activate"),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.starts_with("env/")),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.starts_with("venv/")),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.starts_with("win/venv/")),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.starts_with("conda/env/")),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.contains("Foo.xcframework")),
                "{mode}: {files:?}"
            );
            assert!(
                !files.iter().any(|p| p.contains("App.dSYM")),
                "{mode}: {files:?}"
            );

            let xc_root = collect_walk(&root.join("Vendor/Foo.xcframework"), portable_only);
            assert!(
                xc_root.iter().any(|p| p == "ios-arm64/Foo.h"),
                "{mode}: {xc_root:?}"
            );
            let dsym_root = collect_walk(&root.join("build/App.dSYM"), portable_only);
            assert!(
                dsym_root
                    .iter()
                    .any(|p| p == "Contents/Resources/DWARF/App"),
                "{mode}: {dsym_root:?}"
            );
            let env_root = collect_walk(&root.join("env"), portable_only);
            assert!(
                env_root.iter().any(|p| p == "pyvenv.cfg"),
                "{mode}: {env_root:?}"
            );
        }

        fs::remove_dir_all(&root).unwrap();
    }
}
