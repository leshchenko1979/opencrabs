//! Tests for issue #1318: the skill-glob gate must SEE the repo tier.
//!
//! `skills_with_globs()` was the gate's working set, and it called the zero-arg
//! `load_all_skills()` — which passes **no repo roots** — so a skill checked in
//! at `<repo>/.agents/skills/<name>/` could declare `globs:` and never gate a
//! tool call, even though `check()` already had the session's `cwd` in hand.
//! Two further defects rode along: the 60s globs cache keyed on the profile
//! home alone (so a set built for one checkout's tree was a stale answer for the
//! next), and the SEEN leg asked about the BARE name while the ACTIVE leg was
//! already path-qualified — so reading repo A's copy pre-satisfied repo B's.
//!
//! The contract pinned here:
//!
//! 1. **A repo-tier glob blocks a matching call from that repository's cwd**,
//!    the refusal arms the key the retry reads, and it names the copy that
//!    matched (that copy's own `SKILL.md`, not a same-named skill re-resolved
//!    from the display name).
//! 2. **A same-named skill in a second repository is NOT pre-satisfied** — not
//!    by the bare slug, not by the other repository's qualified key.
//! 3. **`skills_with_globs()` still serves the profile tier** and never carries
//!    the repo tier; the cache is keyed per `(home, cwd)`, so two repositories
//!    never get each other's answer.
//! 4. **The trust gate still withholds** — widening the gate's working set is
//!    not a way for an ungranted repository to enforce a skill on the operator.
//! 5. **The record side writes the key the gate reads** — a read of a repo
//!    copy records `<repo-dir-name>/<dir>`, while the name-shadowed tiers keep
//!    the bare slug.
//!
//! Every case drives the real `check()` / `skills_with_globs_for_cwd` against
//! `tempfile::tempdir()` fixtures under `with_home_override`, so the live
//! profile is never touched. `headless` is passed `false` explicitly: `check()`
//! fails open on a headless surface (#405), so a headless probe proves nothing.

use serde_json::json;
use uuid::Uuid;

use crate::brain::skill_trust::grant_repo_skill;
use crate::brain::skills::{
    Skill, SkillSource, load_all_skills_for_cwd, shared_skills_dir, skills_with_globs,
    skills_with_globs_for_cwd,
};
use crate::brain::tools::seen_skills::{mark_seen, skill_key_from_path};
use crate::brain::tools::skill_gate::{GateVerdict, check};
use crate::config::profile::with_home_override;
use std::path::{Path, PathBuf};

/// A `SKILL.md` blob with valid frontmatter and one `globs:` line.
fn skill_md(name: &str, globs: &[&str]) -> String {
    format!(
        "---\nname: {name}\ndescription: gated\nglobs: {}\n---\nBODY-{name}\n",
        globs.join(", ")
    )
}

/// A throwaway profile home plus two throwaway repositories beside it.
struct Fixture {
    temp: tempfile::TempDir,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("profile-home");
        std::fs::create_dir_all(&home).expect("create profile home");
        for repo in ["repo-a", "repo-b"] {
            std::fs::create_dir_all(temp.path().join(repo)).expect("create repo dir");
        }
        Self { temp, home }
    }

    /// The root of the throwaway repository `name` — the directory that becomes
    /// the `<repo-dir-name>` half of the qualified skill key.
    fn repo(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    /// Write `<repo>/.agents/skills/<dir>/SKILL.md`, returning that path.
    fn repo_skill(&self, repo_name: &str, dir: &str, content: &str) -> PathBuf {
        let dir_path = self
            .repo(repo_name)
            .join(".agents")
            .join("skills")
            .join(dir);
        std::fs::create_dir_all(&dir_path).expect("create repo skill dir");
        let file = dir_path.join("SKILL.md");
        std::fs::write(&file, content).expect("write repo SKILL.md");
        file
    }

    /// A session working directory inside the repository `repo_name`, created on
    /// disk (the repo walk only yields scopes under a cwd that exists).
    fn cwd_in(&self, repo_name: &str) -> PathBuf {
        let cwd = self.repo(repo_name).join("src");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        cwd
    }

    /// Grant the repo-tier skill whose directory is `dir` for the catalog
    /// governing `cwd`: read the catalog the loader builds, then record the
    /// grant in this fixture's trust store. Returns the granted copy.
    fn grant(&self, cwd: &Path, dir: &str) -> Skill {
        let home = self.home.clone();
        with_home_override(home, || {
            let skill = load_all_skills_for_cwd(cwd)
                .into_iter()
                .find(|s| s.source == SkillSource::Repo && s.dir_name == dir)
                .unwrap_or_else(|| panic!("repo-tier skill '{dir}' must load for the cwd"));
            grant_repo_skill(&skill).expect("grant must be recorded");
            skill
        })
    }

    /// Run `f` with `opencrabs_home()` pointed at this fixture's profile home.
    fn with_home<T>(&self, f: impl FnOnce() -> T) -> T {
        with_home_override(self.home.clone(), f)
    }
}

