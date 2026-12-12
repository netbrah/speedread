//! The `map` tool: a budgeted, .gitignore-aware directory overview.
//!
//! Directories are expanded breadth-first until the token budget is spent,
//! so the output is always a complete picture at some depth instead of a
//! listing that stops halfway down. Single-child directory chains collapse to
//! one line; with `symbols`, each file lists its top-level definitions.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io::Read;
use std::path::Path;

use rayon::prelude::*;

use crate::engine::Engine;
use crate::outline::{Kind, Symbol, Visibility, squash};
use crate::util::{human_bytes, plural, thousands};
use crate::walk::{self, WalkOpts};
use crate::workspace::PathError;

pub struct MapRequest {
    pub path: Option<String>,
    pub depth: Option<usize>,
    pub symbols: bool,
    pub globs: Vec<String>,
    pub budget: Option<usize>,
}

struct Dir {
    name: String,
    parent: usize,
    depth: usize,
    dirs: Vec<usize>,
    files: Vec<(String, u64)>,
    total_files: usize,
    total_bytes: u64,
}

/// Files listed per expanded directory before summarizing the rest.
const MAX_FILES: usize = 14;
/// Files listed at the root before summarizing: the root is always shown in
/// full for orientation (up to this sanity cap).
const MAX_ROOT_FILES: usize = 80;
const FACADE_STEMS: &[&str] = &["lib", "mod", "index", "main", "__init__", "init"];

fn is_facade_file(name: &str) -> bool {
    let base = name
        .strip_suffix(".d.ts")
        .or_else(|| name.strip_suffix(".d.mts"))
        .or_else(|| name.strip_suffix(".d.cts"))
        .unwrap_or_else(|| match name.rsplit_once('.') {
            Some((stem, _)) if !stem.is_empty() => stem,
            _ => name,
        });
    FACADE_STEMS.contains(&base)
}

fn file_cap(d: usize) -> usize {
    if d == 0 { MAX_ROOT_FILES } else { MAX_FILES }
}
/// Subdirectories listed per expanded directory (largest first).
const MAX_DIRS: usize = 24;
const MAX_MODULE_DOC: usize = 72;
const MAX_MANIFEST_BYTES: usize = 16 * 1024;
const MAX_MARKER_VALUE: usize = 64;

/// Orientation should be cheap: `map` defaults to a smaller budget.
pub const DEFAULT_MAP_BUDGET: usize = 3000;

pub fn map(e: &Engine, req: &MapRequest) -> String {
    let mut out = map_request(e, req);
    e.note_incomplete(&mut out);
    out
}

fn map_request(e: &Engine, req: &MapRequest) -> String {
    let budget = e.budget(Some(
        req.budget
            .unwrap_or(DEFAULT_MAP_BUDGET.min(e.cfg.default_budget)),
    ));
    let path = match &req.path {
        None => match e.ws.require_base() {
            Ok(p) => p,
            Err(msg) => return format!("map: {msg}\n"),
        },
        Some(p) => match e.ws.resolve(p) {
            Ok(p) => p,
            Err(PathError::NoBase(msg)) => return format!("map {p}: {msg}\n"),
            Err(PathError::NotFound(_)) => {
                let sugg = crate::workspace::suggest(p, &e.file_list(), 3);
                return if sugg.is_empty() {
                    format!("Not found: {p}\n")
                } else {
                    format!("Not found: {p}. Did you mean: {}\n", sugg.join(", "))
                };
            }
            Err(PathError::Outside(p)) => {
                return format!(
                    "Outside the workspace: {} ({})\n",
                    p.display(),
                    crate::workspace::FENCE_HINT
                );
            }
        },
    };
    if path.is_file() {
        let r = crate::read::ReadRequest {
            targets: vec![path.to_string_lossy().into_owned()],
            mode: crate::read::Mode::Outline,
            budget: Some(budget),
            numbers: true,
        };
        return crate::read::read(e, &r);
    }
    tree(e, &path, budget, req.symbols, &req.globs, req.depth)
}

