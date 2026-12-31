//! Tests for issue #1314 step 4: the repo skills tier.
//!
//! A repository may carry its own skills at `<repo>/.agents/skills/<name>/SKILL.md`.
//! Step 4 makes the loader read that scope **for a cwd**: `load_all_skills_for_cwd(cwd)`
//! walks `cwd` and its ancestors upward, collecting every `<ancestor>/.agents/skills/`
//! that exists, nearest ancestor first.
//!
//! Precedence (D3, last writer wins): shared → project → **repo** → user
//! profile overlay. There is no compiled-in tier beneath `shared` since #1336. The repo tier deliberately sits BELOW the user
//! profile overlay: a checkout must never shadow the operator's own profile.
//! The hole a checked-in skill could open is closed by the trust gate in step 6,
//! not pre-empted here by outranking the profile.
//!
//! The named trap of this step: the walk must NEVER count the home directory's
//! own `.agents/skills` as a repo scope. Home's copy IS `shared_skills_dir()`,
//! so counting it would load the cross-client tier a second time at a higher
//! precedence — the shared tier shadowing itself.
//!
//! These tests never touch the live box: every case drives
//! `load_skills_from_scopes` / `repo_skills_dirs_within` against
//! `tempfile::tempdir()` fixtures, or the real `repo_skills_dirs` over a temp
//! cwd, and compares canonical paths rather than substrings.

use crate::brain::skills::{
    SkillSource, load_all_skills_for_cwd, load_skills_from_scopes, repo_skills_dirs,
    repo_skills_dirs_within, shared_skills_dir,
};
use std::path::{Path, PathBuf};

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

/// A temp tree with the three legacy scopes plus one repo root.
struct Fixture {
    temp: tempfile::TempDir,
    shared: PathBuf,
    projects: PathBuf,
    user: PathBuf,
    repo: PathBuf,
    repo_skills: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let shared = temp.path().join("shared");
        let projects = temp.path().join("projects");
        let user = temp.path().join("user");
        let repo = temp.path().join("repo");
        let repo_skills = repo.join(".agents").join("skills");
        for dir in [&shared, &projects, &user, &repo_skills] {
            std::fs::create_dir_all(dir).expect("create scope dir");
        }
        Self {
            temp,
            shared,
            projects,
            user,
            repo,
            repo_skills,
        }
    }

    /// Load the catalog with this fixture's repo scope supplied.
    fn load_with_repo(&self) -> Vec<crate::brain::skills::Skill> {
        load_skills_from_scopes(
            &self.shared,
            &self.projects,
            &self.user,
            std::slice::from_ref(&self.repo_skills),
        )
    }

    /// Load the catalog with no repo scope at all (the zero-arg shape).
    fn load_without_repo(&self) -> Vec<crate::brain::skills::Skill> {
        load_skills_from_scopes(&self.shared, &self.projects, &self.user, &[])
    }
}

// ── (a) a repo skill loads when its root is supplied, and not otherwise ──────

#[test]
fn repo_scope_skill_loads_when_the_repo_root_is_given() {
    let fx = Fixture::new();
    write_skill(
        &fx.repo_skills,
        "repo-probe",
        &skill_md("repo-probe", "Lives in a repository", "Repo body."),
    );

    let skills = fx.load_with_repo();
    let found = skills
        .iter()
        .find(|s| s.name == "repo-probe")
        .expect("a repo skill must load when its root is supplied");
    assert_eq!(found.description, "Lives in a repository");
    assert_eq!(found.body, "Repo body.");
    // `Repo` is its own variant as of step 5: the trust gate has to decide
    // allow/ask/deny per repository, so the catalog must say a skill came from
    // a checkout rather than from the operator's profile overlay.
    assert_eq!(found.source, SkillSource::Repo);
}

