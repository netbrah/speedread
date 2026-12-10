use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use speedread::engine::{Config, Engine};
use speedread::lang::LangId;
use speedread::outline::parse_outline;
use speedread::read::{Mode, ReadRequest, read};
use speedread::source::line_starts;
use speedread::trace::{Direction, TraceRequest, trace};
use speedread::workspace::Workspace;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "speedread-phase6-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, content).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn restricted_engine(dir: &Path) -> Engine {
    Engine::new(
        Workspace::new(vec![dir.to_path_buf()], false, false).unwrap(),
        Config::default(),
    )
}

fn run_read(e: &Engine, targets: &[&str], mode: Mode, budget: Option<usize>) -> String {
    read(
        e,
        &ReadRequest {
            targets: targets.iter().map(|s| s.to_string()).collect(),
            mode,
            budget,
            numbers: true,
        },
    )
}

fn run_trace(e: &Engine, target: &str, direction: Direction, depth: usize) -> String {
    trace(
        e,
        &TraceRequest {
            target: target.to_string(),
            direction,
            depth,
            budget: None,
        },
    )
}

fn extract_etag(out: &str) -> String {
    let first = out.lines().next().expect("header line");
    let at = first.find('@').expect("etag marker");
    first[at + 1..at + 17].to_string()
}

fn links_line(out: &str) -> Option<&str> {
    out.lines().find(|l| l.starts_with("links: "))
}