/// The input a `write_file` call would carry for `path`.
fn write_input(path: &Path) -> serde_json::Value {
    json!({"path": path.display().to_string(), "content": "x"})
}

// ── 1. a repo-tier glob blocks a call from that repository ─────────────────

#[test]
fn repo_tier_glob_blocks_a_matching_call_from_that_repo() {
    let fx = Fixture::new();
    let skill_file = fx.repo_skill(
        "repo-a",
        "docx-probe-1318",
        &skill_md("docx-probe-1318", &["**/docx-report/**"]),
    );
    let cwd = fx.cwd_in("repo-a");
    fx.grant(&cwd, "docx-probe-1318");

    fx.with_home(|| {
        crate::brain::skills::invalidate_globs_cache();
        let session = Uuid::new_v4();
        let target = cwd.join("docx-report").join("out.md");
        let input = write_input(&target);

        let verdict = check(session, "write_file", &input, &cwd, true, false);
        let GateVerdict::Block {
            skill,
            seen_key,
            source_path,
            matched_path,
            globs,
        } = verdict
        else {
            panic!("a repo-tier glob must block, got {verdict:?}");
        };
        assert_eq!(skill, "docx-probe-1318");
        // The refusal arms the QUALIFIED key — the same key the record side
        // writes for this copy.
        assert_eq!(seen_key, "repo-a/docx-probe-1318");
        assert_eq!(seen_key, skill_key_from_path(&skill_file).unwrap());
        // The notice points at the copy that matched (its own SKILL.md), not at
        // a same-named skill re-resolved from the display name.
        assert_eq!(source_path, Some(skill_file.clone()));
        assert_eq!(globs, vec!["**/docx-report/**".to_string()]);
        assert!(
            matched_path.ends_with("docx-report/out.md"),
            "matched_path must name the candidate, got {matched_path}"
        );

        // B1: arming the key the refusal named makes the identical retry pass.
        mark_seen(session, &seen_key);
        assert!(
            matches!(
                check(session, "write_file", &input, &cwd, true, false),
                GateVerdict::Pass
            ),
            "the identical retry must pass once the armed key is recorded"
        );
    });
}

/// A repo copy whose frontmatter `name` differs from its directory is keyed
/// under BOTH qualified spellings: the two writers disagree about the bare
/// spelling (`load_brain_file` records `name`, `read_file` the directory), so
/// they must not disagree about the qualified one either.
#[test]
fn repo_copy_is_keyed_qualified_on_both_spellings() {
    let fx = Fixture::new();
    fx.repo_skill(
        "repo-a",
        "docx-dir-probe",
        &skill_md("docx-name-probe", &["**/docx-report/**"]),
    );
    let cwd = fx.cwd_in("repo-a");
    let skill = fx.grant(&cwd, "docx-dir-probe");
    assert_eq!(
        skill.registry_keys(),
        vec![
            "repo-a/docx-name-probe".to_string(),
            "repo-a/docx-dir-probe".to_string()
        ]
    );
    assert_eq!(skill.registry_key(), "repo-a/docx-name-probe");
}

// ── 2. a same-named skill in a second repository is not pre-satisfied ──────

