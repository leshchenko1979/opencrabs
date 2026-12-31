//! Tests for issue #1314 step 5: path-qualified skill identity.
//!
//! Step 4 made the repo tier load. It was still keyed by frontmatter name
//! alone, so the catalog was one flat `BTreeMap<String, Skill>` and a second
//! repository carrying the same skill name destroyed the first copy — eleven
//! colliding names were measured across the eight repositories on the box.
//!
//! The contract pinned here:
//!
//! 1. **Two repositories' copies of one name both survive** and both are
//!    addressable: the bare slug picks the repository governing the session,
//!    `<repo-dir-name>/<slug>` picks the far one. Two checkouts are peers, not
//!    a precedence relation, so collapsing them at load time is the defect.
//! 2. **A skill whose directory name differs from its frontmatter `name`
//!    resolves under BOTH spellings** — in the catalog and on the on-disk
//!    lookup leg. Those two legs disagreed: `Skill::parse` takes the name from
//!    frontmatter, `resolve_skill_dir` searched by directory name.
//! 3. **The D3 ladder is unchanged**: user > repo > project > shared.
//!    Identity keys were added around the precedence, not instead of it. The
//!    shared tier is the floor since #1336 removed the compiled-in one.
//!
//! Every case drives `load_skills_from_scopes` / `skill_dir_in_scope` against
//! `tempfile::tempdir()` fixtures. Nothing here reads the live box's
//! `~/.opencrabs/skills/`, whose 63 entries are not a fixture.

use crate::brain::skills::{
    Skill, SkillSource, find_in, load_skills_from_scopes, skill_dir_in_scope,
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

/// Three throwaway name-shadowed scopes plus as many repo roots as a test asks for.
struct Fixture {
    temp: tempfile::TempDir,
    shared: PathBuf,
    projects: PathBuf,
    user: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let shared = temp.path().join("shared");
        let projects = temp.path().join("projects");
        let user = temp.path().join("user");
        for dir in [&shared, &projects, &user] {
            std::fs::create_dir_all(dir).expect("create scope dir");
        }
        Self {
            temp,
            shared,
            projects,
            user,
        }
    }

    /// Create `<temp>/<repo_name>/.agents/skills` and return the skills dir.
    fn repo_skills(&self, repo_name: &str) -> PathBuf {
        let dir = self
            .temp
            .path()
            .join(repo_name)
            .join(".agents")
            .join("skills");
        std::fs::create_dir_all(&dir).expect("create repo skills dir");
        dir
    }

    fn load(&self, repo_roots: &[PathBuf]) -> Vec<Skill> {
        load_skills_from_scopes(&self.shared, &self.projects, &self.user, repo_roots)
    }
}

// ── (1) two repositories carrying the same name both survive ────────────────