fn build_playbook_tree(fx: &TempDir) {
    fx.write(
        "policies/sla.md",
        "\
# Service Level Agreement

Overview of support commitments.

## Response Targets

P1 receives response in 15 minutes.

## Escalation Tiers

Tier 1 pages on-call; Tier 2 pages the engineering manager.
See [Runbook](../ops/runbook.md#on-call-handoff).

### What \"Critical\" Means

Any sustained outage affecting production writes.
",
    );
    fx.write(
        "ops/sub/guide.md",
        "\
# Sub Guide

Detailed checklist for [SLA Escalation](../../policies/sla.md#escalation-tiers).
",
    );
    fx.write(
        "ops/sub/my notes.md",
        "\
# My Notes

Extra operational notes.
",
    );
    fx.write(
        "ops/runbook.md",
        "\
---
owner: [ignored-frontmatter](../policies/sla.md)
---
# Incident Runbook

Start here before triaging.

## Triage

Check [Escalation](../policies/sla.md#escalation-tiers \"SLA\") and [Sub Guide](./sub/guide.md).
Also review [Spaces](./sub/my%20notes.md).
Broken link [Missing](./does-not-exist.md) must be skipped.
Ignore [External](https://status.example.com/sla.md), ![Diagram](./diagram.png), `[Code](./sub/guide.md)`, and [Local](#on-call-handoff).

```markdown
[Fenced Backtick](../policies/sla.md)
```

~~~markdown
[Fenced Tilde](./sub/guide.md)
~~~

## On-Call Handoff

Hand off using [SLA Overview](../policies/sla.md) and [Critical Def](../policies/sla.md#what-critical-means).
Duplicate link to [SLA Overview](../policies/sla.md) should be deduplicated.

[ref-guide]: ./sub/guide.md 'Reference Guide'
",
    );
    fx.write("ops/diagram.png", "not-a-real-png");
}

#[test]
fn read_emits_resolved_links_whole_scoped_and_follows_slug_anchor() {
    let fx = TempDir::new("playbook");
    build_playbook_tree(&fx);
    let e = restricted_engine(fx.path());

    let whole = run_read(&e, &["ops/runbook.md"], Mode::Auto, None);
    let trailer = links_line(&whole).expect("whole file should emit links trailer");
    assert_eq!(
        trailer,
        "links: policies/sla.md#escalation-tiers, ops/sub/guide.md, ops/sub/my notes.md, policies/sla.md, policies/sla.md#what-critical-means"
    );
    assert!(!trailer.contains("does-not-exist"));
    assert!(!trailer.contains("status.example.com"));
    assert!(!trailer.contains("diagram.png"));
    assert!(!trailer.contains("#on-call-handoff"));
    for line in whole.lines() {
        if line.starts_with("links: ") {
            assert!(!line.contains('\t'));
        }
    }

    let full_mode = run_read(&e, &["ops/runbook.md"], Mode::Full, None);
    assert_eq!(links_line(&full_mode), Some(trailer));

    let outline_mode = run_read(&e, &["ops/runbook.md"], Mode::Outline, None);
    assert_eq!(links_line(&outline_mode), Some(trailer));

    let skeleton_mode = run_read(&e, &["ops/runbook.md"], Mode::Skeleton, None);
    assert_eq!(links_line(&skeleton_mode), Some(trailer));

    let triage = run_read(&e, &["ops/runbook.md#triage"], Mode::Auto, None);
    assert_eq!(
        links_line(&triage),
        Some("links: policies/sla.md#escalation-tiers, ops/sub/guide.md, ops/sub/my notes.md")
    );

    let handoff = run_read(&e, &["ops/runbook.md#on-call-handoff"], Mode::Auto, None);
    assert_eq!(
        links_line(&handoff),
        Some("links: policies/sla.md, policies/sla.md#what-critical-means, ops/sub/guide.md")
    );

    let first_target = links_line(&triage)
        .unwrap()
        .strip_prefix("links: ")
        .unwrap()
        .split(", ")
        .next()
        .unwrap();
    assert_eq!(first_target, "policies/sla.md#escalation-tiers");

    let followed = run_read(&e, &[first_target], Mode::Auto, None);
    assert!(followed.contains("## Escalation Tiers"));
    assert!(followed.contains("Tier 1 pages on-call"));
    assert!(!followed.contains("## Response Targets"));
    assert_eq!(
        links_line(&followed),
        Some("links: ops/runbook.md#on-call-handoff")
    );

    let critical = run_read(
        &e,
        &["policies/sla.md#what-critical-means"],
        Mode::Auto,
        None,
    );
    assert!(critical.contains("### What \"Critical\" Means"));
    assert!(critical.contains("sustained outage"));
    assert!(links_line(&critical).is_none());

    let range_only = run_read(&e, &["ops/runbook.md:1-6"], Mode::Auto, None);
    assert!(links_line(&range_only).is_none());

    let etag = extract_etag(&whole);
    let unchanged = run_read(&e, &[&format!("ops/runbook.md@{etag}")], Mode::Auto, None);
    assert!(unchanged.contains("unchanged"));
    assert!(links_line(&unchanged).is_none());
}

#[test]
fn read_trailer_caps_at_twelve_and_respects_tight_budget() {
    let fx = TempDir::new("cap-budget");
    let mut index = String::from("# Index\n\n");
    for i in 0..15 {
        let name = format!("doc_{i:02}.md");
        fx.write(&name, &format!("# Doc {i}\n"));
        index.push_str(&format!("- [Doc {i}]({name})\n"));
    }
    fx.write("index.md", &index);
    let e = restricted_engine(fx.path());

    let out = run_read(&e, &["index.md"], Mode::Auto, None);
    let trailer = links_line(&out).expect("trailer");
    assert!(trailer.ends_with(", +3"), "unexpected trailer: {trailer}");
    assert!(trailer.contains("doc_00.md"));
    assert!(trailer.contains("doc_11.md"));
    assert!(!trailer.contains("doc_12.md"));

    let mut big = String::from("# Big\n\n");
    for i in 0..80 {
        big.push_str(&format!(
            "Paragraph {i}: detailed narrative text to fill the tight token budget cleanly.\n"
        ));
    }
    big.push_str("See [Doc 0](doc_00.md) and [Doc 1](doc_01.md).\n");
    fx.write("big.md", &big);

    let tight = run_read(&e, &["big.md"], Mode::Full, Some(200));
    let est = speedread::tokens::estimate(tight.as_bytes());
    assert!(
        est <= 220.0,
        "tight budget overflowed: estimated {est} tokens\n{tight}"
    );
}

#[test]
fn restricted_workspace_never_leaks_outside_links_or_symlinks() {
    let parent = TempDir::new("fence");
    parent.write("outside.md", "# Secret Outside\n\nDo not leak.\n");
    parent.write(
        "outside_citing.md",
        "# Outside Citer\n\nLinks [inside](ws/docs/inside.md).\n",
    );
    parent.write("ws/docs/inside.md", "# Inside Target\n\nSafe content.\n");
    parent.write(
        "ws/docs/guide.md",
        "\
# Guide

Safe link: [Inside](inside.md).
Escaping link: [Outside](../../outside.md#secret-outside).
Absolute link: [Abs](/etc/hosts).
Symlink link: [Sym](escape_sym.md).
",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        parent.path().join("outside.md"),
        parent.path().join("ws/docs/escape_sym.md"),
    )
    .unwrap();

    let ws_root = parent.path().join("ws");
    let e = restricted_engine(&ws_root);

    let out = run_read(&e, &["docs/guide.md"], Mode::Auto, None);
    let trailer = links_line(&out).expect("inside.md should resolve");
    assert_eq!(trailer, "links: docs/inside.md");
    assert!(!trailer.contains("outside.md"));
    assert!(!trailer.contains("escape_sym.md"));
    assert!(!trailer.contains("/etc/hosts"));

    let callees = run_trace(&e, "docs/guide.md", Direction::Callees, 1);
    assert!(callees.contains("→ docs/inside.md"));
    assert!(!callees.contains("outside.md"));
    assert!(!callees.contains("escape_sym.md"));
    assert!(!callees.contains("/etc/hosts"));

    let refs = run_trace(&e, "docs/inside.md", Direction::Refs, 1);
    assert!(refs.contains("docs/guide.md"));
    assert!(!refs.contains("outside_citing.md"));
    assert!(!refs.contains("outside.md"));

    let direct_outside = run_trace(&e, "../outside.md", Direction::Callees, 1);
    assert!(direct_outside.contains("Outside the workspace"));
}

#[test]
fn trace_markdown_callees_refs_callers_headings_and_cycles() {
    let fx = TempDir::new("trace-md");
    build_playbook_tree(&fx);
    fx.write(
        "notes.md",
        "Headingless note linking [SLA](policies/sla.md) and [Escalation](policies/sla.md#escalation-tiers).\n",
    );
    let e = restricted_engine(fx.path());

    let callees_whole = run_trace(&e, "ops/runbook.md", Direction::Callees, 1);
    assert!(callees_whole.contains("==> callees of ops/runbook.md"));
    assert!(callees_whole.contains("→ policies/sla.md#escalation-tiers"));
    assert!(callees_whole.contains("→ ops/sub/guide.md"));
    assert!(callees_whole.contains("→ ops/sub/my notes.md"));
    assert!(callees_whole.contains("→ policies/sla.md"));
    assert!(callees_whole.contains("→ policies/sla.md#what-critical-means"));
    assert!(!callees_whole.contains("does-not-exist"));
    assert!(!callees_whole.contains("status.example.com"));

    let callees_section = run_trace(&e, "ops/runbook.md#triage", Direction::Callees, 1);
    assert!(callees_section.contains("## Triage"));
    assert!(callees_section.contains("→ policies/sla.md#escalation-tiers"));
    assert!(callees_section.contains("→ ops/sub/guide.md"));
    assert!(!callees_section.contains("what-critical-means"));

    let callees_deep = run_trace(&e, "ops/runbook.md#triage", Direction::Callees, 3);
    assert!(callees_deep.contains("→ ops/runbook.md#on-call-handoff"));

    let refs_whole = run_trace(&e, "policies/sla.md", Direction::Refs, 1);
    assert!(refs_whole.contains("==> references of policies/sla.md"));
    assert!(refs_whole.contains("ops/runbook.md"));
    assert!(refs_whole.contains("## Triage"));
    assert!(refs_whole.contains("## On-Call Handoff"));
    assert!(refs_whole.contains("ops/sub/guide.md"));
    assert!(refs_whole.contains("notes.md"));
    assert!(refs_whole.contains("(top level)"));

    let refs_heading = run_trace(&e, "policies/sla.md#escalation-tiers", Direction::Refs, 1);
    assert!(refs_heading.contains("## Escalation Tiers"));
    assert!(refs_heading.contains("ops/runbook.md"));
    assert!(refs_heading.contains("## Triage"));
    assert!(refs_heading.contains("ops/sub/guide.md"));
    assert!(refs_heading.contains("notes.md"));
    assert!(!refs_heading.contains("## On-Call Handoff"));

    let callers_heading = run_trace(
        &e,
        "policies/sla.md#Escalation Tiers",
        Direction::Callers,
        1,
    );
    assert!(callers_heading.contains("==> callers of"));
    assert!(callers_heading.contains("ops/runbook.md"));
    assert!(callers_heading.contains("ops/sub/guide.md"));

    let impls = run_trace(&e, "policies/sla.md", Direction::Impls, 1);
    assert!(impls.contains("Not applicable to Markdown"));

    let headingless_callees = run_trace(&e, "notes.md", Direction::Callees, 1);
    assert!(headingless_callees.contains("→ policies/sla.md"));
    assert!(headingless_callees.contains("→ policies/sla.md#escalation-tiers"));
}

#[test]
fn heading_slug_fallback_preserves_code_symbol_lookup() {
    let md = "# Intro\n\n## Setup\nfirst\n\n## Setup\nsecond\n\n## API_v2: Usage & Tips\nbody\n";
    let ls = line_starts(md.as_bytes());
    let o = parse_outline(LangId::Markdown, md.as_bytes(), &ls).unwrap();
    assert_eq!(o.find("api_v2-usage-tips").len(), 1);
    assert_eq!(
        o.symbols[o.find("api_v2-usage-tips")[0]].name,
        "API_v2: Usage & Tips"
    );
    assert_eq!(o.find("setup").len(), 2);
    assert_eq!(o.find("setup-1").len(), 1);
    assert_eq!(o.symbols[o.find("setup-1")[0]].start, 5);

    let rs = "pub fn handle_request() {}\n";
    let rls = line_starts(rs.as_bytes());
    let ro = parse_outline(LangId::Rust, rs.as_bytes(), &rls).unwrap();
    assert_eq!(ro.find("handle_request").len(), 1);
    assert!(ro.find("handle-request").is_empty());
}

#[test]
fn real_repo_fork_and_distribution_docs_smoke() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let e = restricted_engine(&repo_root);

    let fork_outline = run_read(&e, &["docs/FORK.md"], Mode::Outline, None);
    let fork_trailer = links_line(&fork_outline).expect("docs/FORK.md links trailer");
    assert!(fork_trailer.contains("LICENSE"));
    assert!(fork_trailer.contains("docs/specs/02-bounded-discovery.md"));
    assert!(fork_trailer.contains("docs/DISTRIBUTION.md"));
    assert!(fork_trailer.contains(", +"));

    let rel_section = run_read(
        &e,
        &["docs/FORK.md#relationship-to-upstream"],
        Mode::Auto,
        None,
    );
    assert_eq!(
        links_line(&rel_section),
        Some("links: docs/specs/00-research.md#pr-or-fork")
    );

    let pr_or_fork = run_read(
        &e,
        &["docs/specs/00-research.md#pr-or-fork"],
        Mode::Auto,
        None,
    );
    assert!(pr_or_fork.contains("## PR or fork"));

    let dist_outline = run_read(&e, &["docs/DISTRIBUTION.md"], Mode::Outline, None);
    let dist_trailer = links_line(&dist_outline).expect("docs/DISTRIBUTION.md links trailer");
    assert!(dist_trailer.contains("LICENSE"));
    assert!(dist_trailer.contains("docs/specs/07-distribution.md"));
    assert!(dist_trailer.contains("plugins/speedread-netbrah/README.md"));
    assert!(dist_trailer.contains("docs/specs/08-unfenced-server.md"));

    let fork_callees = run_trace(&e, "docs/FORK.md", Direction::Callees, 1);
    assert!(fork_callees.contains("→ LICENSE"));
    assert!(fork_callees.contains("→ docs/DISTRIBUTION.md"));
    assert!(fork_callees.contains("→ docs/specs/00-research.md#pr-or-fork"));

    let dist_refs = run_trace(&e, "docs/DISTRIBUTION.md", Direction::Refs, 1);
    assert!(dist_refs.contains("docs/FORK.md"));
    assert!(dist_refs.contains("## Install the fork"));

    let research_refs = run_trace(
        &e,
        "docs/specs/00-research.md#pr-or-fork",
        Direction::Refs,
        1,
    );
    assert!(research_refs.contains("docs/FORK.md"));
    assert!(research_refs.contains("## Relationship to upstream"));
}

#[test]
fn tight_single_and_batch_reads_never_drop_numbered_content_for_links_trailer() {
    let fx = TempDir::new("token-headroom");
    let mut md = String::from("# Links Hub\n\n");
    for i in 0..12 {
        let rel = format!("very/deeply/nested/sub_module_{i:02}/specification_v2_doc_{i:02}.md");
        fx.write(&rel, &format!("# Spec {i}\n"));
        md.push_str(&format!("- [s{i}]({rel}#section-anchor-name-{i:02})\n"));
    }
    fx.write("hub.md", &md);
    fx.write(
        "src/app.rs",
        "\
pub fn alpha(x: u32) -> u32 {
    let y = x.saturating_add(1);
    y * 2
}

pub fn omega(z: u32) -> u32 {
    alpha(z) + 7
}
",
    );
    let e = restricted_engine(fx.path());

    let hub_full = run_read(&e, &["hub.md"], Mode::Full, None);
    let hub_only_body: String = hub_full
        .lines()
        .filter(|l| !l.starts_with("links: "))
        .map(|l| format!("{l}\n"))
        .collect();
    let single_budget = (e.estimate(hub_only_body.as_bytes()) + 30).max(200);
    let single_tight = run_read(&e, &["hub.md"], Mode::Full, Some(single_budget));
    assert!(
        !single_tight.contains("dense content reached the token budget"),
        "single-item trailer caused enforce_budget cut:\n{single_tight}"
    );
    assert!(
        single_tight.contains("14\t- [s11]("),
        "single-item numbered content dropped:\n{single_tight}"
    );

    let code_full = run_read(&e, &["src/app.rs"], Mode::Full, None);
    let combined_body_tokens =
        e.estimate(hub_only_body.as_bytes()) + e.estimate(code_full.as_bytes());
    let batch_budget = (combined_body_tokens + 40).max(200);
    let batch_tight = run_read(
        &e,
        &["hub.md", "src/app.rs"],
        Mode::Full,
        Some(batch_budget),
    );
    assert!(
        !batch_tight.contains("dense content reached the token budget"),
        "batch trailer caused enforce_budget cut:\n{batch_tight}"
    );
    assert!(
        batch_tight.contains("14\t- [s11]("),
        "batch markdown numbered content dropped:\n{batch_tight}"
    );
    assert!(
        batch_tight.contains("1\tpub fn alpha")
            && batch_tight.contains("7\t    alpha(z) + 7")
            && batch_tight.contains("8\t}"),
        "batch code numbered content dropped:\n{batch_tight}"
    );

    let etag = extract_etag(&hub_full);
    let appended =
        format!("{md}- [extra](very/deeply/nested/sub_module_00/specification_v2_doc_00.md)\n");
    fx.write("hub.md", &appended);
    let append_diff = run_read(&e, &[&format!("hub.md@{etag}")], Mode::Auto, None);
    assert!(append_diff.contains("appended"));
    assert!(links_line(&append_diff).is_none());
}

#[test]
fn trace_bare_numeric_target_does_not_panic() {
    let fx = TempDir::new("numeric-target");
    fx.write("README.md", "# Title\n");
    let e = restricted_engine(fx.path());

    for dir in [
        Direction::Callees,
        Direction::Refs,
        Direction::Callers,
        Direction::Impls,
    ] {
        let out = run_trace(&e, "42", dir, 1);
        assert!(!out.is_empty());
    }
}

#[test]
fn trace_markdown_cycle_detection_and_duplicate_heading_precision() {
    let fx = TempDir::new("cycles-dups");
    fx.write(
        "a.md",
        "\
# Alpha

## Triage

See [Details](b.md#Details), [Missing1](b.md#no-such-anchor-1), and [Missing2](b.md#no-such-anchor-2).
",
    );
    fx.write(
        "b.md",
        "\
# Beta

## Details

Back to [triage lower](a.md#triage) and [triage upper](a.md#TRIAGE) and [double dash](a.md#triage--).
",
    );
    fx.write(
        "dups.md",
        "\
# Guide

## Setup

First setup section.

## Setup

Second setup section.
",
    );
    fx.write(
        "citer_first.md",
        "\
# First Citer

Link to [first setup](dups.md#setup).
",
    );
    fx.write(
        "citer_second.md",
        "\
# Second Citer

Link to [second setup](dups.md#setup-1).
",
    );
    let e = restricted_engine(fx.path());

    let callees = run_trace(&e, "a.md#Triage", Direction::Callees, 3);
    assert!(callees.contains("→ b.md#Details"));
    assert!(callees.contains("→ a.md#triage"));
    assert_eq!(
        callees.matches("→ b.md#Details").count(),
        1,
        "mixed-case back-link re-expanded cycle:\n{callees}"
    );
    assert_eq!(
        callees.matches("→ a.md#triage\n").count(),
        2,
        "b.md#Details and first unresolved anchor expand once each; second unresolved anchor and back-links must not re-expand:\n{callees}"
    );
    assert!(
        callees.ends_with("→ b.md#no-such-anchor-2\n"),
        "second unresolved anchor must not re-expand b.md:\n{callees}"
    );

    let refs_first = run_trace(&e, "dups.md#setup", Direction::Refs, 1);
    assert!(refs_first.contains("citer_first.md"));
    assert!(
        !refs_first.contains("citer_second.md"),
        "#setup must not include #setup-1 links:\n{refs_first}"
    );

    let refs_second = run_trace(&e, "dups.md#setup-1", Direction::Refs, 1);
    assert!(refs_second.contains("citer_second.md"));
    assert!(
        !refs_second.contains("citer_first.md"),
        "#setup-1 must not include #setup links:\n{refs_second}"
    );
}