#[test]
fn repo_scope_skill_is_absent_when_no_repo_roots_are_given() {
    let fx = Fixture::new();
    write_skill(
        &fx.repo_skills,
        "repo-only-probe",
        &skill_md("repo-only-probe", "Repo scope only", "Repo body."),
    );

    // The profile tier is seeded here because the compiled-in tier that used
    // to prove "the load did not abort" is gone since #1336.
    write_skill(
        &fx.user,
        "user-floor-probe",
        &skill_md("user-floor-probe", "from user", "user body"),
    );

    let skills = fx.load_without_repo();
    assert!(
        !skills.iter().any(|s| s.name == "repo-only-probe"),
        "with no repo roots the repo scope must contribute nothing"
    );
    assert!(
        skills.iter().any(|s| s.name == "user-floor-probe"),
        "the load must still surface the profile tier, got: {:?}",
        skills.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}

#[test]
fn repo_scope_skill_gets_its_auxiliary_files() {
    let fx = Fixture::new();
    write_skill(
        &fx.repo_skills,
        "repo-aux",
        &skill_md("repo-aux", "Has references", "Body."),
    );
    let nested = fx.repo_skills.join("repo-aux").join("references");
    std::fs::create_dir_all(&nested).expect("create references dir");
    std::fs::write(nested.join("deep.md"), "nested reference").expect("write deep.md");

    let skills = fx.load_with_repo();
    let found = skills
        .iter()
        .find(|s| s.name == "repo-aux")
        .expect("repo skill with aux must load");
    let names: Vec<&str> = found
        .auxiliary_files
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    assert!(
        names.contains(&"references/deep.md"),
        "the shared aux walk must reach the repo tier unchanged, got: {names:?}"
    );
}

// ── (b) the walk-up: a nested cwd finds the enclosing repo's skills ──────────

#[test]
fn repo_scope_skill_loads_through_a_nested_cwd() {
    let fx = Fixture::new();
    write_skill(
        &fx.repo_skills,
        "walk-up-probe",
        &skill_md("walk-up-probe", "Found by walking up", "Body."),
    );
    let nested = fx.repo.join("src").join("deep").join("deeper");
    std::fs::create_dir_all(&nested).expect("create nested cwd");

    let dirs = repo_skills_dirs(&nested);
    assert_eq!(
        dirs.first().map(|p| p.as_path()),
        Some(fx.repo_skills.as_path()),
        "the nearest ancestor must come first, got: {dirs:?}"
    );

    let skills = load_skills_from_scopes(&fx.shared, &fx.projects, &fx.user, &dirs);
    assert!(
        skills.iter().any(|s| s.name == "walk-up-probe"),
        "a cwd nested inside the repo must still see its skills"
    );
}

#[test]
fn repo_skills_dirs_is_nearest_first() {
    let fx = Fixture::new();
    let nested_repo = fx.repo.join("sub");
    let nested_skills = nested_repo.join(".agents").join("skills");
    std::fs::create_dir_all(&nested_skills).expect("create nested repo scope");
    let cwd = nested_repo.join("deep");
    std::fs::create_dir_all(&cwd).expect("create cwd");

    let dirs = repo_skills_dirs(&cwd);
    let ours: Vec<&PathBuf> = dirs
        .iter()
        .filter(|p| p.starts_with(fx.temp.path()))
        .collect();
    assert_eq!(
        ours,
        vec![&nested_skills, &fx.repo_skills],
        "nearest ancestor first, outer repo last; got: {dirs:?}"
    );
}

#[test]
fn nearest_repo_ancestor_wins_when_two_ancestors_hold_the_same_name() {
    let fx = Fixture::new();
    write_skill(
        &fx.repo_skills,
        "shadow-probe",
        &skill_md("shadow-probe", "from the outer repo", "outer body"),
    );
    let nested_repo = fx.repo.join("sub");
    let nested_skills = nested_repo.join(".agents").join("skills");
    write_skill(
        &nested_skills,
        "shadow-probe",
        &skill_md("shadow-probe", "from the inner repo", "inner body"),
    );
    let cwd = nested_repo.join("deep");
    std::fs::create_dir_all(&cwd).expect("create cwd");

    // `repo_skills_dirs` returns nearest-first and the loader appends repo
    // copies in exactly that order, so the nearest ancestor's copy is the one
    // a bare slug resolves to (#1314 step 5).
    let dirs = repo_skills_dirs(&cwd);
    let skills = load_skills_from_scopes(&fx.shared, &fx.projects, &fx.user, &dirs);
    let probe = skills
        .iter()
        .find(|s| s.name == "shadow-probe")
        .expect("shadow-probe must resolve");
    assert_eq!(
        probe.description, "from the inner repo",
        "the nearest ancestor's skill must win over a farther one"
    );
}

// ── the named trap: home's own .agents/skills is the SHARED tier, not a repo ─

#[test]
fn repo_skills_dirs_never_counts_the_home_directorys_own_agents_skills() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path().join("home");
    let home_shared = home.join(".agents").join("skills");
    std::fs::create_dir_all(&home_shared).expect("create home shared scope");
    // A real repo under home — this one IS a repo scope.
    let repo_skills = home
        .join("work")
        .join("repo")
        .join(".agents")
        .join("skills");
    std::fs::create_dir_all(&repo_skills).expect("create repo scope");
    let cwd = home.join("work").join("repo").join("src");
    std::fs::create_dir_all(&cwd).expect("create cwd");

    let dirs = repo_skills_dirs_within(&cwd, Some(&home), &home_shared);

    assert!(
        !dirs.iter().any(|d| d == &home_shared),
        "home's own .agents/skills IS the shared tier and must never be a repo root: {dirs:?}"
    );
    assert_eq!(
        dirs.iter()
            .filter(|d| d.starts_with(&home))
            .collect::<Vec<_>>(),
        vec![&repo_skills],
        "the repo under home must still be found, and only it: {dirs:?}"
    );
    // Nothing above home is a project tree either — the walk stops at home.
    assert!(
        dirs.iter().all(|d| d.starts_with(&home)),
        "the walk must stop before home, never continue above it: {dirs:?}"
    );
}

