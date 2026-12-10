use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use speedread::engine::{Config, Engine};
use speedread::lang::LangId;
use speedread::outline::parse_outline;
use speedread::read::{Mode, ReadRequest, read};
use speedread::source::line_starts;
use speedread::workspace::Workspace;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "speedread-phase4-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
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

fn engine_for(dir: &Path) -> Engine {
    Engine::new(
        Workspace::new(vec![dir.to_path_buf()], false, false).unwrap(),
        Config::default(),
    )
}

fn run_read(e: &Engine, target: &str, mode: Mode, budget: Option<usize>) -> String {
    read(
        e,
        &ReadRequest {
            targets: vec![target.to_string()],
            mode,
            budget,
            numbers: true,
        },
    )
}

fn extract_etag(out: &str) -> String {
    let first = out.lines().next().expect("header line");
    let at = first.find('@').expect("etag marker");
    first[at + 1..at + 17].to_string()
}

#[test]
fn toml_complex_schema_outline_and_exact_section_reads() {
    let dir = TempDir::new("toml");
    let toml = r#"schema_version = 2
enabled = true

[build-system]
requires = ["hatchling>=1.24", "editables"]
build-backend = "hatchling.build"

[project]
name = "acme-core"
version = "1.4.0"
description = "A much longer project description exceeding twenty four characters"
dependencies = [
  "httpx>=0.27",
  "pydantic>=2.0",
  "structlog>=24",
]

[dependencies]
serde = { version = "1.0", features = ["derive", "rc"] }
tokio = { version = "1.40", features = ["full"], optional = true, default-features = false, package = "tokio" }

[tool.ruff.lint.isort]
force-single-line = true
known-first-party = ["acme"]

[[bin]]
name = "acme-cli"
path = "src/main.rs"

[[bin]]
name = "acme-worker"
path = "src/worker.rs"

[metrics]
ratio = 0.75
created = 2026-11-18T10:00:00Z
samples = [{ name = "p50", ms = 12 }, { name = "p99", ms = 88 }]
"#;
    std::fs::write(dir.path().join("pyproject.toml"), toml).unwrap();
    let e = engine_for(dir.path());

    let out = run_read(&e, "pyproject.toml", Mode::Outline, Some(2800));
    assert!(out.contains("schema_version: int = 2"), "{out}");
    assert!(out.contains("enabled: bool = true"), "{out}");
    assert!(out.contains("[build-system]  table(2 keys)"), "{out}");
    assert!(out.contains("requires: array[2]"), "{out}");
    assert!(
        out.contains("build-backend: str = \"hatchling.build\""),
        "{out}"
    );
    assert!(out.contains("[project]  table(4 keys)"), "{out}");
    assert!(out.contains("description: str[66]"), "{out}");
    assert!(out.contains("dependencies: array[3]"), "{out}");
    assert!(out.contains("[dependencies]  table(2 keys)"), "{out}");
    assert!(out.contains("serde: {version, features}"), "{out}");
    assert!(
        out.contains("tokio: {version, features, optional, default-features, ...}"),
        "{out}"
    );
    assert!(
        out.contains("[tool.ruff.lint.isort]  table(2 keys)"),
        "{out}"
    );
    assert!(out.contains("force-single-line: bool = true"), "{out}");
    assert!(out.contains("[[bin]]  table(2 keys)"), "{out}");
    assert!(out.contains("ratio: float = 0.75"), "{out}");
    assert!(
        out.contains("created: datetime = 2026-11-18T10:00:00Z"),
        "{out}"
    );
    assert!(out.contains("samples: array[2] of {name, ms}"), "{out}");

    let sec = run_read(
        &e,
        "pyproject.toml#tool.ruff.lint.isort",
        Mode::Auto,
        Some(2800),
    );
    assert!(sec.contains("[tool.ruff.lint.isort]\n"), "{sec}");
    assert!(sec.contains("force-single-line = true\n"), "{sec}");
    assert!(sec.contains("known-first-party = [\"acme\"]\n"), "{sec}");

    let key = run_read(
        &e,
        "pyproject.toml#tool.ruff.lint.isort.force-single-line",
        Mode::Auto,
        Some(2800),
    );
    assert!(key.contains("force-single-line = true\n"), "{key}");
    assert!(!key.contains("known-first-party"), "{key}");

    let deps = run_read(&e, "pyproject.toml#dependencies", Mode::Auto, Some(2800));
    assert!(deps.contains("[dependencies]\n"), "{deps}");
    assert!(
        deps.contains("serde = { version = \"1.0\", features = [\"derive\", \"rc\"] }\n"),
        "{deps}"
    );
}

