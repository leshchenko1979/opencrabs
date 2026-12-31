//! Tests for issue #1314 step 3: the shared skill tier is READABLE.
//!
//! `~/.agents/skills/` is the de-facto cross-harness location eight other
//! clients already read. Step 3 makes `load_all_skills()` read it as a third
//! scope, the weakest of them (#1314 step 3, and since #1336 there is no
//! compiled-in tier beneath it): below the profile's own project/user overlays
//! (D3: shared < project < user). It ships verified EMPTY — no corpus content
//! moves until the later steps of the plan.
//!
//! These tests never touch the live box: `load_skills_from_scopes` takes its
//! scope directories (shared, projects, user, repo roots) as parameters, so
//! every case below drives it against `tempfile::tempdir()` fixtures. They
//! pass no repo roots (`&[]`) — the repo tier has its own suite in
//! `repo_skills_tier_test.rs`. `load_all_skills()` on this machine
//! merges 63 real skills in `~/.opencrabs/skills/`, so a count assertion on it
//! would be a box-state measurement, not a contract.

use crate::brain::skills::{SkillSource, load_skills_from_scopes, shared_skills_dir};
use std::path::Path;

/// A `SKILL.md` blob with valid frontmatter. `name` is authoritative.
fn skill_md(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n")
}

/// Write `<root>/<dir_name>/SKILL.md`.
fn write_skill(root: &Path, dir_name: &str, content: &str) {
    let dir = root.join(dir_name);
    std::fs::create_dir_all(&dir).expect("create skill dir");
    std::fs::write(dir.join("SKILL.md"), content).expect("write SKILL.md");
}

/// Three throwaway scope roots, empty except for what a test writes into them.
type Scopes = (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
);

fn scopes() -> Scopes {
    let temp = tempfile::tempdir().expect("tempdir");
    let shared = temp.path().join("shared");
    let projects = temp.path().join("projects");
    let user = temp.path().join("user");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::create_dir_all(&user).unwrap();
    (temp, shared, projects, user)
}

// ── (a) a shared skill loads, and is tagged Shared ──────────────────────────

#[test]
fn shared_scope_skill_loads_with_shared_source() {
    let (_temp, shared, projects, user) = scopes();
    write_skill(
        &shared,
        "shared-probe",
        &skill_md("shared-probe", "Lives in the shared tier", "Shared body."),
    );

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    let found = skills
        .iter()
        .find(|s| s.name == "shared-probe")
        .expect("shared skill must load");
    assert_eq!(
        found.source,
        SkillSource::Shared,
        "a skill read from the shared scope must be tagged Shared"
    );
    assert_eq!(found.description, "Lives in the shared tier");
    assert_eq!(found.body, "Shared body.");
}

/// `discover_aux_files` / `aux_walk` apply to the shared tier unchanged
/// (#1314 step 1's recursive walk reaches it with no shared-specific code).
#[test]
fn shared_scope_skill_gets_its_auxiliary_files() {
    let (_temp, shared, projects, user) = scopes();
    write_skill(
        &shared,
        "shared-aux",
        &skill_md("shared-aux", "Has references", "Body."),
    );
    let nested = shared.join("shared-aux").join("references");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("deep.md"), "nested reference").unwrap();

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    let found = skills
        .iter()
        .find(|s| s.name == "shared-aux")
        .expect("shared skill with aux must load");
    let names: Vec<&str> = found
        .auxiliary_files
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    assert!(
        names.contains(&"references/deep.md"),
        "expect the subdir-prefixed aux name, got: {names:?}"
    );
}

// ── (b) no compiled-in tier survives beneath the shared one ──────────────────

/// The eight names that were compiled in until #1336 must not come back from
/// anywhere but disk. An empty scope set yields an empty catalog: if a
/// compiled-in table is ever re-introduced, this fails with the name it
/// resurrected.
#[test]
fn former_builtin_names_resolve_to_nothing_when_no_scope_holds_them() {
    let (_temp, shared, projects, user) = scopes();

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    for name in [
        "security-audit",
        "cost-estimate",
        "repo-audit",
        "multi-agent",
        "browser-cdp",
        "a2a-gateway",
        "dynamic-tools",
        "github",
    ] {
        assert!(
            !skills.iter().any(|s| s.name == name),
            "{name} resolved with every scope empty — a compiled-in tier is back"
        );
    }
    assert!(
        skills.is_empty(),
        "an empty scope set must produce an empty catalog, got {:?}",
        skills.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}

/// The other side of the same coin: a former built-in name is still perfectly
/// legal on disk. Anyone who wants `security-audit` back installs it into a
/// scope and the shared tier picks it up like any other skill.
#[test]
fn a_former_builtin_name_loads_from_the_shared_tier_when_installed() {
    let (_temp, shared, projects, user) = scopes();
    write_skill(
        &shared,
        "security-audit",
        &skill_md("security-audit", "Operator-installed copy", "SHARED BODY"),
    );

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    let resolved = skills
        .iter()
        .find(|s| s.name == "security-audit")
        .expect("an installed security-audit must resolve");
    assert_eq!(resolved.source, SkillSource::Shared);
    assert_eq!(resolved.body, "SHARED BODY");
}

/// The shared tier contributes exactly what it holds and nothing else — the
/// old "built-ins are always there" backdrop is gone.
#[test]
fn shared_tier_contributes_only_what_it_holds() {
    let (_temp, shared, projects, user) = scopes();
    write_skill(
        &shared,
        "unrelated-shared",
        &skill_md("unrelated-shared", "Another skill entirely", "Body."),
    );

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["unrelated-shared"], "got {names:?}");
    assert_eq!(skills[0].source, SkillSource::Shared);
}

// ── precedence: shared < project < user ─────────────────────────────────────