pub fn tree(
    e: &Engine,
    root: &Path,
    budget: usize,
    symbols: bool,
    globs: &[String],
    max_depth: Option<usize>,
) -> String {
    let opts = WalkOpts {
        globs: globs.to_vec(),
        include_symlinks: true,
        ..e.walk_opts()
    };
    let (files, truncated) = match walk::list_files(root, &opts, 400_000) {
        Ok(v) => v,
        Err(err) => return format!("Cannot walk {}: {err}\n", e.ws.display(root)),
    };
    let mut dirs: Vec<Dir> = vec![Dir {
        name: String::new(),
        parent: 0,
        depth: 0,
        dirs: Vec::new(),
        files: Vec::new(),
        total_files: 0,
        total_bytes: 0,
    }];
    let mut index: HashMap<(usize, String), usize> = HashMap::new();
    let mut dataless = 0usize;
    for f in &files {
        let Ok(rel) = f.path.strip_prefix(root) else {
            continue;
        };
        if f.dataless {
            dataless += 1;
        }
        let comps: Vec<String> = rel
            .iter()
            .map(|c| c.to_string_lossy().into_owned())
            .collect();
        let Some((name, parents)) = comps.split_last() else {
            continue;
        };
        let mut cur = 0usize;
        for p in parents {
            let key = (cur, p.clone());
            cur = match index.get(&key) {
                Some(&i) => i,
                None => {
                    let i = dirs.len();
                    let depth = dirs[cur].depth + 1;
                    dirs.push(Dir {
                        name: p.clone(),
                        parent: cur,
                        depth,
                        dirs: Vec::new(),
                        files: Vec::new(),
                        total_files: 0,
                        total_bytes: 0,
                    });
                    dirs[cur].dirs.push(i);
                    index.insert(key, i);
                    i
                }
            };
        }
        dirs[cur].files.push((name.clone(), f.size));
    }
    // Totals bottom-up (children always have larger indices than parents).
    for i in (0..dirs.len()).rev() {
        let (nf, nb) = (
            dirs[i].files.len(),
            dirs[i].files.iter().map(|f| f.1).sum::<u64>(),
        );
        let (cf, cb) = dirs[i].dirs.iter().fold((0usize, 0u64), |acc, &c| {
            (acc.0 + dirs[c].total_files, acc.1 + dirs[c].total_bytes)
        });
        dirs[i].total_files = nf + cf;
        dirs[i].total_bytes = nb + cb;
    }
    for i in 0..dirs.len() {
        let mut ds = std::mem::take(&mut dirs[i].dirs);
        ds.sort_by(|a, b| dirs[*a].name.cmp(&dirs[*b].name));
        dirs[i].dirs = ds;
        if dirs[i].files.len() > file_cap(i) {
            dirs[i].files.sort_by(|a, b| {
                (!is_facade_file(&a.0))
                    .cmp(&!is_facade_file(&b.0))
                    .then_with(|| a.0.cmp(&b.0))
                    .then_with(|| a.1.cmp(&b.1))
            });
        } else {
            dirs[i].files.sort();
        }
    }

    let mut max_bytes = e.bytes_for(budget);
    let root_disp = e.ws.display(root);
    let mut dir_markers: HashMap<usize, Vec<String>> = HashMap::new();
    let root_marker_str = format_markers(ensure_markers(&dirs, 0, root, &mut dir_markers));
    let mut header = format!(
        "==> {}/{root_marker_str} ({}, {}; .gitignore respected{})\n",
        root_disp.trim_end_matches('/'),
        plural(dirs[0].total_files, "file"),
        human_bytes(dirs[0].total_bytes),
        if truncated { "; listing capped" } else { "" }
    );
    if dataless > 0 {
        header.push_str(&format!(
            "({} iCloud placeholders not downloaded)\n",
            thousands(dataless)
        ));
    }
    if dirs[0].total_files == 0 {
        header.push_str("(no files)\n");
        return header;
    }

    let mut notes: HashMap<(usize, usize), String> = HashMap::new();
    let annotate = |d: usize,
                    dirs: &[Dir],
                    notes: &mut HashMap<(usize, usize), String>,
                    dir_markers: &mut HashMap<usize, Vec<String>>| {
        let dir_path_buf = dir_path(dirs, d, root);
        let need_files: Vec<(usize, &(String, u64))> = dirs[d]
            .files
            .iter()
            .enumerate()
            .take(file_cap(d))
            .filter(|(k, _)| !notes.contains_key(&(d, *k)))
            .collect();
        if !need_files.is_empty() {
            let items: Vec<(usize, String)> = need_files
                .par_iter()
                .map(|&(k, (name, size))| {
                    (k, file_note(e, &dir_path_buf.join(name), *size, symbols))
                })
                .collect();
            for (k, n) in items {
                notes.insert((d, k), n);
            }
        }
        for cd in visible_dirs(dirs, d) {
            chain_end(dirs, cd, root, dir_markers);
        }
    };
    let listing_cost = |d: usize,
                        dirs: &[Dir],
                        notes: &HashMap<(usize, usize), String>,
                        dir_markers: &HashMap<usize, Vec<String>>|
     -> usize {
        let indent = 2 * dirs[d].depth;
        let mut c = 0;
        for cd in visible_dirs(dirs, d) {
            let mut end = cd;
            let mut name_len = dirs[cd].name.len();
            while dirs[end].files.is_empty() && dirs[end].dirs.len() == 1 {
                if dir_markers.get(&end).is_some_and(|m| !m.is_empty()) {
                    break;
                }
                end = dirs[end].dirs[0];
                name_len += 1 + dirs[end].name.len();
            }
            let marker_len = dir_markers.get(&end).map_or(0, |m| format_markers(m).len());
            c += indent + name_len + marker_len + 40;
        }
        if dirs[d].dirs.len() > MAX_DIRS {
            c += indent + 50;
        }
        for (k, (name, _)) in dirs[d].files.iter().enumerate().take(file_cap(d)) {
            c += indent + name.len() + 2 + notes.get(&(d, k)).map_or(6, |n| n.len());
        }
        if dirs[d].files.len() > file_cap(d) {
            c += indent + 60;
        }
        c
    };
    annotate(0, &dirs, &mut notes, &mut dir_markers);
    let score = |dirs: &[Dir], d: usize| -> u64 {
        let files = dirs[d].total_files as f64;
        let depth = dirs[d].depth.clamp(1, 30) as i32;
        let pen = effective_penalty(dirs, d) as i32;
        let mut v = files / 4f64.powi(depth - 1) / 32f64.powi(pen);
        if depth == 1 && pen == 0 {
            v *= 1000.0;
        }
        (v * 1_000_000.0) as u64
    };
    let has_positive_glob = globs.iter().any(|g| !g.starts_with('!'));
    let allow_dot_expand = max_depth.is_some() || has_positive_glob;
    let chain_has_dot = |mut start: usize, end: usize| -> bool {
        loop {
            if dirs[start].name.starts_with('.') {
                return true;
            }
            if start == end || dirs[start].dirs.len() != 1 {
                return false;
            }
            start = dirs[start].dirs[0];
        }
    };
    let auto_expand = |c: usize| -> bool { allow_dot_expand || !dirs[c].name.starts_with('.') };
    let mut out = String::new();
    for _attempt in 0..4 {
        let mut expanded = vec![false; dirs.len()];
        expanded[0] = true;
        let mut used = header.len() + listing_cost(0, &dirs, &notes, &dir_markers);
        let mut heap: BinaryHeap<(u64, Reverse<usize>)> = BinaryHeap::new();
        for c in visible_dirs(&dirs, 0) {
            if auto_expand(c) {
                heap.push((score(&dirs, c), Reverse(c)));
            }
        }
        while let Some((_, Reverse(orig_d))) = heap.pop() {
            if max_depth.is_some_and(|m| dirs[orig_d].depth >= m) {
                continue;
            }
            let d = chain_end(&dirs, orig_d, root, &mut dir_markers);
            if !allow_dot_expand && chain_has_dot(orig_d, d) {
                continue;
            }
            annotate(d, &dirs, &mut notes, &mut dir_markers);
            let c = listing_cost(d, &dirs, &notes, &dir_markers);
            if used + c > max_bytes {
                continue;
            }
            used += c;
            expanded[d] = true;
            for c in visible_dirs(&dirs, d) {
                if auto_expand(c) {
                    heap.push((score(&dirs, c), Reverse(c)));
                }
            }
        }
        out = header.clone();
        render_dir(&dirs, 0, &expanded, &notes, &dir_markers, &mut out, 0);
        let est = e.estimate(out.as_bytes());
        if est <= budget || max_bytes < 1024 {
            break;
        }
        max_bytes = (max_bytes as f64 * budget as f64 / est as f64 * 0.97) as usize;
    }
    e.enforce_budget(&mut out, budget);
    out
}