/// The reported defect, inverted. Two checkouts both ship `docx`; before
/// step 5 the near one's insert overwrote the far one and which survived was
/// an accident of walk order. Both must be present, both addressable.
#[test]
fn two_repos_carrying_the_same_skill_name_both_survive_and_are_addressable() {
    let fx = Fixture::new();
    let near = fx.repo_skills("miidas-template");
    let far = fx.repo_skills("redevest-ai");

    write_skill(&near, "docx", &skill_md("docx", "near copy", "NEAR-BODY"));
    write_skill(&far, "docx", &skill_md("docx", "far copy", "FAR-BODY"));

    // `repo_roots` is nearest-first, exactly as `repo_skills_dirs` yields it.
    let skills = fx.load(&[near.clone(), far.clone()]);

    let copies: Vec<&Skill> = skills.iter().filter(|s| s.name == "docx").collect();
    assert_eq!(
        copies.len(),
        2,
        "both repositories' `docx` must survive the merge, got: {:?}",
        copies
            .iter()
            .map(|s| (&s.origin, s.description.clone()))
            .collect::<Vec<_>>()
    );
    assert!(
        copies.iter().all(|s| s.source == SkillSource::Repo),
        "a repo-scope skill must be tagged Repo: {:?}",
        copies.iter().map(|s| s.source).collect::<Vec<_>>()
    );
    assert_ne!(
        copies[0].origin, copies[1].origin,
        "the two copies must keep distinct origins — origin IS their identity"
    );

    // Bare slug: the nearest repository governs the session.
    let bare = find_in(&skills, "docx").expect("bare `docx` must resolve");
    assert_eq!(
        bare.body, "NEAR-BODY",
        "a bare slug picks the nearest ancestor's copy"
    );

    // Qualified address: the far copy is reachable, which is what makes
    // "both are addressable" true rather than merely "both are loaded".
    let qualified = find_in(&skills, "redevest-ai/docx")
        .expect("the far copy must be addressable by <repo-dir-name>/<slug>");
    assert_eq!(qualified.body, "FAR-BODY");

    let near_qualified = find_in(&skills, "miidas-template/docx")
        .expect("the near copy keeps its own qualified address too");
    assert_eq!(near_qualified.body, "NEAR-BODY");

    // The two addresses are different skills, not one skill twice.
    assert_ne!(
        find_in(&skills, "miidas-template/docx").map(|s| s.origin.clone()),
        find_in(&skills, "redevest-ai/docx").map(|s| s.origin.clone()),
        "the qualified addresses must select different copies"
    );
}

/// A qualified address that names no repository resolves to nothing rather
/// than silently falling back to the bare slug.
#[test]
fn an_unknown_repository_qualifier_does_not_fall_back_to_the_bare_slug() {
    let fx = Fixture::new();
    let repo = fx.repo_skills("only-repo");
    write_skill(&repo, "docx", &skill_md("docx", "the only copy", "BODY"));

    let skills = fx.load(&[repo]);

    assert!(find_in(&skills, "nobody/docx").is_none());
    // `nonexistent-qualifier/canarya` is structurally `owner/slug`; the bare
    // slug must not be silently substituted for it.
    assert!(find_in(&skills, "docx").is_some());
}

// ── (2) dir-name vs frontmatter-name disagreement resolves BOTH ways ───────

/// The five skills measured on this box whose directory name and frontmatter
/// `name` disagree. Each must resolve under both spellings.
///
/// The failure this pins was a split identity: `Skill::parse` lists the skill
/// under its frontmatter name, so `resolve_skill("ai-antispam")` — the
/// directory spelling — missed the catalog entirely; and `resolve_skill_dir`
/// searched by directory name, so `resolve_skill_dir("ai-antispam-factory")` —
/// the frontmatter spelling — missed the disk. A slash that resolved on one
/// leg resolved to nothing on the other.
///
/// The fifth pair (`joke` → `joke-lab`) was found by `oc-skill validate`
/// rather than by the eleven-name collision count: it lives in the default
/// profile's `~/.opencrabs/skills/`, not in the ops profile, so a scan of one
/// tree missed it. A count of what one scope holds is not a bound on the box.
#[test]
fn a_skill_whose_directory_and_frontmatter_names_disagree_resolves_under_both() {
    // (directory name, frontmatter name) — measured on the box, 2026-12-29.
    let pairs = [
        ("ai-antispam", "ai-antispam-factory"),
        ("kostja94-marketing-skills", "marketing-seo-skills"),
        ("miidas", "miidas-factory"),
        ("inferhub", "inferhub-watch-hq"),
        ("joke", "joke-lab"),
    ];

    for (dir_name, fm_name) in pairs {
        let fx = Fixture::new();
        // The user profile scope is where these live on the box.
        write_skill(
            &fx.user,
            dir_name,
            &skill_md(fm_name, &format!("{fm_name} description"), "BODY"),
        );

        let skills = fx.load(&[]);

        // Catalog leg: BOTH spellings reach the same skill.
        let by_dir = find_in(&skills, dir_name)
            .unwrap_or_else(|| panic!("catalogue must resolve `{dir_name}` by its DIRECTORY name"));
        let by_fm = find_in(&skills, fm_name).unwrap_or_else(|| {
            panic!("catalogue must resolve `{fm_name}` by its FRONTMATTER name")
        });
        assert_eq!(
            by_dir.origin, by_fm.origin,
            "both spellings must land on the same skill for `{dir_name}`"
        );
        assert_eq!(
            by_dir.dir_name, dir_name,
            "the directory name must be recorded beside the frontmatter name"
        );
        assert_eq!(
            by_dir.name, fm_name,
            "the catalogued name is the frontmatter one"
        );
        assert!(
            by_dir.answers_to(dir_name) && by_dir.answers_to(fm_name),
            "a skill answers to both its directory and frontmatter spellings"
        );

        // Disk leg: the same two spellings, by the same rule.
        let on_disk = skill_dir_in_scope(&fx.user, dir_name)
            .unwrap_or_else(|| panic!("disk lookup must resolve `{dir_name}` by DIRECTORY name"));
        assert_eq!(
            on_disk, by_dir.origin,
            "the disk leg and the catalog leg must name the same directory for `{dir_name}`"
        );
        let on_disk_by_fm = skill_dir_in_scope(&fx.user, fm_name)
            .unwrap_or_else(|| panic!("disk lookup must resolve `{fm_name}` by FRONTMATTER name"));
        assert_eq!(
            on_disk_by_fm, by_dir.origin,
            "the frontmatter spelling must reach the same directory on disk: this is the \
             leg that used to disagree with the catalog"
        );
    }
}