/// The second leg of the same guard: even without a home path to stop at, a
/// candidate that canonicalizes onto the shared tier is dropped. Driven with
/// `home: None` so the canonical comparison is the only thing that can exclude
/// the candidate.
#[test]
fn repo_skills_dirs_drops_a_candidate_that_canonicalizes_to_the_shared_tier() {
    let temp = tempfile::tempdir().expect("tempdir");
    let shared = temp.path().join(".agents").join("skills");
    std::fs::create_dir_all(&shared).expect("create shared scope");
    let cwd = temp.path().join("some").join("repo");
    std::fs::create_dir_all(&cwd).expect("create cwd");

    let dirs = repo_skills_dirs_within(&cwd, None, &shared);

    assert!(
        !dirs
            .iter()
            .any(|d| std::fs::canonicalize(d).ok() == std::fs::canonicalize(&shared).ok()),
        "a candidate resolving onto the shared tier must be dropped: {dirs:?}"
    );
}

/// The real entry point, over a temp cwd: no repo root it returns may ever be
/// the shared tier, and a tree with no `.agents/skills` yields nothing from
/// inside the fixture.
#[test]
fn repo_skills_dirs_never_returns_the_shared_skills_dir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().join("plain").join("project");
    std::fs::create_dir_all(&cwd).expect("create cwd");

    let dirs = repo_skills_dirs(&cwd);
    let shared_canon = std::fs::canonicalize(shared_skills_dir()).ok();
    for dir in &dirs {
        assert_ne!(
            std::fs::canonicalize(dir).ok(),
            shared_canon,
            "repo_skills_dirs returned the shared tier: {dir:?}"
        );
    }
    assert!(
        !dirs.iter().any(|d| d.starts_with(temp.path())),
        "a tree with no .agents/skills yields no repo roots: {dirs:?}"
    );
}

#[test]
fn repo_skills_dirs_is_empty_for_a_missing_cwd() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing = temp.path().join("does-not-exist").join("deeper");

    // Never panics, and the missing directory itself contributes nothing.
    let dirs = repo_skills_dirs(&missing);
    assert!(
        !dirs.iter().any(|d| d.starts_with(temp.path())),
        "a missing cwd must not conjure a repo root: {dirs:?}"
    );
}

// ── precedence: project < repo < user ───────────────────────────────────────

#[test]
fn repo_scope_beats_a_project_scope_of_the_same_name() {
    let fx = Fixture::new();
    let project_skills = fx.projects.join("proj-a").join("skills");
    write_skill(
        &project_skills,
        "precedence-probe",
        &skill_md("precedence-probe", "from project", "project body"),
    );
    write_skill(
        &fx.repo_skills,
        "precedence-probe",
        &skill_md("precedence-probe", "from repo", "repo body"),
    );

    let skills = fx.load_with_repo();
    let probe = skills
        .iter()
        .find(|s| s.name == "precedence-probe")
        .expect("precedence-probe must resolve");
    assert_eq!(
        probe.description, "from repo",
        "the repo tier sits above the project tier"
    );
}

#[test]
fn user_overlay_still_beats_a_repo_scope_of_the_same_name() {
    let fx = Fixture::new();
    write_skill(
        &fx.repo_skills,
        "user-beats-repo",
        &skill_md("user-beats-repo", "from repo", "repo body"),
    );

    // With only the repo scope, the repo copy is what loads.
    let skills = fx.load_with_repo();
    let probe = skills
        .iter()
        .find(|s| s.name == "user-beats-repo")
        .expect("repo skill must load");
    assert_eq!(probe.description, "from repo");

    // Add the same name to the user profile overlay: the operator's own copy
    // must win — a checkout may never shadow the profile.
    write_skill(
        &fx.user,
        "user-beats-repo",
        &skill_md("user-beats-repo", "from user", "user body"),
    );
    let skills = fx.load_with_repo();
    let probe = skills
        .iter()
        .find(|s| s.name == "user-beats-repo")
        .expect("user skill must resolve");
    assert_eq!(
        probe.description, "from user",
        "the user profile overlay must outrank a repo scope (D3: repo < user)"
    );
}

// ── load_all_skills_for_cwd stays a real catalog ────────────────────────────

#[test]
fn load_all_skills_for_cwd_returns_a_catalog_for_a_temp_cwd() {
    // Hermetic since #1336: the compiled-in tier that used to guarantee a
    // non-empty catalog is gone, so the profile home is redirected at a
    // throwaway dir and the repo tier is seeded in the cwd under test. What is
    // pinned is the same property as before — the cwd-aware loader returns a
    // real catalog that includes the repo scope — without depending on what
    // this box happens to have in `~/.opencrabs/skills/`.
    let home = tempfile::tempdir().expect("tempdir");
    let cwd_temp = tempfile::tempdir().expect("tempdir");
    let cwd = cwd_temp.path().join("repo");
    write_skill(
        &cwd.join(".agents").join("skills"),
        "cwd-probe",
        &skill_md("cwd-probe", "lives in the cwd repo", "Repo body."),
    );

    let skills = crate::config::profile::with_home_override(home.path().to_path_buf(), || {
        load_all_skills_for_cwd(&cwd)
    });

    assert!(
        skills.iter().any(|s| s.name == "cwd-probe"),
        "load_all_skills_for_cwd must surface the cwd's repo tier, got: {:?}",
        skills.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert!(skills.iter().all(|s| !s.name.is_empty()));
}