#[test]
fn toml_over_budget_skeleton_degrades_to_rich_schema_and_huge_table_stays_bounded() {
    let dir = TempDir::new("toml-big");
    let mut big = String::from("[huge]\n");
    for i in 0..10_000 {
        let _ = writeln!(big, "key_{i} = {i}");
    }
    big.push_str("\n[tail]\nactive = true\n");
    std::fs::write(dir.path().join("big.toml"), &big).unwrap();

    let ls = line_starts(big.as_bytes());
    let o = parse_outline(LangId::Toml, big.as_bytes(), &ls).unwrap();
    assert!(o.symbols.len() <= 200);
    assert_eq!(
        o.symbols[0].value_shape.as_deref(),
        Some("table(10000 keys)")
    );
    assert!(!o.find("tail").is_empty());
    assert!(!o.find("tail.active").is_empty());

    let e = engine_for(dir.path());
    let sk = run_read(&e, "big.toml", Mode::Skeleton, Some(250));
    assert!(sk.contains("[huge]"), "{sk}");
    assert!(sk.contains("[tail]"), "{sk}");
    assert!(
        e.estimate(sk.as_bytes()) <= 270,
        "tokens={}",
        e.estimate(sk.as_bytes())
    );

    let mut many_sections = String::new();
    for s in 0..10 {
        let _ = writeln!(
            many_sections,
            "[service.mod_{s}]\nendpoint = \"https://svc-{s}.prod.cluster.internal.example.com/api/v1/healthcheck/status?region=us-east-1\"\nenabled = true\n"
        );
    }
    std::fs::write(dir.path().join("services.toml"), &many_sections).unwrap();
    let over = run_read(&e, "services.toml", Mode::Skeleton, Some(400));
    assert!(over.contains("[outline]"), "{over}");
    assert!(over.contains("[service.mod_0]  table(2 keys)"), "{over}");
    assert!(over.contains("[service.mod_9]  table(2 keys)"), "{over}");
}

#[test]
fn json_schema_outline_and_exact_key_reads() {
    let dir = TempDir::new("json-schema");
    let json = r#"{
  "name": "service",
  "retries": 3,
  "active": true,
  "fallback": null,
  "scripts": {
    "build": "tsc -p .",
    "test": "vitest"
  },
  "events": [
    {"id": 1, "ts": "2026-11-18T00:00:00Z", "level": "info", "msg": "boot", "host": "n1"},
    {"id": 2, "ts": "2026-11-18T00:00:01Z", "level": "error", "msg": "fail", "host": "n1"}
  ],
  "tags": ["prod", "edge"]
}
"#;
    std::fs::write(dir.path().join("config.json"), json).unwrap();
    let e = engine_for(dir.path());

    let out = run_read(&e, "config.json", Mode::Outline, Some(2800));
    assert!(out.contains("\"name\": str"), "{out}");
    assert!(out.contains("\"retries\": num"), "{out}");
    assert!(out.contains("\"active\": bool"), "{out}");
    assert!(out.contains("\"fallback\": null"), "{out}");
    assert!(out.contains("\"scripts\": obj(2 keys)"), "{out}");
    assert!(
        out.contains("\"events\": array[2] of {id, ts, level, msg, ...}"),
        "{out}"
    );
    assert!(out.contains("\"tags\": array[2]"), "{out}");

    let scripts = run_read(&e, "config.json#scripts", Mode::Auto, Some(2800));
    assert!(scripts.contains("\"build\": \"tsc -p .\","), "{scripts}");
    assert!(scripts.contains("\"test\": \"vitest\""), "{scripts}");

    let top_arr = "[{\"id\": 1, \"ok\": true}, {\"id\": 2, \"ok\": false}]\n";
    std::fs::write(dir.path().join("items.json"), top_arr).unwrap();
    let arr_out = run_read(&e, "items.json", Mode::Outline, Some(2800));
    assert!(arr_out.contains("array[2] of {id, ok}"), "{arr_out}");
}

#[test]
fn yaml_schema_outline_and_exact_key_reads() {
    let dir = TempDir::new("yaml-schema");
    let yaml = r#"name: deploy
timeout: 30
ratio: 0.25
dry_run: false
extra: null
regions: [us-east-1, eu-west-1]
labels: {env: prod, team: core}
steps:
  - checkout
  - build
  - publish
jobs:
  deploy:
    runs-on: ubuntu-latest
    script: |
      echo "line 1"
      echo "line 2"
"#;
    std::fs::write(dir.path().join("deploy.yml"), yaml).unwrap();
    let e = engine_for(dir.path());

    let out = run_read(&e, "deploy.yml", Mode::Outline, Some(2800));
    assert!(out.contains("name: str = deploy"), "{out}");
    assert!(out.contains("timeout: int = 30"), "{out}");
    assert!(out.contains("ratio: float = 0.25"), "{out}");
    assert!(out.contains("dry_run: bool = false"), "{out}");
    assert!(out.contains("extra: null"), "{out}");
    assert!(out.contains("regions: list[2]"), "{out}");
    assert!(out.contains("labels: map(2 keys)"), "{out}");
    assert!(out.contains("steps: list[3]"), "{out}");
    assert!(out.contains("jobs: map(1 key)"), "{out}");
    assert!(out.contains("deploy: map(2 keys)"), "{out}");

    let job = run_read(&e, "deploy.yml#jobs.deploy", Mode::Auto, Some(2800));
    assert!(job.contains("runs-on: ubuntu-latest"), "{job}");
    assert!(job.contains("echo \"line 2\""), "{job}");
}