/// The common case — directory and frontmatter agree — still costs one hit and
/// resolves identically on both legs.
#[test]
fn a_matching_directory_and_frontmatter_name_is_unambiguous() {
    let fx = Fixture::new();
    write_skill(
        &fx.user,
        "plain-skill",
        &skill_md("plain-skill", "plain", "BODY"),
    );

    let skills = fx.load(&[]);
    let found = find_in(&skills, "plain-skill").expect("plain skill must resolve");
    assert_eq!(found.dir_name, found.name);
    assert_eq!(
        skill_dir_in_scope(&fx.user, "plain-skill"),
        Some(found.origin.clone())
    );
}

/// A `Skill` parsed without a path has an empty `origin` and therefore no
/// qualified address — the `None` branch a repo copy must never take.
///
/// Until #1336 this case was pinned with a compiled-in skill, which was the
/// only `Skill` that genuinely had no directory. The tier is gone; the
/// invariant is not, and it now pins `Skill::parse`'s documented defaults
/// instead of a table that no longer exists.
#[test]
fn a_pathless_parsed_skill_has_an_empty_origin_and_no_qualified_address() {
    let raw = skill_md("no-dir-skill", "parsed without a path", "BODY");
    let skill =
        Skill::parse("no-dir-skill", &raw, SkillSource::User).expect("the fixture skill parses");

    assert!(
        skill.origin.as_os_str().is_empty(),
        "a pathless parse has no on-disk directory: {:?}",
        skill.origin
    );
    assert_eq!(
        skill.qualified_name(),
        None,
        "a pathless skill must not invent a repository qualifier"
    );
    assert_eq!(
        skill.dir_name, skill.name,
        "the caller's name is both the directory spelling and the frontmatter name"
    );
}

// ── (3) the D3 ladder, pinned end to end ───────────────────────────────────