#[test]
fn project_scope_beats_shared_and_user_scope_beats_project() {
    let (_temp, shared, projects, user) = scopes();

    write_skill(
        &shared,
        "tier-probe",
        &skill_md("tier-probe", "from shared", "shared body"),
    );
    // Project scope lives at <projects_dir>/<slug>/skills/<name>/SKILL.md
    let project_skills = projects.join("proj-a").join("skills");
    write_skill(
        &project_skills,
        "tier-probe",
        &skill_md("tier-probe", "from project", "project body"),
    );

    // Shared loses to project.
    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);
    let probe = skills
        .iter()
        .find(|s| s.name == "tier-probe")
        .expect("tier-probe must resolve");
    assert_eq!(probe.description, "from project", "project beats shared");

    // User beats project (and therefore shared).
    write_skill(
        &user,
        "tier-probe",
        &skill_md("tier-probe", "from user", "user body"),
    );
    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);
    let probe = skills
        .iter()
        .find(|s| s.name == "tier-probe")
        .expect("tier-probe must resolve");
    assert_eq!(probe.description, "from user", "user beats project");
    assert_eq!(probe.source, SkillSource::User);
}

// ── (c) a malformed shared skill is skipped, siblings still load ────────────

#[test]
fn malformed_shared_skill_is_skipped_and_a_valid_sibling_still_loads() {
    let (_temp, shared, projects, user) = scopes();

    // No frontmatter fence at all → Skill::parse errors.
    write_skill(&shared, "broken-shared", "Just a body, no YAML.\n");
    write_skill(
        &shared,
        "good-shared",
        &skill_md("good-shared", "Fine skill", "Good body."),
    );

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    assert!(
        !skills.iter().any(|s| s.name == "broken-shared"),
        "the malformed shared skill must be skipped, not loaded"
    );
    let good = skills
        .iter()
        .find(|s| s.name == "good-shared")
        .expect("a valid sibling in the same scope must still load");
    assert_eq!(good.source, SkillSource::Shared);
    // And the load itself did not abort: the valid sibling is the ONLY entry,
    // since the scopes hold nothing else (#1336 removed the compiled floor).
    assert_eq!(
        skills.len(),
        1,
        "got {:?}",
        skills.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}

// ── (d) a missing shared directory contributes nothing ──────────────────────

#[test]
fn missing_shared_directory_yields_no_shared_skills() {
    let (_temp, _shared, projects, user) = scopes();
    let absent = projects.join("does-not-exist-shared-tier");
    write_skill(
        &user,
        "user-probe",
        &skill_md("user-probe", "Lives in the profile tier", "User body."),
    );

    let skills = load_skills_from_scopes(&absent, &projects, &user, &[]);

    assert!(
        !skills.iter().any(|s| s.source == SkillSource::Shared),
        "a missing shared dir must contribute nothing"
    );
    // A missing tier is not a failed load: the sibling profile tier still
    // resolves, and it is the only entry.
    assert!(skills.iter().any(|s| s.name == "user-probe"));
    assert_eq!(skills.len(), 1);
}

/// A directory with no `SKILL.md` (and a stray file) contributes nothing —
/// the same shape as the user/project tiers, since one loop serves all three.
#[test]
fn shared_dir_without_skill_md_contributes_nothing() {
    let (_temp, shared, projects, user) = scopes();
    std::fs::create_dir_all(shared.join("not-a-skill")).unwrap();
    std::fs::write(shared.join("stray.md"), "not a skill").unwrap();

    let skills = load_skills_from_scopes(&shared, &projects, &user, &[]);

    assert!(!skills.iter().any(|s| s.source == SkillSource::Shared));
}

// ── the shared path itself: real home, never a profile ──────────────────────

/// `shared_skills_dir()` resolves against the REAL home directory, so the same
/// tier is visible under every profile. `opencrabs_home()` (which carries
/// `~/.opencrabs/profiles/<name>/` for a named profile) must not appear in it.
#[tokio::test]
async fn shared_skills_dir_is_profile_independent() {
    use crate::config::profile::with_profile_home_async;

    let expected = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".agents")
        .join("skills");

    let from_default = with_profile_home_async(None, async { shared_skills_dir() }).await;
    let from_named =
        with_profile_home_async(Some("tier-probe-profile"), async { shared_skills_dir() }).await;

    assert_eq!(
        from_default, expected,
        "shared tier must resolve to <real home>/.agents/skills"
    );
    assert_eq!(
        from_named, from_default,
        "shared tier must resolve identically under a named profile"
    );

    let rendered = from_named.to_string_lossy().to_string();
    assert!(
        !rendered.contains(".opencrabs"),
        "the shared tier must not live under any .opencrabs home: {rendered}"
    );
    let profile_home = crate::config::profile::home_for_profile(Some("tier-probe-profile"));
    assert!(
        !from_named.starts_with(&profile_home),
        "the shared tier must not resolve under a profile home: {rendered}"
    );
}

/// The shipped state: `~/.agents/skills` does not exist on this box (measured
/// 2026-12-29), so the default scope list produces an EMPTY catalog. Asserted
/// structurally, not by count — the live machine's profile skills are not a
/// fixture — and pinned as empty rather than "the built-ins remain", which was
/// the contract until #1336 dropped the compiled-in tier.
#[test]
fn load_skills_from_scopes_with_all_scopes_absent_yields_an_empty_catalog() {
    let temp = tempfile::tempdir().expect("tempdir");
    let absent = temp.path().join("nope");
    let absent_projects = temp.path().join("also-nope");

    let skills = load_skills_from_scopes(&absent, &absent_projects, &absent, &[]);

    assert!(
        skills.is_empty(),
        "with every on-disk scope missing and no compiled tier, nothing loads; got {:?}",
        skills.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}