#[test]
fn oversized_log_auto_collapse_surfaces_buried_errors_and_preserves_boundaries() {
    let dir = TempDir::new("log-collapse");
    let mut log = String::new();
    for i in 1..=2600 {
        match i {
            1487 => {
                let _ = writeln!(
                    log,
                    "2026-11-18T10:24:47Z ERROR database connection refused shard=primary"
                );
            }
            1488 => {
                let _ = writeln!(log, "    at com.acme.DbPool.acquire(DbPool.java:142)");
            }
            2105 => {
                let _ = writeln!(
                    log,
                    "2026-11-18T10:35:05Z PANIC worker thread died: index out of bounds"
                );
            }
            2106 => {
                let _ = writeln!(log, "  ---> src/worker.rs:88:13");
            }
            _ => {
                let _ = writeln!(
                    log,
                    "2026-11-18T10:00:00Z INFO processed request seq={i} status=200 latency_ms=4"
                );
            }
        }
    }
    std::fs::write(dir.path().join("app.log"), &log).unwrap();
    let e = engine_for(dir.path());

    let auto_out = run_read(&e, "app.log", Mode::Auto, Some(2800));
    assert!(auto_out.contains("[collapsed]"), "{auto_out}");
    assert!(
        auto_out.contains("1\t2026-11-18T10:00:00Z INFO processed request seq=1"),
        "{auto_out}"
    );
    assert!(
        auto_out.contains("2600\t2026-11-18T10:00:00Z INFO processed request seq=2600"),
        "{auto_out}"
    );
    assert!(
        auto_out
            .contains("1487\t2026-11-18T10:24:47Z ERROR database connection refused shard=primary"),
        "{auto_out}"
    );
    assert!(
        auto_out.contains("1488\t    at com.acme.DbPool.acquire(DbPool.java:142)"),
        "{auto_out}"
    );
    assert!(
        auto_out
            .contains("2105\t2026-11-18T10:35:05Z PANIC worker thread died: index out of bounds"),
        "{auto_out}"
    );
    assert!(
        auto_out.contains("2106\t  ---> src/worker.rs:88:13"),
        "{auto_out}"
    );
    assert!(
        auto_out.contains("lines elided (read app.log:"),
        "{auto_out}"
    );
    assert!(
        e.estimate(auto_out.as_bytes()) <= 2800 + 2800 / 20,
        "tokens={}",
        e.estimate(auto_out.as_bytes())
    );

    let full_out = run_read(&e, "app.log", Mode::Full, Some(2800));
    assert!(!full_out.contains("[collapsed]"), "{full_out}");
    assert!(
        !full_out.contains("lines elided (read app.log:"),
        "{full_out}"
    );
    assert!(
        full_out.contains("1\t2026-11-18T10:00:00Z INFO processed request seq=1"),
        "{full_out}"
    );
    assert!(
        full_out.contains("15\t2026-11-18T10:00:00Z INFO processed request seq=15"),
        "{full_out}"
    );

    let range_out = run_read(&e, "app.log:1485-1490", Mode::Auto, Some(2800));
    assert!(!range_out.contains("[collapsed]"), "{range_out}");
    assert!(!range_out.contains("elided"), "{range_out}");
    for ln in 1485..=1490 {
        assert!(range_out.contains(&format!("{ln}\t")), "{range_out}");
    }

    let etag = extract_etag(&auto_out);
    let mut appended = log.clone();
    appended.push_str("2026-11-18T10:40:00Z INFO graceful shutdown complete\n");
    std::fs::write(dir.path().join("app.log"), &appended).unwrap();
    let since_out = run_read(&e, &format!("app.log@{etag}"), Mode::Auto, Some(2800));
    assert!(!since_out.contains("[collapsed]"), "{since_out}");
    assert!(since_out.contains("+1 line appended"), "{since_out}");
    assert!(
        since_out.contains("2601\t2026-11-18T10:40:00Z INFO graceful shutdown complete"),
        "{since_out}"
    );
}

#[test]
fn log_collapse_prioritizes_distinct_errors_under_error_flood() {
    let dir = TempDir::new("log-flood");
    let mut log = String::new();
    for i in 1..=2000 {
        if i <= 10 || i > 1990 {
            let _ = writeln!(log, "2026-11-18T10:00:00Z INFO steady state line={i}");
        } else if i == 1500 {
            let _ = writeln!(
                log,
                "2026-11-18T10:15:00Z PANIC unique kernel fault code=0xdead"
            );
        } else {
            let _ = writeln!(
                log,
                "2026-11-18T10:05:00Z ERROR repeated timeout talking to upstream req={i}"
            );
        }
    }
    std::fs::write(dir.path().join("flood.log"), &log).unwrap();
    let e = engine_for(dir.path());

    let out = run_read(&e, "flood.log", Mode::Auto, Some(1200));
    assert!(out.contains("[collapsed]"), "{out}");
    assert!(
        out.contains("1500\t2026-11-18T10:15:00Z PANIC unique kernel fault code=0xdead"),
        "{out}"
    );
    assert!(
        out.contains("more error lines elided to fit budget"),
        "{out}"
    );
    assert!(
        e.estimate(out.as_bytes()) <= 1200 + 1200 / 20,
        "tokens={}",
        e.estimate(out.as_bytes())
    );
}

