//! #1335 — a tool name written into a compaction manifest's `active_skills`
//! must not become a phantom active skill.
//!
//! Measured before the fix: `session_seen_skills` held rows for `bash`,
//! `edit_file`, `grep`, `gh`, `read_file`, `write_file`, each `active = 1`, all
//! stamped `2026-12-29 21:33:26` on one session. `active_skills_for_session`
//! therefore returned tool names, they entered the re-injection set and the
//! compaction inventory — and they can never inject a body.
//!
//! Two doors, two rules:
//!
//! - USER door [`AgentService::register_active_skill`] — PERMISSIVE (#856). A
//!   person typing `/whatever` mid-compaction must not break the turn.
//! - MACHINE door [`AgentService::register_manifest_active_skill`] — VALIDATING.
//!   The manifest is summariser output and nothing constrains it.
//!
//! The third test covers the one-off cleanup of rows already contaminated
//! ([`seen_skills::retire_non_skill_rows`]), which runs at boot from
//! `hydrate_from_db`. It DELETES the contaminated row rather than setting
//! `active = 0`: the SEEN half of a deactivated row is promoted back to ACTIVE
//! by `promote_seen_to_active` at the next compaction, and the inventory stamp
//! reads active ∪ seen, so `active = 0` alone would not hold.

use crate::brain::agent::service::AgentService;
use crate::brain::provider::Provider;
use crate::brain::tools::seen_skills;
use crate::db::Database;
use crate::db::repository::SessionSkillsRepository;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use std::sync::Arc;
use uuid::Uuid;

async fn make_service() -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();
    let context = ServiceContext::new(pool);
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    AgentService::new_for_test(provider, context).await
}

async fn repo() -> (Database, SessionSkillsRepository) {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let r = SessionSkillsRepository::new(db.pool().clone());
    (db, r)
}

/// The manifest path is exactly `tool_loop.rs`'s apply: the summariser's
/// document is parsed, its `active_skills` list is walked, and each entry goes
/// through the machine door.
fn manifest_active_skills(summary: &str) -> Vec<String> {
    crate::brain::agent::service::context::resolve_context_manifest(summary).active_skills
}

/// (a) A non-resolving spec arriving FROM THE MANIFEST never reaches the active
/// registry — and, since `mark_active` is what persists the `active` column,
/// never reaches the DB either.
#[tokio::test]
async fn manifest_tool_name_never_becomes_an_active_skill() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();

    // The real shape: a summariser listing the tools it used under
    // `active_skills`. Every one of these six was measured in the table.
    let marker = "\
## 10. Context Manifest

```context-manifest
active_skills:
  - bash
  - edit_file
  - grep
  - gh
  - read_file
  - write_file
discard_skills: []
required_tools: []
```
";
    let specs = manifest_active_skills(marker);
    assert_eq!(
        specs.len(),
        6,
        "the manifest parser must hand all six specs to the apply leg, got: {specs:?}"
    );

    for spec in &specs {
        assert!(
            !svc.register_manifest_active_skill(sid, spec),
            "manifest spec {spec:?} resolves to no skill and must be refused"
        );
    }

    let active = svc.active_skills_for_session(sid);
    assert!(
        active.is_empty(),
        "no tool name may become an active skill, got: {active:?}"
    );
    assert!(
        !seen_skills::was_seen(sid, "bash"),
        "the SEEN registry is written by the same door — a refused spec must not \
         leave a seen row behind either"
    );
}

/// The door is not a blanket refusal: a spec that DOES resolve is still
/// recorded, so the manifest's legitimate work is untouched.
///
/// #1336 removed the compiled-in skill tier, so this used to name
/// `security-audit` and lean on the binary shipping it. The skill is now
/// seeded into a throwaway home: a real fixture proves the same path without
/// borrowing whatever the developer has installed.
#[tokio::test]
async fn manifest_real_skill_is_still_registered() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();

    let home = tempfile::tempdir().expect("temp home");
    let dir = home.path().join("skills").join("manifest-probe");
    std::fs::create_dir_all(&dir).expect("create skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: manifest-probe\ndescription: probe the manifest door\n---\n\nPROBE BODY.\n",
    )
    .expect("write seeded SKILL.md");

    let accepted =
        crate::config::profile::with_home_override_async(home.path().to_path_buf(), async {
            svc.register_manifest_active_skill(sid, "manifest-probe")
        })
        .await;

    assert!(
        accepted,
        "a skill that resolves must still be recorded by the manifest door"
    );
    let active = svc.active_skills_for_session(sid);
    assert!(
        active.contains("manifest-probe"),
        "expected the resolved skill to be active, got: {active:?}"
    );
}