fn visible_dirs(dirs: &[Dir], d: usize) -> Vec<usize> {
    let mut v = dirs[d].dirs.clone();
    if v.len() > MAX_DIRS {
        v.sort_by(|a, b| {
            dirs[*a]
                .name
                .starts_with('.')
                .cmp(&dirs[*b].name.starts_with('.'))
                .then(dirs[*b].total_files.cmp(&dirs[*a].total_files))
                .then(dirs[*a].name.cmp(&dirs[*b].name))
        });
        v.truncate(MAX_DIRS);
    }
    v.sort_by(|a, b| {
        dirs[*a]
            .name
            .starts_with('.')
            .cmp(&dirs[*b].name.starts_with('.'))
            .then(dirs[*a].name.cmp(&dirs[*b].name))
    });
    v
}

fn penalty(name: &str) -> u8 {
    let n = name.to_ascii_lowercase();
    if n.starts_with('.') {
        return 3;
    }
    match n.as_str() {
        "vendor" | "third_party" | "third-party" | "external" | "deps" | "pods" | "carthage"
        | "coverage" | "node_modules" | "target" | "__pycache__" | "venv" => 3,
        "test" | "tests" | "__tests__" | "spec" | "specs" | "fixtures" | "testdata"
        | "test-data" | "e2e" | "benches" | "bench" | "benchmarks" | "examples" | "samples"
        | "docs" | "doc" | "eval" | "evals" | "script" | "scripts" | "generated" | "gen"
        | "migrations" | "migration" | "dist" | "build" | "out" | "packaging" | "deploy"
        | "tools" => 2,
        _ => 0,
    }
}

fn effective_penalty(dirs: &[Dir], mut d: usize) -> u8 {
    let mut max_p = 0;
    while d != 0 {
        max_p = max_p.max(penalty(&dirs[d].name));
        if max_p == 3 {
            break;
        }
        d = dirs[d].parent;
    }
    max_p
}

/// `.ts 35, .json 3` for a list of file names.
fn ext_summary<'a>(names: impl Iterator<Item = &'a str>, top: usize) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for n in names {
        let ext = match n.rsplit_once('.') {
            Some((stem, e)) if !stem.is_empty() => e,
            _ => "",
        };
        *counts.entry(ext).or_insert(0) += 1;
    }
    let mut v: Vec<(&str, usize)> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    v.into_iter()
        .take(top)
        .map(|(e, c)| {
            if e.is_empty() {
                format!("(no ext) {c}")
            } else {
                format!(".{e} {c}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn chain_end(
    dirs: &[Dir],
    mut d: usize,
    root: &Path,
    dir_markers: &mut HashMap<usize, Vec<String>>,
) -> usize {
    while dirs[d].files.is_empty() && dirs[d].dirs.len() == 1 {
        if !ensure_markers(dirs, d, root, dir_markers).is_empty() {
            break;
        }
        d = dirs[d].dirs[0];
    }
    ensure_markers(dirs, d, root, dir_markers);
    d
}

fn ensure_markers<'a>(
    dirs: &[Dir],
    d: usize,
    root: &Path,
    cache: &'a mut HashMap<usize, Vec<String>>,
) -> &'a [String] {
    cache
        .entry(d)
        .or_insert_with(|| sniff_dir_markers(&dir_path(dirs, d, root)))
}

fn format_markers(markers: &[String]) -> String {
    if markers.is_empty() {
        String::new()
    } else {
        format!(" {}", markers.join(" "))
    }
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let end = s.char_indices().nth(keep).map_or(s.len(), |(idx, _)| idx);
    format!("{}…", s[..end].trim_end())
}

fn sanitize_marker_value(raw: &str) -> Option<String> {
    let clean: String = squash(raw)
        .chars()
        .filter(|c| !c.is_control() && *c != ']')
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(clip_chars(trimmed, MAX_MARKER_VALUE))
    }
}

fn read_prefix(path: &Path, limit: usize) -> Option<String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    {
        if std::fs::symlink_metadata(path)
            .ok()?
            .file_type()
            .is_symlink()
        {
            return None;
        }
    }
    let file = opts.open(path).ok()?;
    let md = file.metadata().ok()?;
    if !md.is_file() {
        return None;
    }
    let cap = md.len().min(limit as u64) as usize;
    let mut buf = Vec::with_capacity(cap);
    file.take(limit as u64).read_to_end(&mut buf).ok()?;
    if memchr::memchr(0, &buf).is_some() {
        return None;
    }
    match String::from_utf8(buf) {
        Ok(s) => Some(s),
        Err(err) => {
            let valid_up_to = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid_up_to);
            String::from_utf8(bytes).ok()
        }
    }
}

fn sniff_dir_markers(dir: &Path) -> Vec<String> {
    let mut markers = Vec::new();
    if let Some(m) = sniff_worktree(dir) {
        markers.push(m);
    }
    if let Some(m) = sniff_cargo(dir) {
        markers.push(m);
    }
    if let Some(m) = sniff_package_json(dir) {
        markers.push(m);
    }
    if let Some(m) = sniff_pnpm_workspace(dir) {
        markers.push(m);
    }
    if let Some(m) = sniff_go_mod(dir) {
        markers.push(m);
    }
    if let Some(m) = sniff_pyproject(dir) {
        markers.push(m);
    }
    markers
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
}