#[test]
fn plain_prose_txt_does_not_collapse_while_timestamped_txt_does() {
    let dir = TempDir::new("txt-detect");
    let mut prose = String::new();
    for i in 1..=1500 {
        let _ = writeln!(
            prose,
            "Chapter sentence number {i} describing ordinary prose without timestamps or levels."
        );
    }
    std::fs::write(dir.path().join("notes.txt"), &prose).unwrap();

    let mut plain_log = String::new();
    for i in 1..=1500 {
        if i == 777 {
            let _ = writeln!(plain_log, "2026-11-18 12:00:00 ERROR disk quota exceeded");
        } else {
            let _ = writeln!(plain_log, "2026-11-18 12:00:00 INFO tick number={i}");
        }
    }
    std::fs::write(dir.path().join("output.txt"), &plain_log).unwrap();
    let e = engine_for(dir.path());

    let prose_out = run_read(&e, "notes.txt", Mode::Auto, Some(1200));
    assert!(!prose_out.contains("[collapsed]"), "{prose_out}");

    let log_out = run_read(&e, "output.txt", Mode::Auto, Some(1200));
    assert!(log_out.contains("[collapsed]"), "{log_out}");
    assert!(
        log_out.contains("777\t2026-11-18 12:00:00 ERROR disk quota exceeded"),
        "{log_out}"
    );
}

#[test]
fn oversized_json_array_auto_collapse_surfaces_buried_errors_and_respects_boundaries() {
    let dir = TempDir::new("json-collapse");
    let mut j = String::from("{\n  \"service\": \"billing\",\n  \"events\": [\n");
    for i in 1..=1400 {
        let comma = if i < 1400 { "," } else { "" };
        match i {
            742 => {
                let _ = writeln!(
                    j,
                    "    {{\"id\": {i}, \"ts\": \"2026-11-18T00:12:22Z\", \"level\": \"error\", \"status\": \"ok\", \"msg\": \"charge declined\"}}{comma}"
                );
            }
            1190 => {
                let _ = writeln!(
                    j,
                    "    {{\"id\": {i}, \"ts\": \"2026-11-18T00:19:50Z\", \"level\": \"info\", \"status\": \"failed\", \"msg\": \"webhook delivery\"}}{comma}"
                );
            }
            _ => {
                let _ = writeln!(
                    j,
                    "    {{\"id\": {i}, \"ts\": \"2026-11-18T00:00:00Z\", \"level\": \"info\", \"status\": \"ok\", \"error\": null, \"failed\": false}}{comma}"
                );
            }
        }
    }
    j.push_str("  ]\n}\n");
    std::fs::write(dir.path().join("events.json"), &j).unwrap();
    let e = engine_for(dir.path());

    let auto_out = run_read(&e, "events.json", Mode::Auto, Some(2800));
    assert!(auto_out.contains("[collapsed]"), "{auto_out}");
    assert!(
        auto_out.contains("2\t  \"service\": \"billing\","),
        "{auto_out}"
    );
    assert!(auto_out.contains("4\t    {\"id\": 1,"), "{auto_out}");
    assert!(auto_out.contains("5\t    {\"id\": 2,"), "{auto_out}");
    assert!(auto_out.contains("6\t    {\"id\": 3,"), "{auto_out}");
    assert!(
        auto_out.contains("745\t    {\"id\": 742, \"ts\": \"2026-11-18T00:12:22Z\", \"level\": \"error\", \"status\": \"ok\", \"msg\": \"charge declined\"},"),
        "{auto_out}"
    );
    assert!(
        auto_out.contains("1193\t    {\"id\": 1190, \"ts\": \"2026-11-18T00:19:50Z\", \"level\": \"info\", \"status\": \"failed\", \"msg\": \"webhook delivery\"},"),
        "{auto_out}"
    );
    assert!(auto_out.contains("1402\t    {\"id\": 1399,"), "{auto_out}");
    assert!(auto_out.contains("1403\t    {\"id\": 1400,"), "{auto_out}");
    assert!(
        auto_out
            .contains("⋯ 738 items elided (lines 7-744; read events.json:7-744 for full range)"),
        "{auto_out}"
    );
    assert!(
        auto_out.contains(
            "⋯ 447 items elided (lines 746-1192; read events.json:746-1192 for full range)"
        ),
        "{auto_out}"
    );
    assert!(
        auto_out.contains(
            "⋯ 208 items elided (lines 1194-1401; read events.json:1194-1401 for full range)"
        ),
        "{auto_out}"
    );
    assert!(
        e.estimate(auto_out.as_bytes()) <= 2800 + 2800 / 20,
        "tokens={}",
        e.estimate(auto_out.as_bytes())
    );

    let outline_out = run_read(&e, "events.json", Mode::Outline, Some(2800));
    assert!(outline_out.contains("[outline]"), "{outline_out}");
    assert!(
        outline_out.contains("\"events\": array[1400] of {id, ts, level, status, ...}"),
        "{outline_out}"
    );

    let full_out = run_read(&e, "events.json", Mode::Full, Some(2800));
    assert!(!full_out.contains("[collapsed]"), "{full_out}");
    assert!(!full_out.contains("items elided"), "{full_out}");
    assert!(full_out.contains("4\t    {\"id\": 1,"), "{full_out}");
    assert!(full_out.contains("10\t    {\"id\": 7,"), "{full_out}");

    let range_out = run_read(&e, "events.json:744-746", Mode::Auto, Some(2800));
    assert!(!range_out.contains("[collapsed]"), "{range_out}");
    assert!(range_out.contains("745\t    {\"id\": 742,"), "{range_out}");

    let key_out = run_read(&e, "events.json#service", Mode::Auto, Some(2800));
    assert!(!key_out.contains("[collapsed]"), "{key_out}");
    assert!(
        key_out.contains("2\t  \"service\": \"billing\","),
        "{key_out}"
    );

    let tiny_out = run_read(&e, "events.json", Mode::Auto, Some(200));
    assert!(
        e.estimate(tiny_out.as_bytes()) <= 200 + 200 / 20,
        "tiny tokens={}\n{tiny_out}",
        e.estimate(tiny_out.as_bytes())
    );
}