/// D3: user > repo > project > shared. The identity keys were added around
/// this ladder, not in place of it, so each rung is asserted by adding the
/// next-higher scope's copy of ONE name and watching the winner change.
///
/// The floor is the shared tier: #1336 removed the compiled-in tier that used
/// to sit beneath it, so rung 1 is a fixture like every other rung.
#[test]
fn d3_precedence_is_user_over_repo_over_project_over_shared() {
    let fx = Fixture::new();
    const NAME: &str = "ladder-probe";

    // Rung 1: shared only — the floor.
    write_skill(
        &fx.shared,
        NAME,
        &skill_md(NAME, "from shared", "SHARED-BODY"),
    );
    let skills = fx.load(&[]);
    let found = find_in(&skills, NAME).expect("the shared copy must resolve");
    assert_eq!(found.source, SkillSource::Shared, "shared is the floor");
    assert_eq!(found.body, "SHARED-BODY");

    // Rung 2: project beats shared.
    let project_skills = fx.projects.join("proj-a").join("skills");
    write_skill(
        &project_skills,
        NAME,
        &skill_md(NAME, "from project", "PROJECT-BODY"),
    );
    let skills = fx.load(&[]);
    let found = find_in(&skills, NAME).expect("project copy must resolve");
    assert_eq!(found.source, SkillSource::User);
    assert_eq!(found.body, "PROJECT-BODY", "project outranks shared");

    // Rung 3: repo beats project.
    let repo = fx.repo_skills("a-repo");
    write_skill(&repo, NAME, &skill_md(NAME, "from repo", "REPO-BODY"));
    // `from_ref` rather than `&[repo.clone()]`: clippy's
    // `cloned_ref_to_slice_refs` is denied under `-D warnings`, and the clone
    // was pointless anyway — the slice borrows the same root rung 4 re-uses.
    let skills = fx.load(std::slice::from_ref(&repo));
    let found = find_in(&skills, NAME).expect("repo copy must resolve");
    assert_eq!(found.source, SkillSource::Repo);
    assert_eq!(found.body, "REPO-BODY", "repo outranks project");
    assert_eq!(
        skills.iter().filter(|s| s.name == NAME).count(),
        1,
        "a higher tier's copy SHADOWS the lower one — the name-shadow rule is \
         still in force, only the repo-vs-repo key changed"
    );

    // Rung 4: user beats repo — the rung the trust gate (step 6) depends on,
    // because a checked-out repository must never outrank the profile the
    // operator owns.
    write_skill(&fx.user, NAME, &skill_md(NAME, "from user", "USER-BODY"));
    let skills = fx.load(&[repo]);
    let found = find_in(&skills, NAME).expect("user copy must resolve");
    assert_eq!(found.source, SkillSource::User);
    assert_eq!(found.body, "USER-BODY", "user outranks repo");
    assert_eq!(
        skills.iter().filter(|s| s.name == NAME).count(),
        1,
        "the user overlay shadows the repo copy instead of sitting beside it"
    );
}

/// The one place the shadow rule deliberately does NOT apply: two repos. A
/// user overlay shadows both, but the two repos do not shadow each other.
#[test]
fn the_repo_tier_is_the_only_tier_that_does_not_shadow_itself() {
    let fx = Fixture::new();
    let a = fx.repo_skills("repo-a");
    let b = fx.repo_skills("repo-b");
    write_skill(&a, "twin", &skill_md("twin", "from a", "A-BODY"));
    write_skill(&b, "twin", &skill_md("twin", "from b", "B-BODY"));

    let skills = fx.load(&[a.clone(), b.clone()]);
    assert_eq!(
        skills.iter().filter(|s| s.name == "twin").count(),
        2,
        "two checkouts are peers: neither shadows the other"
    );

    // But a shared copy is shadowed by the repo tier, exactly as before.
    write_skill(
        &fx.shared,
        "twin",
        &skill_md("twin", "from shared", "SHARED"),
    );
    let skills = fx.load(&[a, b]);
    assert_eq!(
        skills.iter().filter(|s| s.name == "twin").count(),
        2,
        "the shared copy is shadowed by the repo tier, leaving only the two repos"
    );
    assert!(
        skills
            .iter()
            .filter(|s| s.name == "twin")
            .all(|s| s.source == SkillSource::Repo)
    );
}