fn sniff_worktree(dir: &Path) -> Option<String> {
    let dot_git = dir.join(".git");
    let text = read_prefix(&dot_git, 1024)?;
    let gitdir_raw = first_non_empty_line(&text)?.strip_prefix("gitdir:")?.trim();
    if gitdir_raw.is_empty() {
        return None;
    }
    let gitdir = dir.join(gitdir_raw);
    let commondir = read_prefix(&gitdir.join("commondir"), 1024)?;
    first_non_empty_line(&commondir)?;
    let back_text = read_prefix(&gitdir.join("gitdir"), 1024)?;
    let back_raw = first_non_empty_line(&back_text)?;
    let expected = std::fs::canonicalize(&dot_git).ok()?;
    let actual = std::fs::canonicalize(gitdir.join(back_raw)).ok()?;
    if actual != expected {
        return None;
    }
    let head = read_prefix(&gitdir.join("HEAD"), 1024)?;
    let head_line = first_non_empty_line(&head)?;
    let label = if let Some(branch) = head_line.strip_prefix("ref: refs/heads/") {
        sanitize_marker_value(branch)?
    } else if head_line.len() >= 7 && head_line.bytes().all(|b| b.is_ascii_hexdigit()) {
        head_line[..7].to_string()
    } else {
        return None;
    };
    Some(format!("[worktree: {label}]"))
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn parse_toml_section(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix("[[") {
        return rest.strip_suffix("]]").map(str::trim);
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        return rest.strip_suffix(']').map(str::trim);
    }
    None
}

fn parse_toml_kv(trimmed: &str) -> Option<(&str, &str)> {
    let (k, v) = trimmed.split_once('=')?;
    Some((k.trim(), v.trim()))
}

fn parse_toml_string_value(val: &str) -> Option<String> {
    let v = val.trim();
    if let Some(rest) = v.strip_prefix('"') {
        let mut out = String::new();
        let mut escape = false;
        for c in rest.chars() {
            if escape {
                out.push(match c {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    '"' => '"',
                    '\\' => '\\',
                    other => other,
                });
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                return Some(out);
            } else {
                out.push(c);
            }
        }
        None
    } else if let Some(rest) = v.strip_prefix('\'') {
        let end = rest.find('\'')?;
        Some(rest[..end].to_string())
    } else {
        None
    }
}

fn scan_toml_array_strings(chunk: &str, items: &mut Vec<String>, closed: &mut bool) {
    let bytes = chunk.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b']' => {
                *closed = true;
                return;
            }
            b'"' => {
                i += 1;
                let mut s = String::new();
                let mut escape = false;
                let mut terminated = false;
                let rest = &chunk[i..];
                let mut consumed = 0;
                for (off, ch) in rest.char_indices() {
                    consumed = off + ch.len_utf8();
                    if escape {
                        s.push(ch);
                        escape = false;
                    } else if ch == '\\' {
                        escape = true;
                    } else if ch == '"' {
                        terminated = true;
                        break;
                    } else {
                        s.push(ch);
                    }
                }
                i += consumed;
                if terminated {
                    items.push(s);
                }
            }
            b'\'' => {
                i += 1;
                if let Some(rel_end) = chunk[i..].find('\'') {
                    items.push(chunk[i..i + rel_end].to_string());
                    i += rel_end + 1;
                } else {
                    return;
                }
            }
            _ => i += 1,
        }
    }
}

fn sniff_cargo(dir: &Path) -> Option<String> {
    let text = read_prefix(&dir.join("Cargo.toml"), MAX_MANIFEST_BYTES)?;
    let mut section = "";
    let mut has_workspace = false;
    let mut pkg_name: Option<String> = None;
    let mut members: Vec<String> = Vec::new();
    let mut in_members = false;
    let mut members_closed = false;

    for raw_line in text.trim_start_matches('\u{feff}').lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if in_members {
            if line.starts_with('[') && parse_toml_section(line).is_some() {
                in_members = false;
                members.clear();
            } else {
                scan_toml_array_strings(line, &mut members, &mut members_closed);
                if members_closed {
                    in_members = false;
                }
                continue;
            }
        }
        if let Some(sec) = parse_toml_section(line) {
            section = sec;
            if section == "workspace" || section.starts_with("workspace.") {
                has_workspace = true;
            }
            continue;
        }
        if section == "package"
            && pkg_name.is_none()
            && let Some((k, v)) = parse_toml_kv(line)
            && k == "name"
            && let Some(name) = parse_toml_string_value(v).and_then(|s| sanitize_marker_value(&s))
        {
            pkg_name = Some(name);
        } else if section == "workspace"
            && !members_closed
            && let Some((k, v)) = parse_toml_kv(line)
            && k == "members"
            && let Some(rest) = v.strip_prefix('[')
        {
            scan_toml_array_strings(rest, &mut members, &mut members_closed);
            if !members_closed {
                in_members = true;
            }
        }
    }

    if has_workspace {
        let concrete_count = if members_closed
            && !members.is_empty()
            && !members.iter().any(|m| m.contains(['*', '?', '[']))
        {
            Some(members.len())
        } else {
            None
        };
        return Some(match (pkg_name, concrete_count) {
            (Some(name), Some(n)) => {
                format!("[rust workspace: {name}, {}]", plural(n, "member"))
            }
            (Some(name), None) => format!("[rust workspace: {name}]"),
            (None, Some(n)) => format!("[rust workspace, {}]", plural(n, "member")),
            (None, None) => "[rust workspace]".to_string(),
        });
    }

    let name = pkg_name?;
    let has_lib = dir.join("src/lib.rs").is_file();
    let has_bin = dir.join("src/main.rs").is_file();
    let kind = match (has_lib, has_bin) {
        (true, true) => ", lib+bin",
        (true, false) => ", lib",
        (false, true) => ", bin",
        (false, false) => "",
    };
    Some(format!("[rust: {name}{kind}]"))
}

#[derive(Default)]
struct PkgInfo {
    name: Option<String>,
    has_workspaces: bool,
}

struct OptStringSeed<'a>(&'a mut Option<String>);

impl<'de> serde::de::DeserializeSeed<'de> for OptStringSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct StrVisitor<'a>(&'a mut Option<String>);

        impl<'de> serde::de::Visitor<'de> for StrVisitor<'_> {
            type Value = ();

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("package name value")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
                *self.0 = sanitize_marker_value(v);
                Ok(())
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
                Ok(())
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
                Ok(())
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
                Ok(())
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
                Ok(())
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
                Ok(())
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(())
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(())
            }
        }

        deserializer.deserialize_any(StrVisitor(self.0))
    }
}

struct WorkspacesSeed<'a>(&'a mut bool);