#[test]
fn json_array_with_error_flood_and_many_enclosing_keys_respects_budget() {
    let dir = TempDir::new("json-flood");

    let mut flood = String::from("{\n  \"events\": [\n");
    for i in 1..=800 {
        let comma = if i < 800 { "," } else { "" };
        if i == 555 {
            let _ = writeln!(
                flood,
                "    {{\"id\": {i}, \"level\": \"panic\", \"msg\": \"unique kernel panic\"}}{comma}"
            );
        } else {
            let _ = writeln!(
                flood,
                "    {{\"id\": {i}, \"level\": \"error\", \"msg\": \"repeated timeout on node {i}\"}}{comma}"
            );
        }
    }
    flood.push_str("  ]\n}\n");
    std::fs::write(dir.path().join("flood.json"), &flood).unwrap();

    let mut many_meta = String::from("{\n");
    for k in 0..80 {
        let _ = writeln!(many_meta, "  \"meta_{k}\": \"value_{k}\",");
    }
    many_meta.push_str("  \"events\": [\n");
    for i in 1..=200 {
        let comma = if i < 200 { "," } else { "" };
        let _ = writeln!(many_meta, "    {{\"id\": {i}, \"status\": \"ok\"}}{comma}");
    }
    many_meta.push_str("  ]\n}\n");
    std::fs::write(dir.path().join("heavy.json"), &many_meta).unwrap();

    let e = engine_for(dir.path());
    let flood_out = run_read(&e, "flood.json", Mode::Auto, Some(1000));
    assert!(flood_out.contains("[collapsed]"), "{flood_out}");
    assert!(
        flood_out.contains("\"msg\": \"unique kernel panic\""),
        "{flood_out}"
    );
    assert!(
        flood_out.contains("more matching items elided to fit budget"),
        "{flood_out}"
    );
    assert!(
        e.estimate(flood_out.as_bytes()) <= 1000 + 1000 / 20,
        "tokens={}",
        e.estimate(flood_out.as_bytes())
    );

    let heavy_out = run_read(&e, "heavy.json", Mode::Auto, Some(200));
    assert!(
        e.estimate(heavy_out.as_bytes()) <= 200 + 200 / 20,
        "heavy tokens={}\n{heavy_out}",
        e.estimate(heavy_out.as_bytes())
    );
}

#[test]
fn top_level_and_compact_json_arrays_collapse_cleanly() {
    let dir = TempDir::new("json-compact");

    let mut top = String::from("[\n");
    for i in 1..=600 {
        let comma = if i < 600 { "," } else { "" };
        if i == 333 {
            let _ = writeln!(
                top,
                "  {{\"id\": {i}, \"reason\": \"request rejected\"}}{comma}"
            );
        } else {
            let _ = writeln!(top, "  {{\"id\": {i}, \"status\": \"ok\"}}{comma}");
        }
    }
    top.push_str("]\n");
    std::fs::write(dir.path().join("top.json"), &top).unwrap();

    let mut compact = String::from("{\"events\":[");
    for i in 1..=600 {
        if i > 1 {
            compact.push(',');
        }
        if i == 400 {
            let _ = write!(compact, "{{\"id\":{i},\"status\":\"timeout\"}}");
        } else {
            let _ = write!(compact, "{{\"id\":{i},\"status\":\"ok\"}}");
        }
    }
    compact.push_str("]}\n");
    std::fs::write(dir.path().join("compact.json"), &compact).unwrap();

    let e = engine_for(dir.path());
    let top_out = run_read(&e, "top.json", Mode::Auto, Some(1200));
    assert!(top_out.contains("[collapsed]"), "{top_out}");
    assert!(
        top_out.contains("334\t  {\"id\": 333, \"reason\": \"request rejected\"},"),
        "{top_out}"
    );
    assert!(top_out.contains("items elided"), "{top_out}");

    let compact_out = run_read(&e, "compact.json", Mode::Auto, Some(1200));
    assert!(compact_out.contains("[collapsed]"), "{compact_out}");
    assert!(
        compact_out.contains("{\"id\":400,\"status\":\"timeout\"}"),
        "{compact_out}"
    );
    assert!(compact_out.contains("items elided"), "{compact_out}");
    assert!(
        e.estimate(compact_out.as_bytes()) <= 1200 + 1200 / 20,
        "tokens={}",
        e.estimate(compact_out.as_bytes())
    );
}

