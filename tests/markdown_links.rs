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
fn read_emits_zero_trailer_on_full_and_inline_links_on_skeleton_and_outline() {
    let fx = TempDir::new("playbook");
    build_playbook_tree(&fx);
    let e = restricted_engine(fx.path());

    let whole = run_read(&e, &["ops/runbook.md"], Mode::Auto, None);
    assert!(
        links_line(&whole).is_none(),
        "un-truncated full Auto read must not emit links trailer:\n{whole}"
    );

    let full_mode = run_read(&e, &["ops/runbook.md"], Mode::Full, None);
    assert!(links_line(&full_mode).is_none(), "{full_mode}");

    let skeleton_mode = run_read(&e, &["ops/runbook.md"], Mode::Skeleton, None);
    assert!(
        links_line(&skeleton_mode).is_none(),
        "un-cut skeleton must not emit bottom links trailer:\n{skeleton_mode}"
    );
    assert!(
        skeleton_mode.contains(
            "⋯ → policies/sla.md#escalation-tiers, ops/sub/guide.md, ops/sub/my notes.md\n"
        ),
        "triage collapsed range missing inline links:\n{skeleton_mode}"
    );
    assert!(
        skeleton_mode.contains(
            "⋯ → policies/sla.md, policies/sla.md#what-critical-means, ops/sub/guide.md\n"
        ),
        "handoff collapsed range missing inline links:\n{skeleton_mode}"
    );
    assert!(!skeleton_mode.contains("does-not-exist"));
    assert!(!skeleton_mode.contains("status.example.com"));
    assert!(!skeleton_mode.contains("diagram.png"));
    assert!(!skeleton_mode.contains("#on-call-handoff"));

    let outline_mode = run_read(&e, &["ops/runbook.md"], Mode::Outline, None);
    assert!(
        links_line(&outline_mode).is_none(),
        "outline must not emit bottom links trailer:\n{outline_mode}"
    );
    let root_line = outline_mode
        .lines()
        .find(|l| l.contains("# Incident Runbook"))
        .expect("root heading line");
    assert!(
        !root_line.contains("→"),
        "parent heading must not duplicate child heading links: {root_line}"
    );
    assert!(
        outline_mode.contains(
            "## Triage → policies/sla.md#escalation-tiers, ops/sub/guide.md, ops/sub/my notes.md\n"
        ),
        "outline missing Triage links:\n{outline_mode}"
    );
    assert!(
        outline_mode.contains(
            "## On-Call Handoff → policies/sla.md, policies/sla.md#what-critical-means, ops/sub/guide.md\n"
        ),
        "outline missing On-Call Handoff links:\n{outline_mode}"
    );

    let triage = run_read(&e, &["ops/runbook.md#triage"], Mode::Auto, None);
    assert!(links_line(&triage).is_none(), "{triage}");

    let handoff = run_read(&e, &["ops/runbook.md#on-call-handoff"], Mode::Auto, None);
    assert!(links_line(&handoff).is_none(), "{handoff}");

    let followed = run_read(&e, &["policies/sla.md#escalation-tiers"], Mode::Auto, None);
    assert!(followed.contains("## Escalation Tiers"));
    assert!(followed.contains("Tier 1 pages on-call"));
    assert!(!followed.contains("## Response Targets"));
    assert!(links_line(&followed).is_none(), "{followed}");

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
fn cut_full_and_skeleton_emit_only_links_below_cut_line() {
    let fx = TempDir::new("cut-only");
    fx.write("early.md", "# Early\n");
    for i in 0..15 {
        fx.write(&format!("doc_{i:02}.md"), &format!("# Doc {i}\n"));
    }
    let mut big = String::from("# Big\n\nSee [Early](early.md) first.\n\n");
    for i in 0..80 {
        big.push_str(&format!(
            "Paragraph {i}: detailed narrative text to fill the tight token budget cleanly.\n"
        ));
    }
    for i in 0..15 {
        big.push_str(&format!("- [Doc {i}](doc_{i:02}.md)\n"));
    }
    fx.write("big.md", &big);
    let e = restricted_engine(fx.path());

    let uncut = run_read(&e, &["big.md"], Mode::Full, None);
    assert!(
        links_line(&uncut).is_none(),
        "un-cut full read must not emit links trailer:\n{uncut}"
    );

    let tight = run_read(&e, &["big.md"], Mode::Full, Some(260));
    assert!(tight.contains("truncated at budget"), "{tight}");
    let trailer = links_line(&tight).expect("cut full read should emit links after cut");
    assert!(
        !trailer.contains("early.md"),
        "link before cut line must be omitted: {trailer}"
    );
    assert!(trailer.contains("doc_00.md"), "{trailer}");
    assert!(trailer.contains(", +"), "{trailer}");
    let est = speedread::tokens::estimate(tight.as_bytes());
    assert!(
        est <= 280.0,
        "tight budget overflowed: estimated {est} tokens\n{tight}"
    );

    let mut early_only = String::from("# Early Only\n\nSee [Early](early.md) first.\n\n");
    for i in 0..80 {
        early_only.push_str(&format!(
            "Filler paragraph {i} with enough words to exceed a small full-mode token cap.\n"
        ));
    }
    fx.write("early_only.md", &early_only);
    let cut_no_late = run_read(&e, &["early_only.md"], Mode::Full, Some(220));
    assert!(cut_no_late.contains("truncated at budget"), "{cut_no_late}");
    assert!(
        links_line(&cut_no_late).is_none(),
        "cut with no links after cut line must emit no trailer:\n{cut_no_late}"
    );

    let mut multi_sec = String::from("# Hub\n\n");
    for s in 0..25 {
        multi_sec.push_str(&format!(
            "## Section {s:02} Detailed Operations Heading\n\n"
        ));
        for p in 0..5 {
            multi_sec.push_str(&format!(
                "Section {s:02} paragraph {p} describing operational procedures in detail.\n"
            ));
        }
        if s == 0 {
            multi_sec.push_str("Ref [Early](early.md).\n\n");
        } else if s == 24 {
            multi_sec.push_str("Ref [Late](doc_14.md).\n\n");
        }
    }
    fx.write("multi.md", &multi_sec);
    let tight_sk = run_read(&e, &["multi.md"], Mode::Skeleton, Some(200));
    assert!(tight_sk.contains("[outline]"), "{tight_sk}");
    assert!(links_line(&tight_sk).is_none(), "{tight_sk}");
    assert!(
        tight_sk.contains("→ doc_14.md"),
        "degraded tight outline must preserve late section link:\n{tight_sk}"
    );
}

#[test]
fn skeleton_inline_annotations_dedupe_exclude_visible_and_cap_at_four() {
    let fx = TempDir::new("sk-inline");
    fx.write("visible.md", "# Visible\n");
    for name in ["a.md", "b.md", "c.md", "d.md", "e.md", "f.md"] {
        fx.write(name, &format!("# {name}\n"));
    }
    let mut md = String::from("# Hub\n\nAlways read [Visible](visible.md) first.\n\n");
    md.push_str("## Routing\n\n");
    for i in 0..20 {
        md.push_str(&format!(
            "Routing rule {i}: verbose operational guidance to make this section collapse.\n"
        ));
    }
    md.push_str(
        "Links: [Vis](visible.md), [A](a.md), [A2](a.md), [B](b.md), [C](c.md), [D](d.md), [E](e.md), [F](f.md).\n\n",
    );
    md.push_str("## Plain Section\n\n");
    for i in 0..20 {
        md.push_str(&format!(
            "Plain body line {i} with no links anywhere inside this section.\n"
        ));
    }
    fx.write("hub.md", &md);
    let e = restricted_engine(fx.path());

    let sk = run_read(&e, &["hub.md"], Mode::Auto, Some(350));
    assert!(sk.contains("[skeleton]"), "{sk}");
    assert!(links_line(&sk).is_none(), "{sk}");
    let routing_marker = sk
        .lines()
        .find(|l| l.contains("⋯ → "))
        .expect("routing section should have inline links");
    assert!(
        routing_marker.ends_with("⋯ → a.md, b.md, c.md, d.md, +2"),
        "unexpected skeleton annotation: {routing_marker}\n{sk}"
    );
    assert!(!routing_marker.contains("visible.md"), "{routing_marker}");
    assert!(
        sk.lines().any(|l| l.ends_with("\t⋯")),
        "section without links should emit bare ellipsis:\n{sk}"
    );
}

#[test]
fn outline_per_heading_annotations_cap_at_three_and_bubble_hidden_children() {
    let fx = TempDir::new("ol-inline");
    for name in [
        "parent.md",
        "c1.md",
        "c2.md",
        "c3.md",
        "c4.md",
        "k1.md",
        "k2.md",
        "k3.md",
        "k4.md",
        "k5.md",
    ] {
        fx.write(name, &format!("# {name}\n"));
    }
    let mut md = String::from("# Root\n\n## Parent Section\n\nSee [Parent](parent.md).\n\n");
    for i in 0..12 {
        md.push_str(&format!(
            "### Sub Heading {i:02} With Descriptive Title For Fitting\n\n"
        ));
        if i == 0 {
            md.push_str("See [C1](c1.md) and [C2](c2.md).\n\n");
        } else if i == 1 {
            md.push_str("See [C3](c3.md) and [C4](c4.md).\n\n");
        } else {
            md.push_str("Body text for subsection.\n\n");
        }
    }
    md.push_str(
        "## Crowded\n\nSee [K1](k1.md), [K2](k2.md), [K3](k3.md), [K4](k4.md), [K5](k5.md).\n",
    );
    fx.write("big_outline.md", &md);
    let e = restricted_engine(fx.path());

    let ol = run_read(&e, &["big_outline.md"], Mode::Outline, None);
    assert!(links_line(&ol).is_none(), "{ol}");
    assert!(ol.contains("## Parent Section → parent.md\n"), "{ol}");
    assert!(
        ol.contains("### Sub Heading 00 With Descriptive Title For Fitting → c1.md, c2.md\n"),
        "{ol}"
    );
    assert!(
        ol.contains("## Crowded → k1.md, k2.md, k3.md, +2\n"),
        "{ol}"
    );

    let tight_ol = run_read(&e, &["big_outline.md"], Mode::Outline, Some(180));
    assert!(links_line(&tight_ol).is_none(), "{tight_ol}");
    let parent_line = tight_ol
        .lines()
        .find(|l| l.contains("## Parent Section"))
        .expect("parent heading in tight outline");
    assert!(
        parent_line.contains("members)") && parent_line.contains("→ parent.md, c1.md, c2.md, +2"),
        "hidden child links must bubble up to shown parent: {parent_line}\n{tight_ol}"
    );
}

#[test]
fn backtick_paths_workspace_root_fallback_and_directory_links() {
    let fx = TempDir::new("backticks-dirs");
    fx.write("docs/harness/antigravity.md", "# Antigravity Harness\n");
    fx.write("templates/alerts.yaml", "threshold: 99\n");
    fx.write(
        "skills/shared/limits.md",
        "# Limits\n\n## Hard Caps\n\nMax spend is 500.\n",
    );
    fx.write(
        "skills/ops/playbooks/triage.md",
        "# Triage\n\nEscalate via `../references/codes.md`.\n",
    );
    fx.write("skills/ops/references/codes.md", "# Codes\n\nCode E901.\n");
    fx.write(
        "skills/ops/SKILL.md",
        "\
# Ops Skill

## Triage Flow

Step one: inspect queue depth and recent deploys.
Step two: execute `playbooks/triage.md` before paging.
Step three: verify `../shared/limits.md#hard-caps` and `../../templates/alerts.yaml`.
Step four: ignore `playbooks/<title>.md`, `src/*.rs`, `~/.agents/pstack.md`, `/etc/hosts`, `nonexistent/foo.md`, `./`, `../`, `.md`, and `[Code](./playbooks/triage.md)`.

```markdown
`playbooks/triage.md`
`docs/harness/antigravity.md`
```

## Harness And Folders

See `docs/harness/antigravity.md` for harness setup.
Explicit missing dot paths `./docs/harness/antigravity.md` and `../docs/harness/antigravity.md` must not resolve.
Browse [playbooks](playbooks/), `../../templates/`, and [shared](../shared).
",
    );
    let e = restricted_engine(fx.path());

    let sk = run_read(&e, &["skills/ops/SKILL.md"], Mode::Skeleton, None);
    assert!(links_line(&sk).is_none(), "{sk}");
    assert!(
        sk.contains("⋯ → skills/ops/playbooks/triage.md, skills/shared/limits.md#hard-caps, templates/alerts.yaml\n"),
        "triage backticks missing:\n{sk}"
    );
    assert!(
        sk.contains(
            "⋯ → docs/harness/antigravity.md, skills/ops/playbooks/, templates/, skills/shared/\n"
        ),
        "workspace-root backtick and dir links missing:\n{sk}"
    );
    assert!(!sk.contains("nonexistent"), "{sk}");

    let callees = run_trace(&e, "skills/ops/SKILL.md", Direction::Callees, 3);
    assert!(
        callees.contains("L6 [Triage Flow] → skills/ops/playbooks/triage.md\n"),
        "{callees}"
    );
    assert!(
        callees.contains("L3 [Triage] → skills/ops/references/codes.md\n"),
        "transitive backtick callee missing:\n{callees}"
    );
    assert!(
        callees.contains("L17 [Harness And Folders] → docs/harness/antigravity.md\n"),
        "{callees}"
    );
    assert!(
        callees.contains("→ skills/ops/playbooks/\n")
            && callees.contains("→ templates/\n")
            && callees.contains("→ skills/shared/\n"),
        "directory targets should display with trailing slash and act as leaves:\n{callees}"
    );

    let antigravity_refs = run_trace(&e, "docs/harness/antigravity.md", Direction::Refs, 1);
    assert!(
        antigravity_refs.contains("skills/ops/SKILL.md")
            && antigravity_refs.contains("## Harness And Folders"),
        "trace refs must find workspace-root backtick refs:\n{antigravity_refs}"
    );

    let limits_refs = run_trace(&e, "skills/shared/limits.md#hard-caps", Direction::Refs, 1);
    assert!(
        limits_refs.contains("skills/ops/SKILL.md") && limits_refs.contains("## Triage Flow"),
        "trace refs must find relative backtick anchor refs:\n{limits_refs}"
    );

    let codes_refs = run_trace(&e, "skills/ops/references/codes.md", Direction::Refs, 2);
    assert!(
        codes_refs.contains("skills/ops/playbooks/triage.md")
            && codes_refs.contains("skills/ops/SKILL.md"),
        "multi-hop backtick refs missing:\n{codes_refs}"
    );
}

#[test]
fn restricted_workspace_never_leaks_outside_links_or_symlinks() {
    let parent = TempDir::new("fence");
    parent.write("outside.md", "# Secret Outside\n\nDo not leak.\n");
    parent.write("outside_dir/secret.md", "# Secret Dir\n");
    parent.write(
        "outside_citing.md",
        "# Outside Citer\n\nLinks [inside](ws/docs/inside.md).\n",
    );
    parent.write("ws/docs/inside.md", "# Inside Target\n\nSafe content.\n");
    parent.write(
        "ws/docs/guide.md",
        "\
# Guide

## Links

Safe link: [Inside](inside.md).
Escaping link: [Outside](../../outside.md#secret-outside).
Escaping backtick: `../../outside.md` and `sub/../../../outside.md`.
Absolute link: [Abs](/etc/hosts).
Symlink link: [Sym](escape_sym.md) and [SymDir](escape_dir/).
",
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            parent.path().join("outside.md"),
            parent.path().join("ws/docs/escape_sym.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            parent.path().join("outside_dir"),
            parent.path().join("ws/docs/escape_dir"),
        )
        .unwrap();
    }

    let ws_root = parent.path().join("ws");
    let e = restricted_engine(&ws_root);

    let sk = run_read(&e, &["docs/guide.md"], Mode::Skeleton, None);
    assert!(sk.contains("⋯ → docs/inside.md\n"), "{sk}");
    assert!(!sk.contains("outside.md"));
    assert!(!sk.contains("escape_sym"));
    assert!(!sk.contains("escape_dir"));
    assert!(!sk.contains("/etc/hosts"));

    let ol = run_read(&e, &["docs/guide.md"], Mode::Outline, None);
    assert!(ol.contains("## Links → docs/inside.md\n"), "{ol}");
    assert!(!ol.contains("outside.md"));
    assert!(!ol.contains("escape_sym"));
    assert!(!ol.contains("escape_dir"));

    let callees = run_trace(&e, "docs/guide.md", Direction::Callees, 1);
    assert!(
        callees.contains("L5 [Links] → docs/inside.md\n"),
        "{callees}"
    );
    assert!(!callees.contains("outside.md"));
    assert!(!callees.contains("escape_sym"));
    assert!(!callees.contains("escape_dir"));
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
    assert!(
        callees_whole.contains("L10 [Triage] → policies/sla.md#escalation-tiers\n"),
        "{callees_whole}"
    );
    assert!(
        callees_whole.contains("L10 [Triage] → ops/sub/guide.md (×2)\n"),
        "{callees_whole}"
    );
    assert!(
        callees_whole.contains("L11 [Triage] → ops/sub/my notes.md\n"),
        "{callees_whole}"
    );
    assert!(
        callees_whole.contains("L25 [On-Call Handoff] → policies/sla.md (×2)\n"),
        "{callees_whole}"
    );
    assert!(
        callees_whole.contains("L25 [On-Call Handoff] → policies/sla.md#what-critical-means\n"),
        "{callees_whole}"
    );
    assert!(
        !callees_whole.contains("Check [Escalation]"),
        "trace callees must emit compact single-line entries without raw prose:\n{callees_whole}"
    );
    assert!(!callees_whole.contains("does-not-exist"));
    assert!(!callees_whole.contains("status.example.com"));

    let callees_section = run_trace(&e, "ops/runbook.md#triage", Direction::Callees, 1);
    assert!(callees_section.contains("## Triage"));
    assert!(callees_section.contains("L10 [Triage] → policies/sla.md#escalation-tiers\n"));
    assert!(callees_section.contains("L10 [Triage] → ops/sub/guide.md\n"));
    assert!(!callees_section.contains("what-critical-means"));

    let callees_deep = run_trace(&e, "ops/runbook.md#triage", Direction::Callees, 3);
    assert!(callees_deep.contains("→ ops/runbook.md#on-call-handoff\n"));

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
    assert!(
        headingless_callees.contains("  L1 → policies/sla.md\n"),
        "{headingless_callees}"
    );
    assert!(
        headingless_callees.contains("  L1 → policies/sla.md#escalation-tiers\n"),
        "{headingless_callees}"
    );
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
    assert!(links_line(&fork_outline).is_none(), "{fork_outline}");
    assert!(fork_outline.contains("LICENSE"), "{fork_outline}");
    assert!(
        fork_outline.contains("docs/specs/README.md"),
        "{fork_outline}"
    );
    assert!(
        fork_outline.contains("docs/specs/08-unfenced-server.md"),
        "{fork_outline}"
    );
    assert!(
        fork_outline.contains("docs/DISTRIBUTION.md"),
        "{fork_outline}"
    );
    assert!(
        fork_outline.contains("## Relationship to upstream → docs/specs/00-research.md#pr-or-fork"),
        "{fork_outline}"
    );

    let rel_section = run_read(
        &e,
        &["docs/FORK.md#relationship-to-upstream"],
        Mode::Auto,
        None,
    );
    assert!(links_line(&rel_section).is_none(), "{rel_section}");

    let pr_or_fork = run_read(
        &e,
        &["docs/specs/00-research.md#pr-or-fork"],
        Mode::Auto,
        None,
    );
    assert!(pr_or_fork.contains("## PR or fork"));
    assert!(links_line(&pr_or_fork).is_none(), "{pr_or_fork}");

    let dist_outline = run_read(&e, &["docs/DISTRIBUTION.md"], Mode::Outline, None);
    assert!(links_line(&dist_outline).is_none(), "{dist_outline}");
    assert!(dist_outline.contains("LICENSE"), "{dist_outline}");
    assert!(
        dist_outline.contains("docs/specs/07-distribution.md"),
        "{dist_outline}"
    );
    assert!(
        dist_outline.contains("plugins/speedread-netbrah/README.md"),
        "{dist_outline}"
    );
    assert!(
        dist_outline.contains("docs/specs/08-unfenced-server.md"),
        "{dist_outline}"
    );

    let fork_callees = run_trace(&e, "docs/FORK.md", Direction::Callees, 1);
    assert!(fork_callees.contains("→ LICENSE"), "{fork_callees}");
    assert!(
        fork_callees.contains("→ docs/DISTRIBUTION.md"),
        "{fork_callees}"
    );
    assert!(
        fork_callees.contains("[Relationship to upstream] → docs/specs/00-research.md#pr-or-fork"),
        "{fork_callees}"
    );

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

#[test]
fn nonexistent_parent_traversal_dot_segments_and_bare_dots_never_resolve() {
    let fx = TempDir::new("nonexistent-traversal");
    fx.write("docs/real.md", "# Real\n");
    fx.write("foo/bar.md", "# Bar\n");
    fx.write("skills/ops/real.md", "# Local Real\n");
    fx.write(
        "skills/ops/SKILL.md",
        "\
# Ops

## Bad Paths

Links: [a](nonexistent/..), [b](nonexistent/../real.md), [c](foo/./bar.md), [d](.), [e](..), [f](./), [g](../).
Backticks: `nonexistent/..`, `nonexistent/../real.md`, `foo/./bar.md`, `.`, `..`, `./`, `../`.
Valid: [ok](docs/real.md).
",
    );
    let e = restricted_engine(fx.path());

    let sk = run_read(&e, &["skills/ops/SKILL.md"], Mode::Skeleton, None);
    let marker = sk
        .lines()
        .find(|l| l.contains("⋯ → "))
        .expect("collapsed marker line");
    assert_eq!(marker, "4-7\t⋯ → docs/real.md");

    let callees = run_trace(&e, "skills/ops/SKILL.md", Direction::Callees, 1);
    assert!(callees.contains("1 link resolved"), "{callees}");
    assert!(callees.contains("→ docs/real.md\n"), "{callees}");
}

#[test]
fn cut_outline_emits_links_trailer_only_for_omitted_headings() {
    let fx = TempDir::new("cut-outline");
    fx.write("early.md", "# Early\n");
    fx.write("late.md", "# Late\n");
    let mut md = String::new();
    for i in 0..40 {
        md.push_str(&format!("## Flat Section {i:02} Long Heading Name\n\n"));
        if i == 0 {
            md.push_str("See [Early](early.md).\n\n");
        } else if i == 39 {
            md.push_str("See [Late](late.md).\n\n");
        } else {
            md.push_str("Body text.\n\n");
        }
    }
    fx.write("flat.md", &md);
    let e = restricted_engine(fx.path());

    let cut = run_read(&e, &["flat.md"], Mode::Outline, Some(220));
    assert!(cut.contains("[outline]"), "{cut}");
    assert!(cut.contains("⋯ truncated;"), "{cut}");
    let trailer = links_line(&cut).expect("cut outline should surface links below cut");
    assert!(!trailer.contains("early.md"), "{trailer}");
    assert!(trailer.contains("late.md"), "{trailer}");
}

#[test]
fn trace_dir_leaves_do_not_consume_max_expand_budget() {
    let fx = TempDir::new("dir-expand-budget");
    let mut md = String::from("# Hub\n\n");
    for i in 0..26 {
        let dir = format!("dirs/d{i:02}");
        fx.write(&format!("{dir}/keep.txt"), "ok\n");
        md.push_str(&format!("- [D{i}]({dir}/)\n"));
    }
    fx.write("leaf.md", "# Leaf\n");
    fx.write("child.md", "# Child\n\nSee [Leaf](leaf.md).\n");
    md.push_str("- [Child](child.md)\n");
    fx.write("hub.md", &md);
    let e = restricted_engine(fx.path());

    let callees = run_trace(&e, "hub.md", Direction::Callees, 2);
    assert!(
        callees.contains("→ child.md\n") && callees.contains("→ leaf.md\n"),
        "dir leaves must not starve file expansion past MAX_EXPAND:\n{callees}"
    );
}