impl<'de> serde::de::DeserializeSeed<'de> for WorkspacesSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct WsVisitor<'a>(&'a mut bool);

        impl<'de> serde::de::Visitor<'de> for WsVisitor<'_> {
            type Value = ();

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("workspaces value")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    *self.0 = true;
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                }
                Ok(())
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                if map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {
                    *self.0 = true;
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                }
                Ok(())
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
                Ok(())
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
                Ok(())
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
                Ok(())
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
                Ok(())
            }

            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<(), E> {
                Ok(())
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
                Ok(())
            }
        }

        deserializer.deserialize_any(WsVisitor(self.0))
    }
}

struct PkgVisitor<'a>(&'a mut PkgInfo);

impl<'de> serde::de::Visitor<'de> for PkgVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("package.json object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "name" if self.0.name.is_none() => {
                    map.next_value_seed(OptStringSeed(&mut self.0.name))?;
                }
                "workspaces" => {
                    map.next_value_seed(WorkspacesSeed(&mut self.0.has_workspaces))?;
                }
                _ => {
                    let _ = map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            if self.0.name.is_some() && self.0.has_workspaces {
                return Ok(());
            }
        }
        Ok(())
    }
}

fn sniff_package_json(dir: &Path) -> Option<String> {
    let text = read_prefix(&dir.join("package.json"), MAX_MANIFEST_BYTES)?;
    let trimmed = text.trim_start_matches('\u{feff}');
    let mut info = PkgInfo::default();
    let mut de = serde_json::Deserializer::from_str(trimmed);
    let _ = serde::de::Deserializer::deserialize_map(&mut de, PkgVisitor(&mut info));
    if info.has_workspaces {
        return Some(match info.name {
            Some(n) => format!("[node workspace: {n}]"),
            None => "[node workspace]".to_string(),
        });
    }
    info.name.map(|n| format!("[ts/js: {n}]"))
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn unquote_yaml_scalar(raw: &str) -> &str {
    let t = raw.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].trim()
    } else {
        t
    }
}

fn parse_yaml_flow_items(mut rest: &str, out: &mut Vec<String>) -> bool {
    let mut closed = false;
    if let Some(close) = rest.find(']') {
        rest = &rest[..close];
        closed = true;
    }
    for part in rest.split(',') {
        let val = unquote_yaml_scalar(part);
        if !val.is_empty() {
            out.push(val.to_string());
        }
    }
    closed
}

fn sniff_pnpm_workspace(dir: &Path) -> Option<String> {
    let text = read_prefix(&dir.join("pnpm-workspace.yaml"), MAX_MANIFEST_BYTES)?;
    let truncated = text.len() + 4 >= MAX_MANIFEST_BYTES;
    let mut entries: Vec<String> = Vec::new();
    let mut in_packages = false;
    let mut in_flow = false;
    let mut packages_indent = 0usize;

    for raw_line in text.trim_start_matches('\u{feff}').lines() {
        let clean = strip_yaml_comment(raw_line);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = clean.len() - clean.trim_start_matches([' ', '\t']).len();
        if in_flow {
            if parse_yaml_flow_items(trimmed, &mut entries) {
                break;
            }
            continue;
        }
        if !in_packages {
            if indent == 0
                && let Some(rest) = trimmed.strip_prefix("packages:")
            {
                let rest = rest.trim();
                if let Some(after) = rest.strip_prefix('[') {
                    if parse_yaml_flow_items(after, &mut entries) {
                        break;
                    }
                    in_flow = true;
                } else if rest.is_empty() {
                    in_packages = true;
                    packages_indent = indent;
                }
            }
            continue;
        }
        if indent <= packages_indent && !trimmed.starts_with('-') {
            break;
        }
        if let Some(after) = trimmed.strip_prefix('-')
            && (after.is_empty() || after.starts_with(|c: char| c.is_ascii_whitespace()))
        {
            let val = unquote_yaml_scalar(after);
            if !val.is_empty() {
                entries.push(val.to_string());
            }
        }
    }

    if entries.is_empty() {
        return None;
    }
    let positive: Vec<&str> = entries
        .iter()
        .map(String::as_str)
        .filter(|e| !e.starts_with('!'))
        .collect();
    let concrete_count = (!truncated
        && !positive.is_empty()
        && !positive.iter().any(|e| e.contains(['*', '?', '[', '{'])))
    .then_some(positive.len());
    Some(match concrete_count {
        Some(n) => format!("[pnpm workspace, {}]", plural(n, "package")),
        None => "[pnpm workspace]".to_string(),
    })
}

fn sniff_go_mod(dir: &Path) -> Option<String> {
    let text = read_prefix(&dir.join("go.mod"), MAX_MANIFEST_BYTES)?;
    for raw_line in text.trim_start_matches('\u{feff}').lines() {
        let no_comment = raw_line.split_once("//").map_or(raw_line, |(l, _)| l);
        let line = no_comment.trim();
        let Some(rest) = line.strip_prefix("module") else {
            continue;
        };
        if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
            continue;
        }
        let rest = rest.trim();
        let raw_mod = if let Some(inner) = rest.strip_prefix('"') {
            inner.split_once('"').map(|(m, _)| m)
        } else if let Some(inner) = rest.strip_prefix('`') {
            inner.split_once('`').map(|(m, _)| m)
        } else {
            rest.split_whitespace().next()
        };
        if let Some(m) = raw_mod.and_then(sanitize_marker_value) {
            return Some(format!("[go: {m}]"));
        }
    }
    None
}

fn sniff_pyproject(dir: &Path) -> Option<String> {
    let text = read_prefix(&dir.join("pyproject.toml"), MAX_MANIFEST_BYTES)?;
    let mut section = "";
    let mut project_name: Option<String> = None;
    let mut poetry_name: Option<String> = None;
    for raw_line in text.trim_start_matches('\u{feff}').lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = parse_toml_section(line) {
            section = sec;
            continue;
        }
        if let Some((k, v)) = parse_toml_kv(line)
            && k == "name"
        {
            if section == "project" && project_name.is_none() {
                project_name = parse_toml_string_value(v).and_then(|s| sanitize_marker_value(&s));
                if project_name.is_some() {
                    break;
                }
            } else if section == "tool.poetry" && poetry_name.is_none() {
                poetry_name = parse_toml_string_value(v).and_then(|s| sanitize_marker_value(&s));
            }
        }
    }
    project_name
        .or(poetry_name)
        .map(|name| format!("[py: {name}]"))
}