#[test]
fn multiline_json_array_elements_and_non_array_large_json() {
    let dir = TempDir::new("json-multi");

    let mut multi = String::from("{\n  \"records\": [\n");
    for i in 1..=120 {
        let comma = if i < 120 { "," } else { "" };
        if i == 77 {
            let _ = write!(
                multi,
                "    {{\n      \"id\": {i},\n      \"status\": \"denied\",\n      \"detail\": \"expired token\"\n    }}{comma}\n"
            );
        } else {
            let _ = write!(
                multi,
                "    {{\n      \"id\": {i},\n      \"status\": \"ok\",\n      \"detail\": \"normal event\"\n    }}{comma}\n"
            );
        }
    }
    multi.push_str("  ]\n}\n");
    std::fs::write(dir.path().join("multi.json"), &multi).unwrap();

    let mut obj_only = String::from("{\n");
    for k in 0..120 {
        let comma = if k + 1 < 120 { "," } else { "" };
        let _ = writeln!(
            obj_only,
            "  \"section_{k}\": {{\"host\": \"h{k}.example.com\", \"port\": {}, \"tls\": true}}{comma}",
            9000 + k
        );
    }
    obj_only.push_str("}\n");
    std::fs::write(dir.path().join("config_map.json"), &obj_only).unwrap();

    let e = engine_for(dir.path());
    let multi_out = run_read(&e, "multi.json", Mode::Auto, Some(1000));
    assert!(multi_out.contains("[collapsed]"), "{multi_out}");
    assert!(multi_out.contains("\"id\": 77,"), "{multi_out}");
    assert!(multi_out.contains("\"status\": \"denied\","), "{multi_out}");
    assert!(
        multi_out.contains("\"detail\": \"expired token\""),
        "{multi_out}"
    );
    assert!(multi_out.contains("items elided (lines "), "{multi_out}");
    assert!(
        e.estimate(multi_out.as_bytes()) <= 1000 + 1000 / 20,
        "tokens={}",
        e.estimate(multi_out.as_bytes())
    );

    let map_out = run_read(&e, "config_map.json", Mode::Auto, Some(600));
    assert!(!map_out.contains("[collapsed]"), "{map_out}");
    assert!(map_out.contains("[outline]"), "{map_out}");
    assert!(map_out.contains("\"section_0\": obj(3 keys)"), "{map_out}");
}

#[test]
fn batch_read_collapses_log_so_sibling_code_file_stays_full() {
    let dir = TempDir::new("batch-log");
    let mut log = String::new();
    for i in 1..=1200 {
        if i == 600 {
            let _ = writeln!(log, "2026-11-18T08:00:00Z ERROR socket closed unexpectedly");
        } else {
            let _ = writeln!(log, "2026-11-18T08:00:00Z INFO heartbeat seq={i}");
        }
    }
    std::fs::write(dir.path().join("run.log"), &log).unwrap();
    std::fs::write(
        dir.path().join("lib.rs"),
        "pub fn greet(name: &str) -> String {\n    format!(\"hello {name}\")\n}\n",
    )
    .unwrap();
    let e = engine_for(dir.path());
    let out = read(
        &e,
        &ReadRequest {
            targets: vec!["run.log".into(), "lib.rs".into()],
            mode: Mode::Auto,
            budget: Some(1500),
            numbers: true,
        },
    );
    assert!(out.contains("[collapsed]"), "{out}");
    assert!(
        out.contains("600\t2026-11-18T08:00:00Z ERROR socket closed unexpectedly"),
        "{out}"
    );
    assert!(out.contains("2\t    format!(\"hello {name}\")"), "{out}");
    assert!(
        e.estimate(out.as_bytes()) <= 1500 + 1500 / 20,
        "tokens={}",
        e.estimate(out.as_bytes())
    );
}