/// (b) #856 is intact: the USER door stays permissive. A slash the user typed
/// that resolves to nothing does not fail the turn and is recorded anyway.
#[tokio::test]
async fn user_slash_that_resolves_to_nothing_is_still_permissive() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();

    // No panic, no early return — the same call the slash-command path makes.
    svc.register_active_skill(sid, "/not-a-skill");

    let active = svc.active_skills_for_session(sid);
    assert!(
        active.contains("not-a-skill"),
        "the user path must stay permissive (#856): recorded even though it \
         resolves to nothing, got: {active:?}"
    );
    assert!(
        seen_skills::was_seen(sid, "not-a-skill"),
        "the permissive door marks the slug SEEN as well"
    );
}

/// The two doors disagree on purpose, in one place, so a future edit that
/// collapses them into one fails here rather than silently re-opening either
/// defect (a phantom active skill, or a user slash breaking a turn).
#[tokio::test]
async fn the_two_doors_differ_on_the_same_slug() {
    let svc = make_service().await;
    let user_sid = Uuid::new_v4();
    let manifest_sid = Uuid::new_v4();

    svc.register_active_skill(user_sid, "definitely-not-a-skill");
    let accepted = svc.register_manifest_active_skill(manifest_sid, "definitely-not-a-skill");

    assert!(!accepted, "the manifest door must refuse it");
    assert!(
        svc.active_skills_for_session(user_sid)
            .contains("definitely-not-a-skill"),
        "the user door must accept it"
    );
    assert!(
        svc.active_skills_for_session(manifest_sid).is_empty(),
        "the manifest door must leave nothing behind"
    );
}

// ── (c) the one-off cleanup: idempotent, and only non-resolving slugs ───────

/// Rows in the shape `SessionSkillsRepository::all()` returns. The `resolves`
/// predicate stands in for the skill catalog so the pass is tested without a
/// filesystem — the same split `hydrate_from_rows` makes for the boot maths.
#[allow(clippy::type_complexity)]
fn rows_fixture(sid: Uuid) -> Vec<(Uuid, String, Option<i64>, bool, Option<i64>)> {
    vec![
        (sid, "bash".to_string(), Some(0), true, None),
        (sid, "edit_file".to_string(), Some(0), true, None),
        (sid, "security-audit".to_string(), Some(0), true, None),
        // A legacy aux key and a repo-tier qualified key: both carry a slash,
        // both name something real, and boot cannot tell either from a phantom.
        (
            sid,
            "opencrabs-dev/editor.md".to_string(),
            Some(0),
            true,
            None,
        ),
        (sid, "miidas-template/docx".to_string(), Some(0), true, None),
        // Seen-only row for a phantom: the cleanup is NOT scoped to the active
        // flag, because promotion would resurrect it, so this one goes too.
        (sid, "grep".to_string(), Some(0), false, None),
    ]
}

/// Only the bare, non-resolving slugs are selected. A resolving slug is never
/// touched, and neither is a slash-bearing key.
#[test]
fn cleanup_selects_only_bare_non_resolving_rows() {
    let sid = Uuid::new_v4();
    let rows = rows_fixture(sid);

    let retired = seen_skills::non_skill_rows(&rows, |slug| slug == "security-audit");

    assert_eq!(
        retired,
        vec![
            (sid, "bash".to_string()),
            (sid, "edit_file".to_string()),
            (sid, "grep".to_string()),
        ],
        "the three bare non-resolving slugs are selected — including the one parked \
         at active = 0, which promotion would resurrect — while the resolving skill \
         and both slash-bearing keys are left alone"
    );
}