fn symbol_priority(s: &Symbol) -> u8 {
    if s.is_test {
        3
    } else {
        match s.visibility {
            Visibility::Public => 0,
            Visibility::Unknown => 1,
            Visibility::Private => 2,
        }
    }
}

fn dir_path(dirs: &[Dir], d: usize, root: &Path) -> std::path::PathBuf {
    let mut chain = Vec::new();
    let mut cur = d;
    while cur != 0 {
        chain.push(dirs[cur].name.as_str());
        cur = dirs[cur].parent;
    }
    let mut p = root.to_path_buf();
    for c in chain.iter().rev() {
        p.push(c);
    }
    p
}

fn file_note(e: &Engine, path: &Path, size: u64, symbols: bool) -> String {
    if let Ok(md) = std::fs::symlink_metadata(path)
        && md.file_type().is_symlink()
    {
        return match std::fs::read_link(path) {
            Ok(t) => format!("→ {}", t.display()),
            Err(_) => "→ ?".to_string(),
        };
    }
    if size > crate::source::MAX_PARSE as u64 {
        return human_bytes(size);
    }
    if symbols && let Ok(src) = e.load_text(path) {
        if src.binary {
            return human_bytes(size);
        }
        let mut note = format!("{}L", src.line_count());
        if let Some(o) = e.outline(&src) {
            if let Some(doc) = o.module_doc.as_deref() {
                let clean = squash(doc);
                if !clean.is_empty() {
                    note.push_str(" \"");
                    note.push_str(&clip_chars(&clean, MAX_MODULE_DOC));
                    note.push('"');
                }
            }
            let mut syms: Vec<&Symbol> = o
                .top_level_names()
                .filter(|s| !matches!(s.kind, Kind::Key | Kind::Heading) || o.symbols.len() < 40)
                .collect();
            syms.sort_by_key(|s| symbol_priority(s));
            if !syms.is_empty() {
                let mut list = String::new();
                for (i, s) in syms.iter().enumerate() {
                    let n = s.name.as_str();
                    if i > 0 && list.len() + n.len() > 160 {
                        list.push_str(&format!(", +{}", syms.len() - i));
                        break;
                    }
                    if i > 0 {
                        list.push_str(", ");
                    }
                    list.push_str(n);
                }
                note.push_str(": ");
                note.push_str(&list);
            }
        }
        return note;
    }
    match std::fs::read(path) {
        Ok(data) => {
            if memchr::memchr(0, &data[..data.len().min(8192)]).is_some() {
                human_bytes(size)
            } else {
                let n = memchr::memchr_iter(b'\n', &data).count()
                    + usize::from(!data.is_empty() && !data.ends_with(b"\n"));
                format!("{n}L")
            }
        }
        Err(_) => human_bytes(size),
    }
}

fn render_dir(
    dirs: &[Dir],
    d: usize,
    expanded: &[bool],
    notes: &HashMap<(usize, usize), String>,
    dir_markers: &HashMap<usize, Vec<String>>,
    out: &mut String,
    indent: usize,
) {
    let pad = "  ".repeat(indent);
    let shown_dirs = visible_dirs(dirs, d);
    let hidden_dirs: Vec<usize> = dirs[d]
        .dirs
        .iter()
        .copied()
        .filter(|c| !shown_dirs.contains(c))
        .collect();
    for &cd in &shown_dirs {
        let mut name = dirs[cd].name.clone();
        let mut end = cd;
        while dirs[end].files.is_empty() && dirs[end].dirs.len() == 1 {
            if dir_markers.get(&end).is_some_and(|m| !m.is_empty()) {
                break;
            }
            end = dirs[end].dirs[0];
            name.push('/');
            name.push_str(&dirs[end].name);
        }
        let marker_str = dir_markers
            .get(&end)
            .map(|m| format_markers(m))
            .unwrap_or_default();
        if expanded[end] {
            out.push_str(&format!("{pad}{name}/{marker_str}\n"));
            render_dir(dirs, end, expanded, notes, dir_markers, out, indent + 1);
        } else {
            let mut line = format!(
                "{pad}{name}/{marker_str} ({}, {}",
                plural(dirs[end].total_files, "file"),
                human_bytes(dirs[end].total_bytes)
            );
            if dirs[end].total_files >= 8 {
                let mut names = Vec::new();
                collect_names(dirs, end, &mut names, 5000);
                line.push_str(": ");
                line.push_str(&ext_summary(names.into_iter(), 3));
            }
            line.push_str(")\n");
            out.push_str(&line);
        }
    }
    if !hidden_dirs.is_empty() {
        let nfiles: usize = hidden_dirs.iter().map(|&h| dirs[h].total_files).sum();
        let mut names: Vec<&str> = hidden_dirs
            .iter()
            .take(6)
            .map(|&h| dirs[h].name.as_str())
            .collect();
        if hidden_dirs.len() > 6 {
            names.push("…");
        }
        out.push_str(&format!(
            "{pad}⋯ {} more directories, {} ({})\n",
            thousands(hidden_dirs.len()),
            plural(nfiles, "file"),
            names.join(", ")
        ));
    }
    let files = &dirs[d].files;
    let shown = if files.len() > file_cap(d) + 2 {
        file_cap(d)
    } else {
        files.len()
    };
    for (k, (name, size)) in files.iter().enumerate().take(shown) {
        let note = notes
            .get(&(d, k))
            .cloned()
            .unwrap_or_else(|| human_bytes(*size));
        out.push_str(&format!("{pad}{name} {note}\n"));
    }
    if files.len() > shown {
        let rest = files[shown..].iter().map(|(n, _)| n.as_str());
        out.push_str(&format!(
            "{pad}⋯ {} more ({})\n",
            plural(files.len() - shown, "file"),
            ext_summary(rest, 4)
        ));
    }
}