#[test]
fn same_named_skill_in_a_second_repo_is_not_pre_satisfied() {
    let fx = Fixture::new();
    fx.repo_skill(
        "repo-a",
        "docx-probe-1318",
        &skill_md("docx-probe-1318", &["**/docx-report/**"]),
    );
    fx.repo_skill(
        "repo-b",
        "docx-probe-1318",
        &skill_md("docx-probe-1318", &["**/docx-report/**"]),
    );
    let cwd_a = fx.cwd_in("repo-a");
    let cwd_b = fx.cwd_in("repo-b");
    fx.grant(&cwd_a, "docx-probe-1318");
    fx.grant(&cwd_b, "docx-probe-1318");

    fx.with_home(|| {
        crate::brain::skills::invalidate_globs_cache();
        // Each cwd gets its OWN repository's copy — the cache is keyed per
        // (home, cwd), so one checkout's answer never serves the other's.
        let for_a = skills_with_globs_for_cwd(&cwd_a);
        let for_b = skills_with_globs_for_cwd(&cwd_b);
        assert!(
            for_a
                .iter()
                .any(|s| s.name == "docx-probe-1318" && s.origin.starts_with(fx.repo("repo-a"))),
            "cwd A must see repo A's copy, got {:?}",
            for_a.iter().map(|s| &s.origin).collect::<Vec<_>>()
        );
        assert!(
            for_b
                .iter()
                .any(|s| s.name == "docx-probe-1318" && s.origin.starts_with(fx.repo("repo-b"))),
            "cwd B must see repo B's copy, got {:?}",
            for_b.iter().map(|s| &s.origin).collect::<Vec<_>>()
        );
        assert!(
            !for_a
                .iter()
                .any(|s| s.origin.starts_with(fx.repo("repo-b"))),
            "repo B's copy must not leak into repo A's working set"
        );

        let session = Uuid::new_v4();
        let input_a = write_input(&cwd_a.join("docx-report").join("out.md"));
        let input_b = write_input(&cwd_b.join("docx-report").join("out.md"));

        // Repo A's copy is read, under its qualified key — and a stale BARE
        // entry (what a pre-#1318 writer left behind) is planted beside it.
        mark_seen(session, "repo-a/docx-probe-1318");
        mark_seen(session, "docx-probe-1318");

        assert!(
            matches!(
                check(session, "write_file", &input_a, &cwd_a, true, false),
                GateVerdict::Pass
            ),
            "repo A's own copy was read, so its call must pass"
        );
        let verdict = check(session, "write_file", &input_b, &cwd_b, true, false);
        let GateVerdict::Block { seen_key, .. } = verdict else {
            panic!("repo A's read must NOT pre-satisfy repo B, got {verdict:?}");
        };
        assert_eq!(seen_key, "repo-b/docx-probe-1318");

        // Reading repo B's copy under its own key does satisfy it.
        mark_seen(session, &seen_key);
        assert!(
            matches!(
                check(session, "write_file", &input_b, &cwd_b, true, false),
                GateVerdict::Pass
            ),
            "repo B's own copy, once read, must pass"
        );
    });
}

// ── 3. the zero-arg form still works; the caches stay separate ─────────────

#[test]
fn zero_arg_globs_set_keeps_the_profile_tier_and_never_the_repo_tier() {
    let fx = Fixture::new();
    fx.repo_skill(
        "repo-a",
        "docx-probe-1318",
        &skill_md("docx-probe-1318", &["**/docx-report/**"]),
    );
    // A profile-tier skill: the zero-arg set exists for exactly this tier.
    let profile_dir = fx.home.join("skills").join("prof-probe-1318");
    std::fs::create_dir_all(&profile_dir).expect("profile skill dir");
    std::fs::write(
        profile_dir.join("SKILL.md"),
        skill_md("prof-probe-1318", &["**/prof-probe/**"]),
    )
    .expect("write profile SKILL.md");

    let cwd = fx.cwd_in("repo-a");
    fx.grant(&cwd, "docx-probe-1318");

    fx.with_home(|| {
        crate::brain::skills::invalidate_globs_cache();

        let zero_arg: Vec<String> = skills_with_globs().into_iter().map(|s| s.name).collect();
        assert!(
            zero_arg.contains(&"prof-probe-1318".to_string()),
            "the zero-arg form must keep serving the profile tier: {zero_arg:?}"
        );
        assert!(
            !zero_arg.contains(&"docx-probe-1318".to_string()),
            "the zero-arg form has no cwd, so the repo tier must be absent: {zero_arg:?}"
        );

        // The cwd-scoped form carries BOTH — and the cache entry for the
        // zero-arg lookup is not the answer for the cwd-scoped one.
        let scoped: Vec<String> = skills_with_globs_for_cwd(&cwd)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(
            scoped.contains(&"prof-probe-1318".to_string()),
            "{scoped:?}"
        );
        assert!(
            scoped.contains(&"docx-probe-1318".to_string()),
            "{scoped:?}"
        );
    });
}