#[test]
fn toml_comments_multiline_strings_nested_arrays_and_malformed_inputs_never_panic() {
    let toml = r#"
[provider.xai] # inline comment
model = "grok-4" # trailing comment
win_path = 'C:\Users\op'
matrix = [
  [1, 2],
  [3, 4],
]
prompt = """
line one
line two
line three
line four
"""
"#;
    let ls = line_starts(toml.as_bytes());
    let o = parse_outline(LangId::Toml, toml.as_bytes(), &ls).unwrap();
    assert_eq!(o.symbols.len(), 5);
    assert_eq!(o.symbols[0].label, "[provider.xai]  table(4 keys)");
    assert_eq!(o.symbols[1].label, "model: str = \"grok-4\"");
    assert_eq!(o.symbols[2].label, "win_path: str = 'C:\\Users\\op'");
    assert_eq!(o.symbols[3].label, "matrix: array[2]");
    assert_eq!(o.symbols[4].value_shape.as_deref(), Some("str[39]"));

    for bad in [
        "a = \"é",
        "b = '''unclosed\nline",
        "c = [\n  [1, 2",
        "[]\n=\n[[\n",
        "k = { a = 1, b = ",
    ] {
        let ls = line_starts(bad.as_bytes());
        let _ = parse_outline(LangId::Toml, bad.as_bytes(), &ls);
    }
}

#[test]
fn log_prose_errors_after_colon_are_never_elided_as_negated_kv() {
    let dir = TempDir::new("log-colon-prose");
    let mut log = String::new();
    for i in 1..=1200 {
        match i {
            300 => log.push_str("ERROR: null pointer dereference\n"),
            500 => log.push_str("panic: nil pointer dereference\n"),
            700 => log.push_str("ERROR: 0 healthy backends\n"),
            900 => log.push_str("ERROR: none of the replicas responded\n"),
            _ => {
                let _ = writeln!(log, "2026-11-18T10:00:00Z INFO heartbeat seq={i}");
            }
        }
    }
    std::fs::write(dir.path().join("crash.log"), &log).unwrap();
    let e = engine_for(dir.path());
    let out = run_read(&e, "crash.log", Mode::Auto, Some(1500));
    assert!(out.contains("[collapsed]"), "{out}");
    assert!(
        out.contains("300\tERROR: null pointer dereference"),
        "{out}"
    );
    assert!(out.contains("500\tpanic: nil pointer dereference"), "{out}");
    assert!(out.contains("700\tERROR: 0 healthy backends"), "{out}");
    assert!(
        out.contains("900\tERROR: none of the replicas responded"),
        "{out}"
    );
}

#[test]
fn jsonl_and_kv_log_ignore_falsy_error_fields_and_keep_real_buried_errors() {
    let dir = TempDir::new("jsonl-log");
    let mut log = String::new();
    for i in 1..=1200 {
        match i {
            420 => {
                let _ = writeln!(
                    log,
                    "{{\"ts\":\"2026-11-18T10:07:00Z\",\"level\":\"error\",\"error\":\"upstream refused\",\"failed\":true}}"
                );
            }
            840 => {
                let _ = writeln!(
                    log,
                    "2026-11-18T10:14:00Z INFO error_count=3 timeout=\"30s\" msg=\"batch failed\""
                );
            }
            _ if i % 2 == 0 => {
                let _ = writeln!(
                    log,
                    "{{\"ts\":\"2026-11-18T10:00:00Z\",\"level\":\"info\",\"error\":null,\"failed\":false,\"timeout_ms\":5000,\"seq\":{i}}}"
                );
            }
            _ => {
                let _ = writeln!(
                    log,
                    "2026-11-18T10:00:00Z INFO error_count=0 timeout=\"30s\" error=\"null\" seq={i}"
                );
            }
        }
    }
    std::fs::write(dir.path().join("service.log"), &log).unwrap();
    let e = engine_for(dir.path());
    let out = run_read(&e, "service.log", Mode::Auto, Some(1500));
    assert!(out.contains("[collapsed]"), "{out}");
    assert!(
        out.contains("420\t{\"ts\":\"2026-11-18T10:07:00Z\",\"level\":\"error\",\"error\":\"upstream refused\",\"failed\":true}"),
        "{out}"
    );
    assert!(
        out.contains(
            "840\t2026-11-18T10:14:00Z INFO error_count=3 timeout=\"30s\" msg=\"batch failed\""
        ),
        "{out}"
    );
    assert!(
        !out.contains("more error lines elided"),
        "falsy kv/jsonl lines should not flood errors:\n{out}"
    );
}