fn collect_names<'a>(dirs: &'a [Dir], d: usize, out: &mut Vec<&'a str>, cap: usize) {
    for (n, _) in &dirs[d].files {
        if out.len() >= cap {
            return;
        }
        out.push(n);
    }
    for &c in &dirs[d].dirs {
        collect_names(dirs, c, out, cap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "speedread-map-unit-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) {
            let p = self.0.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, content).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn penalty_tiers_prioritize_source_directories() {
        for name in [
            "src", "crates", "pkg", "packages", "lib", "app", "cmd", "internal", "core", "include",
            "Source", "Sources",
        ] {
            assert_eq!(penalty(name), 0, "{name}");
        }
        for name in [
            "test",
            "tests",
            "docs",
            "benches",
            "bench",
            "benchmarks",
            "examples",
            "eval",
            "evals",
            "script",
            "scripts",
            "generated",
            "gen",
            "migrations",
            "migration",
            "dist",
            "build",
            "out",
            "packaging",
            "deploy",
            "tools",
            "EVALS",
            "Scripts",
        ] {
            assert_eq!(penalty(name), 2, "{name}");
        }
        for name in [
            ".git",
            ".venv",
            "venv",
            "vendor",
            "third_party",
            "node_modules",
            "target",
            "__pycache__",
            "coverage",
        ] {
            assert_eq!(penalty(name), 3, "{name}");
        }
    }

    #[test]
    fn clip_chars_handles_ascii_and_unicode() {
        assert_eq!(clip_chars("short", 10), "short");
        assert_eq!(clip_chars("abcdef", 6), "abcdef");
        assert_eq!(clip_chars("abcdefg", 6), "abcde…");
        assert_eq!(clip_chars("alpha beta gamma", 7), "alpha…");
        assert_eq!(clip_chars("αβγδεζη", 4), "αβγ…");
    }

    #[test]
    fn sniff_cargo_package_and_workspace_variants() {
        let lib_bin = TempDir::new("cargo-lib-bin");
        lib_bin.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[[bin]]\nname = \"other\"\n",
        );
        lib_bin.write("src/lib.rs", "");
        lib_bin.write("src/main.rs", "");
        assert_eq!(
            sniff_cargo(&lib_bin.0).as_deref(),
            Some("[rust: demo, lib+bin]")
        );

        let bin_only = TempDir::new("cargo-bin");
        bin_only.write("Cargo.toml", "[package]\nname = 'ripgrep'\n");
        bin_only.write("src/main.rs", "");
        assert_eq!(
            sniff_cargo(&bin_only.0).as_deref(),
            Some("[rust: ripgrep, bin]")
        );

        let ws = TempDir::new("cargo-ws");
        ws.write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\n  \"crates/a\", # first\n  \"crates/b\",\n]\n",
        );
        assert_eq!(
            sniff_cargo(&ws.0).as_deref(),
            Some("[rust workspace, 2 members]")
        );

        let ws_glob = TempDir::new("cargo-ws-glob");
        ws_glob.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
        assert_eq!(sniff_cargo(&ws_glob.0).as_deref(), Some("[rust workspace]"));

        let malformed = TempDir::new("cargo-malformed");
        malformed.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\n  \"crates/a\"\n[package]\nname = \"root\"\n",
        );
        assert_eq!(
            sniff_cargo(&malformed.0).as_deref(),
            Some("[rust workspace: root]")
        );
    }

    #[test]
    fn sniff_package_json_ignores_nested_name_and_handles_truncation() {
        let pkg = TempDir::new("pkg-nested");
        pkg.write(
            "package.json",
            "{\n  \"author\": {\"name\": \"Wrong\"},\n  \"scripts\": {\"x\": \"echo \\\"}\\\"\"},\n  \"name\": \"@acme/web\"\n}\n",
        );
        assert_eq!(
            sniff_package_json(&pkg.0).as_deref(),
            Some("[ts/js: @acme/web]")
        );

        let ws = TempDir::new("pkg-ws");
        ws.write(
            "package.json",
            "{\n  \"name\": \"monorepo\",\n  \"workspaces\": {\"packages\": [\"packages/*\"]}\n}\n",
        );
        assert_eq!(
            sniff_package_json(&ws.0).as_deref(),
            Some("[node workspace: monorepo]")
        );

        let huge = TempDir::new("pkg-huge");
        let mut big = String::from("{\n  \"name\": \"big-pkg\",\n  \"description\": \"");
        big.push_str(&"x".repeat(MAX_MANIFEST_BYTES + 4096));
        big.push_str("\"\n}\n");
        huge.write("package.json", &big);
        assert_eq!(
            sniff_package_json(&huge.0).as_deref(),
            Some("[ts/js: big-pkg]")
        );

        let bad_escape = TempDir::new("pkg-bad-utf8-escape");
        bad_escape.write("package.json", "{\"name\":\"\\é\"}");
        assert_eq!(sniff_package_json(&bad_escape.0), None);

        let surrogate = TempDir::new("pkg-surrogate");
        surrogate.write("package.json", "{\"name\":\"rocket-\\uD83D\\uDE80\"}");
        assert_eq!(
            sniff_package_json(&surrogate.0).as_deref(),
            Some("[ts/js: rocket-🚀]")
        );
    }

    #[test]
    fn sniff_go_mod_pyproject_and_sanitize() {
        let gomod = TempDir::new("go-mod");
        gomod.write(
            "go.mod",
            "// comment\nmodule github.com/acme/service // inline\n\ngo 1.22\n",
        );
        assert_eq!(
            sniff_go_mod(&gomod.0).as_deref(),
            Some("[go: github.com/acme/service]")
        );

        let py = TempDir::new("pyproject");
        py.write(
            "pyproject.toml",
            "[build-system]\nrequires = [\"hatchling\"]\n\n[[project.authors]]\nname = \"NotThis\"\n\n[project]\nname = \"my-service\"\n",
        );
        assert_eq!(sniff_pyproject(&py.0).as_deref(), Some("[py: my-service]"));

        let poetry = TempDir::new("pyproject-poetry");
        poetry.write(
            "pyproject.toml",
            "[tool.poetry]\nname = \"poetry-app\"\nversion = \"0.1.0\"\n",
        );
        assert_eq!(
            sniff_pyproject(&poetry.0).as_deref(),
            Some("[py: poetry-app]")
        );

        assert_eq!(
            sanitize_marker_value("  foo]bar\x07\x1bbaz\nqux  ").as_deref(),
            Some("foobarbaz qux")
        );
        assert_eq!(sanitize_marker_value("]]\x07\x1b   "), None);
    }

    #[test]
    fn sniff_worktree_verifies_reciprocal_pointers_and_rejects_submodules() {
        let base = TempDir::new("wt");
        let gitdir_branch = base.0.join("git/worktrees/feat");
        let wt_branch = base.0.join("wt-branch");
        std::fs::create_dir_all(&gitdir_branch).unwrap();
        std::fs::create_dir_all(&wt_branch).unwrap();
        std::fs::write(
            wt_branch.join(".git"),
            format!("gitdir: {}\n", gitdir_branch.display()),
        )
        .unwrap();
        std::fs::write(gitdir_branch.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            gitdir_branch.join("gitdir"),
            format!("{}\n", wt_branch.join(".git").display()),
        )
        .unwrap();
        std::fs::write(gitdir_branch.join("HEAD"), "ref: refs/heads/feat/map-v2\n").unwrap();
        assert_eq!(
            sniff_worktree(&wt_branch).as_deref(),
            Some("[worktree: feat/map-v2]")
        );

        let gitdir_sha = base.0.join("git/worktrees/detached");
        let wt_sha = base.0.join("wt-sha");
        std::fs::create_dir_all(&gitdir_sha).unwrap();
        std::fs::create_dir_all(&wt_sha).unwrap();
        std::fs::write(wt_sha.join(".git"), "gitdir: ../git/worktrees/detached\n").unwrap();
        std::fs::write(gitdir_sha.join("commondir"), "../..\n").unwrap();
        std::fs::write(gitdir_sha.join("gitdir"), "../../../wt-sha/.git\n").unwrap();
        std::fs::write(
            gitdir_sha.join("HEAD"),
            "abcdef1234567890abcdef1234567890abcdef12\n",
        )
        .unwrap();
        assert_eq!(
            sniff_worktree(&wt_sha).as_deref(),
            Some("[worktree: abcdef1]")
        );

        let other_repo_git = base.0.join("other-repo/.git");
        std::fs::create_dir_all(&other_repo_git).unwrap();
        std::fs::write(other_repo_git.join("HEAD"), "ref: refs/heads/secret\n").unwrap();
        let crafted = base.0.join("crafted");
        std::fs::create_dir_all(&crafted).unwrap();
        std::fs::write(
            crafted.join(".git"),
            format!("gitdir: {}\n", other_repo_git.display()),
        )
        .unwrap();
        assert_eq!(sniff_worktree(&crafted), None);

        let wrong_back = base.0.join("wrong-back");
        std::fs::create_dir_all(&wrong_back).unwrap();
        std::fs::write(
            wrong_back.join(".git"),
            format!("gitdir: {}\n", gitdir_branch.display()),
        )
        .unwrap();
        assert_eq!(sniff_worktree(&wrong_back), None);

        let submod_gitdir = base.0.join(".git/modules/sub");
        std::fs::create_dir_all(&submod_gitdir).unwrap();
        std::fs::write(submod_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let submod = base.0.join("sub");
        std::fs::create_dir_all(&submod).unwrap();
        std::fs::write(submod.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        assert_eq!(sniff_worktree(&submod), None);

        let normal_repo = base.0.join("normal");
        std::fs::create_dir_all(normal_repo.join(".git")).unwrap();
        assert_eq!(sniff_worktree(&normal_repo), None);

        let broken = base.0.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(".git"), "gitdir: /nonexistent/path/xyz\n").unwrap();
        assert_eq!(sniff_worktree(&broken), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_manifests_are_ignored() {
        use std::os::unix::fs::symlink;

        let outside = TempDir::new("outside-secret");
        outside.write("Cargo.toml", "[package]\nname = \"leaked-crate\"\n");
        outside.write("package.json", "{\"name\":\"leaked-pkg\"}\n");
        outside.write("go.mod", "module leaked.example/mod\n");
        outside.write("pyproject.toml", "[project]\nname = \"leaked-py\"\n");
        outside.write("pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");

        let ws = TempDir::new("symlink-ws");
        symlink(outside.0.join("Cargo.toml"), ws.0.join("Cargo.toml")).unwrap();
        symlink(outside.0.join("package.json"), ws.0.join("package.json")).unwrap();
        symlink(outside.0.join("go.mod"), ws.0.join("go.mod")).unwrap();
        symlink(
            outside.0.join("pyproject.toml"),
            ws.0.join("pyproject.toml"),
        )
        .unwrap();
        symlink(
            outside.0.join("pnpm-workspace.yaml"),
            ws.0.join("pnpm-workspace.yaml"),
        )
        .unwrap();

        assert!(sniff_dir_markers(&ws.0).is_empty());
    }

    #[test]
    fn sniff_pnpm_workspace_variants_and_facade_stems() {
        let glob_ws = TempDir::new("pnpm-glob");
        glob_ws.write(
            "pnpm-workspace.yaml",
            "# workspace\npackages:\n  - 'packages/*'\n  - '!**/test/**'\ncatalog:\n  react: ^19\n",
        );
        assert_eq!(
            sniff_pnpm_workspace(&glob_ws.0).as_deref(),
            Some("[pnpm workspace]")
        );

        let concrete = TempDir::new("pnpm-concrete");
        concrete.write(
            "pnpm-workspace.yaml",
            "packages:\n  - packages/core\n  - packages/cli\n",
        );
        assert_eq!(
            sniff_pnpm_workspace(&concrete.0).as_deref(),
            Some("[pnpm workspace, 2 packages]")
        );

        let flow = TempDir::new("pnpm-flow");
        flow.write("pnpm-workspace.yaml", "packages: ['apps/*', 'libs/*']\n");
        assert_eq!(
            sniff_pnpm_workspace(&flow.0).as_deref(),
            Some("[pnpm workspace]")
        );

        let empty = TempDir::new("pnpm-empty");
        empty.write("pnpm-workspace.yaml", "packages: []\n");
        assert_eq!(sniff_pnpm_workspace(&empty.0), None);

        for name in [
            "lib.rs",
            "mod.rs",
            "index.ts",
            "index.d.ts",
            "main.go",
            "__init__.py",
            "init.lua",
        ] {
            assert!(is_facade_file(name), "{name}");
        }
        for name in [
            "index.test.ts",
            "lib.spec.ts",
            "main_test.go",
            "a01.rs",
            ".index",
        ] {
            assert!(!is_facade_file(name), "{name}");
        }
    }
}