// ── 4. the trust gate still withholds ──────────────────────────────────────

#[test]
fn ungranted_repo_skill_does_not_gate() {
    let fx = Fixture::new();
    fx.repo_skill(
        "repo-a",
        "docx-probe-1318",
        &skill_md("docx-probe-1318", &["**/docx-report/**"]),
    );
    let cwd = fx.cwd_in("repo-a");
    // No grant: this repository has never been approved.

    fx.with_home(|| {
        crate::brain::skills::invalidate_globs_cache();
        let scoped: Vec<String> = skills_with_globs_for_cwd(&cwd)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(
            !scoped.contains(&"docx-probe-1318".to_string()),
            "a withheld repo skill must not enter the gate's working set: {scoped:?}"
        );

        let session = Uuid::new_v4();
        let input = write_input(&cwd.join("docx-report").join("out.md"));
        assert!(
            matches!(
                check(session, "write_file", &input, &cwd, true, false),
                GateVerdict::Pass
            ),
            "a withheld repo skill must not block a tool call"
        );
    });
}

// ── 5. the record side writes the key the gate reads ───────────────────────

#[test]
fn path_key_is_qualified_for_a_repo_copy_and_bare_elsewhere() {
    // Repo tier: `<repo>/.agents/skills/<dir>/SKILL.md` → `<repo-dir>/<dir>`.
    assert_eq!(
        skill_key_from_path(Path::new(
            "/work/repo-a/.agents/skills/docx-probe-1318/SKILL.md"
        )),
        Some("repo-a/docx-probe-1318".to_string())
    );
    // Profile tier keeps the bare slug.
    assert_eq!(
        skill_key_from_path(Path::new(
            "/home/u/.opencrabs/profiles/ops/skills/docx-probe-1318/SKILL.md"
        )),
        Some("docx-probe-1318".to_string())
    );
    // The shared tier has the same `.agents/skills` shape as a repository but is
    // name-shadowed, so it keeps its bare slug — otherwise a read of a shared
    // skill would record `root/<slug>` while that copy's registry keys are
    // bare, and the gate would refuse a body the session had just read.
    let shared_file = shared_skills_dir().join("docx-probe-1318").join("SKILL.md");
    assert_eq!(
        skill_key_from_path(&shared_file),
        Some("docx-probe-1318".to_string())
    );
    // Non-skill paths yield nothing at all.
    assert_eq!(
        skill_key_from_path(Path::new("/work/repo-a/README.md")),
        None
    );
}

/// The path-derived key and the loaded copy's qualified key are the SAME string
/// for a real repo skill — the property that keeps the record side and the gate
/// side on one key rather than two independent derivations.
#[test]
fn repo_copy_qualified_key_equals_the_path_key() {
    let fx = Fixture::new();
    let file = fx.repo_skill(
        "repo-a",
        "docx-probe-1318",
        &skill_md("docx-probe-1318", &["**/x/**"]),
    );
    let cwd = fx.cwd_in("repo-a");
    let skill = fx.grant(&cwd, "docx-probe-1318");
    assert_eq!(
        skill.registry_key(),
        skill_key_from_path(&file).expect("a repo SKILL.md path must yield a key")
    );
}