#[test]
fn json5_escaped_newline_and_utf8_prefix_before_large_array_never_panic() {
    let dir = TempDir::new("json-edge");

    let mut json5 = String::from("{\n  \"note\": \"line1\\\nline2\\\nline3\",\n  \"events\": [\n");
    for i in 1..=200 {
        let comma = if i < 200 { "," } else { "" };
        if i == 111 {
            let _ = writeln!(json5, "    {{\"id\": {i}, \"level\": \"error\"}}{comma}");
        } else {
            let _ = writeln!(json5, "    {{\"id\": {i}, \"level\": \"info\"}}{comma}");
        }
    }
    json5.push_str("  ]\n}\n");
    std::fs::write(dir.path().join("escaped.json5"), &json5).unwrap();

    let ls = line_starts(json5.as_bytes());
    let o = parse_outline(LangId::Json, json5.as_bytes(), &ls).unwrap();
    let ev = o.symbols.iter().find(|s| s.name == "events").unwrap();
    assert_eq!(ev.start + 1, 5);

    let utf8_pad = "é".repeat(120);
    let mut utf8_compact = format!("{{\"label\":\"{utf8_pad}\",\"events\":[");
    for i in 1..=250 {
        if i > 1 {
            utf8_compact.push(',');
        }
        if i == 150 {
            let _ = write!(utf8_compact, "{{\"id\":{i},\"level\":\"panic\"}}");
        } else {
            let _ = write!(utf8_compact, "{{\"id\":{i},\"level\":\"info\"}}");
        }
    }
    utf8_compact.push_str("]}\n");
    std::fs::write(dir.path().join("utf8.json"), &utf8_compact).unwrap();

    let e = engine_for(dir.path());
    let esc_out = run_read(&e, "escaped.json5", Mode::Auto, Some(900));
    assert!(esc_out.contains("[collapsed]"), "{esc_out}");
    assert!(
        esc_out.contains("116\t    {\"id\": 111, \"level\": \"error\"},"),
        "{esc_out}"
    );

    let utf8_out = run_read(&e, "utf8.json", Mode::Auto, Some(900));
    assert!(utf8_out.contains("[collapsed]"), "{utf8_out}");
    assert!(
        utf8_out.contains("{\"id\":150,\"level\":\"panic\"}"),
        "{utf8_out}"
    );
    assert!(utf8_out.contains("...["), "{utf8_out}");
}

#[test]
fn nested_large_json_array_and_camelcase_error_keys_collapse_cleanly() {
    let dir = TempDir::new("json-nested");
    let mut wrapped = String::from("[\n  {\n    \"batch\": 1,\n    \"events\": [\n");
    for i in 1..=300 {
        let comma = if i < 300 { "," } else { "" };
        match i {
            120 => {
                let _ = writeln!(
                    wrapped,
                    "      {{\"id\": {i}, \"hasError\": true, \"timeout\": \"30s\"}}{comma}"
                );
            }
            210 => {
                let _ = writeln!(
                    wrapped,
                    "      {{\"id\": {i}, \"lastError\": \"boom\", \"timeout\": \"30s\"}}{comma}"
                );
            }
            _ => {
                let _ = writeln!(
                    wrapped,
                    "      {{\"id\": {i}, \"hasError\": false, \"errorCount\": 0, \"lastError\": \"\", \"timeout\": \"30s\"}}{comma}"
                );
            }
        }
    }
    wrapped.push_str("    ]\n  }\n]\n");
    std::fs::write(dir.path().join("nested.json"), &wrapped).unwrap();

    let e = engine_for(dir.path());
    let out = run_read(&e, "nested.json", Mode::Auto, Some(1200));
    assert!(out.contains("[collapsed]"), "{out}");
    assert!(out.contains("\"id\": 120, \"hasError\": true"), "{out}");
    assert!(
        out.contains("\"id\": 210, \"lastError\": \"boom\""),
        "{out}"
    );
    assert!(out.contains("items elided (lines "), "{out}");
    assert!(
        !out.contains("more matching items elided"),
        "timeout=30s and falsy camelCase fields should not match:\n{out}"
    );
}

#[test]
fn json_literal_bracket_key_and_yaml_multiline_flow_and_anchored_block_scalar() {
    let json = "{\n  \"[]\": [1, 2],\n  \"name\": \"ok\"\n}\n";
    let jls = line_starts(json.as_bytes());
    let jo = parse_outline(LangId::Json, json.as_bytes(), &jls).unwrap();
    assert_eq!(jo.symbols.len(), 2);
    assert_eq!(jo.symbols[0].name, "[]");
    assert_eq!(jo.symbols[0].label, "\"[]\": array[2]");
    assert_eq!(jo.symbols[0].value_shape.as_deref(), Some("array[2]"));
    assert_eq!(jo.symbols[0].start + 1, 2);
    assert_eq!(jo.symbols[0].end + 1, 2);
    assert_eq!(jo.symbols[1].label, "\"name\": str");

    let yaml = r#"regions: [
  us-east-1,
  eu-west-1
]
cfg: {
  a: 1,
  b: 2
}
script: &deploy_script |
  fake_nested: should_not_appear
  another_key: also_hidden
after: true
"#;
    let yls = line_starts(yaml.as_bytes());
    let yo = parse_outline(LangId::Yaml, yaml.as_bytes(), &yls).unwrap();
    let rows: Vec<(&str, Option<&str>, &str)> = yo
        .symbols
        .iter()
        .map(|s| (s.name.as_str(), s.value_shape.as_deref(), s.label.as_str()))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("regions", Some("list[2]"), "regions: list[2]"),
            ("cfg", Some("map(2 keys)"), "cfg: map(2 keys)"),
            ("script", Some("str"), "script: str"),
            ("after", Some("bool"), "after: bool = true"),
        ]
    );
}