/// The pass deletes the row and is IDEMPOTENT: a second run over the re-read
/// table retires nothing, because the first removed every row it selected.
#[tokio::test]
async fn cleanup_is_idempotent_and_only_touches_non_resolving_slugs() {
    let (_db, repo) = repo().await;
    let sid = Uuid::new_v4();

    // Seed the store exactly as the contaminated profile looked: active rows
    // for the six tool names, plus one real skill that must survive.
    for slug in [
        "bash",
        "edit_file",
        "grep",
        "gh",
        "read_file",
        "write_file",
        "security-audit",
    ] {
        repo.record(sid, slug, 0).await.expect("record");
        repo.set_active(sid, slug, true).await.expect("activate");
    }

    let resolves = |slug: &str| slug == "security-audit";

    let first =
        seen_skills::retire_non_skill_rows(&repo, &repo.all().await.expect("all"), resolves).await;
    assert_eq!(
        first.len(),
        6,
        "the six tool names are retired, got: {first:?}"
    );
    let retired_slugs: Vec<&str> = first.iter().map(|(_, s)| s.as_str()).collect();
    for tool in ["bash", "edit_file", "grep", "gh", "read_file", "write_file"] {
        assert!(
            retired_slugs.contains(&tool),
            "{tool} must be retired, got: {retired_slugs:?}"
        );
    }

    // The store agrees: the tool rows are GONE, the real skill is still there
    // and still active.
    let after_first = repo.all().await.expect("all after first pass");
    assert_eq!(
        after_first.len(),
        1,
        "only the resolving skill survives, got: {after_first:?}"
    );
    assert_eq!(after_first[0].1, "security-audit");
    assert!(after_first[0].3, "a resolving slug keeps its active flag");

    // Idempotent: re-running over the re-read table retires nothing.
    let second = seen_skills::retire_non_skill_rows(&repo, &after_first, resolves).await;
    assert!(
        second.is_empty(),
        "a second pass must retire nothing, got: {second:?}"
    );

    // And a third, for good measure — the pass must not oscillate.
    let third =
        seen_skills::retire_non_skill_rows(&repo, &repo.all().await.expect("all"), resolves).await;
    assert!(third.is_empty(), "still nothing on a third pass: {third:?}");

    // The surviving skill is still active AND still seen — the cleanup removes
    // only rows that name no skill.
    let final_rows = repo.all().await.expect("all final");
    let real = final_rows
        .iter()
        .find(|(_, slug, _, _, _)| slug == "security-audit")
        .expect("the real skill's row must still exist");
    assert!(real.3, "security-audit stays active");
}

/// An empty table (and a table with only resolving rows) is a no-op — the pass
/// runs on every boot, and most boots have nothing to retire.
#[tokio::test]
async fn cleanup_on_a_clean_table_is_a_no_op() {
    let (_db, repo) = repo().await;
    let sid = Uuid::new_v4();

    repo.record(sid, "security-audit", 0).await.expect("record");
    repo.set_active(sid, "security-audit", true)
        .await
        .expect("activate");

    let retired =
        seen_skills::retire_non_skill_rows(&repo, &repo.all().await.expect("all"), |slug| {
            slug == "security-audit"
        })
        .await;
    assert!(retired.is_empty(), "nothing to retire: {retired:?}");

    let rows = repo.all().await.expect("all");
    assert_eq!(rows.len(), 1, "the row is untouched: {rows:?}");
    assert!(
        rows.iter().all(|r| r.3),
        "the resolving row keeps its active flag: {rows:?}"
    );
}

/// The cleanup's invariant that the deleted-not-deactivated choice exists for:
/// a row left at `active = 0` would be promoted back to ACTIVE at the next
/// compaction boundary. Asserting the promotion here pins the REASON, so a
/// future refactor that weakens the cleanup to `set_active(false)` fails this
/// file rather than silently re-opening #1335.
#[tokio::test]
async fn a_deactivated_phantom_would_be_resurrected_by_promotion() {
    let sid = Uuid::new_v4();
    let slug = format!("bash-resurrect-probe-{}", Uuid::new_v4());

    // A seen-only row: exactly what `set_active(false)` would leave behind.
    seen_skills::mark_seen(sid, &slug);
    assert!(
        !seen_skills::active_for_session(sid).contains(&slug),
        "precondition: a seen-only slug is not active"
    );

    let promoted = seen_skills::promote_seen_to_active(sid);
    assert!(
        promoted.contains(&slug),
        "promotion lifts EVERY seen slug — this is why the cleanup deletes the row \
         instead of clearing the flag, got: {promoted:?}"
    );
    assert!(seen_skills::active_for_session(sid).contains(&slug));

    // Leave the process-wide registries as we found them for later tests.
    seen_skills::unmark_active(sid, &slug);
    seen_skills::unmark_seen(sid, &slug);
}
