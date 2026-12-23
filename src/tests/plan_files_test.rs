//! Tests for the shared session plan file store (`utils::plan_files`):
//! lifecycle state derivation, the durable pre-init Editing flag, the
//! legacy seven-status load map (with silent Completed archive and
//! Cancelled delete), canonical status strings on write, the design `.md`
//! scaffold, and the Editing markdown-to-description mirror.

use crate::config::profile::{home_for_profile, with_profile_home_async};
use crate::tui::plan::{PlanDocument, PlanStatus, PlanTask, TaskStatus, TaskType};
use crate::utils::plan_files::{
    PlanModeState, archive_dir, create_design_md, discard_plan, heal_completed_active_plan,
    is_plan_autonomy, is_pre_init_editing, label_value_is_present, load_plan,
    peek_plan_just_archived, plan_json_path, plan_md_path, plan_mode_state, pre_init_marker_path,
    save_plan, set_plan_autonomy, set_pre_init_editing, sync_md_to_json, template_section_warnings,
};
use uuid::Uuid;

/// Run `f` under a throwaway profile home so nothing touches the real
/// `~/.opencrabs/agents/session/`, then clean the profile dir up.
async fn in_temp_home<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let profile = format!("plan-files-test-{}", Uuid::new_v4());
    let out = with_profile_home_async(Some(&profile), f).await;
    let home = home_for_profile(Some(&profile));
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn task(order: usize, title: &str) -> PlanTask {
    PlanTask::new(order, title.to_string(), "desc".to_string(), TaskType::Edit)
}

async fn write_raw_plan(session_id: Uuid, status: &str, task_count: usize) {
    let mut plan = PlanDocument::new(session_id, "Legacy plan".to_string());
    for i in 0..task_count {
        plan.add_task(task(i + 1, &format!("t{}", i + 1)));
    }
    save_plan(&plan).await.unwrap();
    // Rewrite the status string raw, bypassing the canonical serializer.
    let path = plan_json_path(session_id).await;
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v["status"] = serde_json::Value::String(status.to_string());
    std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
}

#[tokio::test]
async fn no_plan_state_when_no_file() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
        assert!(!is_pre_init_editing(sid).await);
        assert!(load_plan(sid).await.is_none());
    })
    .await;
}

#[tokio::test]
async fn pre_init_flag_is_durable_and_gates_state() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        set_pre_init_editing(sid).await.unwrap();

        // The flag is a durable marker file, not process state: a fresh read
        // of disk (what a restart does) still sees it. It is NOT a fake plan
        // JSON (#569): no plan document, no approvable `.md`.
        assert!(pre_init_marker_path(sid).await.exists());
        assert!(!plan_json_path(sid).await.exists());
        assert!(!plan_md_path(sid).await.exists());
        assert!(load_plan(sid).await.is_none());

        assert!(is_pre_init_editing(sid).await);
        assert_eq!(plan_mode_state(sid).await, PlanModeState::PreInitEditing);

        // Setting it again is idempotent.
        set_pre_init_editing(sid).await.unwrap();
        assert!(is_pre_init_editing(sid).await);

        // Discard clears the marker and returns to NoPlan.
        let _ = discard_plan(sid).await;
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
        assert!(!pre_init_marker_path(sid).await.exists());
    })
    .await;
}

#[tokio::test]
async fn init_clears_pre_init_marker_and_archive_does_not_resurrect_it() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        set_pre_init_editing(sid).await.unwrap();
        assert!(pre_init_marker_path(sid).await.exists());

        // `plan init` writes the first real plan JSON via save_plan, which must
        // clear the marker so a later archive can't leave the session looking
        // pre-init (#569).
        let mut plan = PlanDocument::new(sid, "Design".to_string());
        save_plan(&plan).await.unwrap();
        assert!(!pre_init_marker_path(sid).await.exists());

        // Take it Active, then archive: back to NoPlan, never PreInitEditing.
        plan.add_task(task(1, "t1"));
        plan.status = PlanStatus::Active;
        save_plan(&plan).await.unwrap();
        crate::utils::plan_files::archive_plan(sid).await.unwrap();
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
    })
    .await;
}

#[tokio::test]
async fn legacy_stub_pre_init_json_still_resolves() {
    // Back-compat: sessions that already have the old stub plan JSON on disk
    // (pre_init_editing=true, empty tasks, no .md) must still resolve to
    // PreInitEditing even though new pre-init uses a marker file (#569).
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let mut stub = PlanDocument::new(sid, String::new());
        stub.pre_init_editing = true;
        stub.status = PlanStatus::Editing;
        save_plan(&stub).await.unwrap();

        assert_eq!(plan_mode_state(sid).await, PlanModeState::PreInitEditing);
        assert!(is_pre_init_editing(sid).await);
    })
    .await;
}

#[tokio::test]
async fn pre_init_refused_when_plan_is_live() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let mut plan = PlanDocument::new(sid, "Live".to_string());
        plan.add_task(task(1, "t1"));
        plan.status = PlanStatus::Active;
        save_plan(&plan).await.unwrap();

        assert!(set_pre_init_editing(sid).await.is_err());
        assert_eq!(plan_mode_state(sid).await, PlanModeState::Active);
    })
    .await;
}

#[tokio::test]
async fn post_init_editing_requires_md() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let plan = PlanDocument::new(sid, "Design".to_string());
        save_plan(&plan).await.unwrap();
        create_design_md(sid, "Design").await.unwrap();

        assert_eq!(plan_mode_state(sid).await, PlanModeState::PostInitEditing);
        assert!(!is_pre_init_editing(sid).await);
    })
    .await;
}

#[tokio::test]
async fn save_writes_canonical_status_strings() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let mut plan = PlanDocument::new(sid, "Canonical".to_string());
        save_plan(&plan).await.unwrap();
        let raw = std::fs::read_to_string(plan_json_path(sid).await).unwrap();
        assert!(raw.contains("\"Editing\""), "got: {raw}");

        plan.status = PlanStatus::Active;
        save_plan(&plan).await.unwrap();
        let raw = std::fs::read_to_string(plan_json_path(sid).await).unwrap();
        assert!(raw.contains("\"Active\""), "got: {raw}");
    })
    .await;
}

#[tokio::test]
async fn legacy_draft_checklist_normalizes_to_active() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        // Old-world Draft with tasks: executable then, must stay executable
        // now (there is no .md to approve, so Editing would trap it).
        write_raw_plan(sid, "Draft", 2).await;
        let plan = load_plan(sid).await.unwrap();
        assert_eq!(plan.status, PlanStatus::Active);
        assert_eq!(plan_mode_state(sid).await, PlanModeState::Active);
    })
    .await;
}

#[tokio::test]
async fn legacy_approved_and_in_progress_map_to_active() {
    in_temp_home(async {
        for legacy in ["Approved", "InProgress"] {
            let sid = Uuid::new_v4();
            write_raw_plan(sid, legacy, 1).await;
            let plan = load_plan(sid).await.unwrap();
            assert_eq!(plan.status, PlanStatus::Active, "legacy {legacy}");
            assert_eq!(plan_mode_state(sid).await, PlanModeState::Active);
        }
    })
    .await;
}

#[tokio::test]
async fn legacy_completed_archives_silently() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        write_raw_plan(sid, "Completed", 1).await;

        assert!(
            load_plan(sid).await.is_none(),
            "completed plan must resolve to NoPlan"
        );
        assert!(
            !plan_json_path(sid).await.exists(),
            "live JSON must be gone"
        );
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);

        // The plan retired into the archive dir instead of being lost.
        let archived: Vec<_> = std::fs::read_dir(archive_dir(sid).await)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(&sid.to_string()) && n.ends_with(".json"))
            .collect();
        assert_eq!(
            archived.len(),
            1,
            "expected one archived JSON, got {archived:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn legacy_cancelled_deletes() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        write_raw_plan(sid, "Cancelled", 1).await;
        assert!(load_plan(sid).await.is_none());
        assert!(!plan_json_path(sid).await.exists());
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);
    })
    .await;
}

#[tokio::test]
async fn idle_active_plan_with_empty_tasks_survives_load() {
    in_temp_home(async {
        // A seed-failed Active plan (no tasks yet) must stay intact so the
        // idle retry path can pick it up: loading is never destructive for
        // live statuses.
        let sid = Uuid::new_v4();
        let mut plan = PlanDocument::new(sid, "Seed failed".to_string());
        plan.status = PlanStatus::Active;
        save_plan(&plan).await.unwrap();

        let loaded = load_plan(sid).await.unwrap();
        assert_eq!(loaded.status, PlanStatus::Active);
        assert!(loaded.tasks.is_empty());
        assert!(plan_json_path(sid).await.exists());
        assert_eq!(plan_mode_state(sid).await, PlanModeState::Active);
    })
    .await;
}

#[tokio::test]
async fn design_md_scaffold_and_mirror() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let plan = PlanDocument::new(sid, "Design doc".to_string());
        save_plan(&plan).await.unwrap();
        let md_path = create_design_md(sid, "Design doc").await.unwrap();
        let scaffold = std::fs::read_to_string(&md_path).unwrap();
        assert!(scaffold.starts_with("# Design doc"));
        assert!(scaffold.contains("## Context"));
        assert!(scaffold.contains("## Implementation steps"));
        assert!(
            scaffold.contains("1. \n   - Done when: "),
            "scaffold must model the per-step Done when convention"
        );

        // Edit the .md, then mirror: the JSON description follows the body
        // and tasks stay empty (Editing cannot persist a checklist).
        let body = "# Design doc\n\n## Context\n- **Problem:** X is broken\n\
                    - **Target state:** X works\n- **Intent:** user asked\n\n\
                    ## Implementation steps\n1. Fix X in module Y\n";
        std::fs::write(&md_path, body).unwrap();
        sync_md_to_json(sid).await.unwrap();

        let mirrored = load_plan(sid).await.unwrap();
        assert_eq!(mirrored.description, body);
        assert!(mirrored.tasks.is_empty());
        assert_eq!(mirrored.status, PlanStatus::Editing);
    })
    .await;
}

#[tokio::test]
async fn sync_refuses_malformed_body_and_restores_previous_mirror() {
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let plan = PlanDocument::new(sid, "Guarded design".to_string());
        save_plan(&plan).await.unwrap();
        let md_path = create_design_md(sid, "Guarded design").await.unwrap();
        let valid = "# Guarded design\n\n## Context\n- **Problem:** old\n- **Target state:** fixed\n- **Intent:** test\n\n## Implementation steps\n1. Keep old\n";
        std::fs::write(&md_path, valid).unwrap();
        sync_md_to_json(sid).await.unwrap();

        // #374: the continuation form is no longer the defect, so a refusal is
        // driven by genuinely missing fields. Here Problem is continuation-
        // filled while Target state and Intent are absent.
        let malformed = "# Guarded design\n\n## Context\n- **Problem:**\n  text moved to the next line\n\n## Implementation steps\n1. Keep old\n";
        std::fs::write(&md_path, malformed).unwrap();
        let error = sync_md_to_json(sid).await.unwrap_err();
        assert!(error.contains("`**Target state:**` needs non-empty text after the label"));
        assert!(error.contains("`**Intent:**` needs non-empty text after the label"));
        assert!(error.contains("Each Context label needs a non-empty value on its line or an indented continuation line"));
        assert_eq!(std::fs::read_to_string(&md_path).unwrap(), valid);
        assert_eq!(load_plan(sid).await.unwrap().description, valid);

        let empty_label = "# Guarded design\n\n## Context\n- **Problem:** \n- **Target state:** fixed\n- **Intent:** test\n\n## Implementation steps\n1. Keep old\n";
        std::fs::write(&md_path, empty_label).unwrap();
        let error = sync_md_to_json(sid).await.unwrap_err();
        assert!(error.contains("`**Problem:**` needs non-empty text after the label"));
        assert_eq!(std::fs::read_to_string(&md_path).unwrap(), valid);
        assert_eq!(load_plan(sid).await.unwrap().description, valid);

        // #172: Broken mermaid diagram syntax is refused and restores previous mirror.
        let broken_mermaid = "# Guarded design\n\n## Context\n- **Problem:** old\n- **Target state:** fixed\n- **Intent:** test\n\n## Implementation steps\n1. Keep old\n\n```mermaid\nsequenceDiagram\nNote over A,B,C: Broken\n```\n";
        crate::channels::telegram::rich::mermaid::cache_put(
            &crate::channels::telegram::rich::mermaid::MermaidStyle::from_config(),
            "sequenceDiagram\nNote over A,B,C: Broken",
            &crate::channels::telegram::rich::mermaid::MermaidResult::ParseError(
                "Parse error on line 2: Expecting 'TXT', got ','".into(),
            ),
        );
        std::fs::write(&md_path, broken_mermaid).unwrap();
        let error = sync_md_to_json(sid).await.unwrap_err();
        assert!(error.contains("PLAN WRITE REFUSED: Mermaid diagram syntax error in plan markdown."));
        assert!(error.contains("Parse error on line 2"));
        assert_eq!(std::fs::read_to_string(&md_path).unwrap(), valid);
        assert_eq!(load_plan(sid).await.unwrap().description, valid);

        // #374: a substantively complete body whose value sits on the line
        // after its label is accepted and mirrored verbatim — the property the
        // guard was previously refusing. Last, so the refusal cases above keep
        // asserting against the `valid` mirror they restored.
        let continued = "# Guarded design\n\n## Context\n- **Problem:**\n  text moved to the next line\n- **Target state:** fixed\n- **Intent:** test\n\n## Implementation steps\n1. Keep old\n";
        std::fs::write(&md_path, continued).unwrap();
        sync_md_to_json(sid).await.unwrap();
        assert_eq!(load_plan(sid).await.unwrap().description, continued);
    })
    .await;
}

#[tokio::test]
async fn sync_refused_first_write_restores_scaffold_not_empty() {
    in_temp_home(async {
        // A fresh plan has never mirrored a body: description is empty. A
        // refused first draft must restore the scaffold, not wipe the file.
        let sid = Uuid::new_v4();
        let plan = PlanDocument::new(sid, "Fresh design".to_string());
        save_plan(&plan).await.unwrap();
        let md_path = create_design_md(sid, "Fresh design").await.unwrap();
        let draft = "# Fresh design\n\n## Context\n- **Problem:**\n  pushed to the next line\n";
        std::fs::write(&md_path, draft).unwrap();
        let error = sync_md_to_json(sid).await.unwrap_err();
        assert!(error.contains("PLAN TEMPLATE WRITE REFUSED"));
        let restored = std::fs::read_to_string(&md_path).unwrap();
        assert!(restored.contains("## Context"));
        assert!(restored.contains("## Implementation steps"));
        assert!(restored.contains("1. \n   - Done when: "));
        assert!(!restored.contains("pushed to the next line"));
        assert_eq!(load_plan(sid).await.unwrap().description, "");

        // The writer can fix forward: a valid rewrite syncs normally.
        let good = "# Fresh design\n\n## Context\n- **Problem:** real\n- **Target state:** fixed\n- **Intent:** test\n\n## Implementation steps\n1. Do it\n";
        std::fs::write(&md_path, good).unwrap();
        sync_md_to_json(sid).await.unwrap();
        assert_eq!(load_plan(sid).await.unwrap().description, good);
    })
    .await;
}

#[test]
fn template_warnings_flag_missing_sections() {
    let empty = template_section_warnings("just prose, no structure");
    assert!(empty.iter().any(|w| w.contains("## Context")));
    assert!(empty.iter().any(|w| w.contains("## Implementation steps")));

    // Labels present but unfilled still warn.
    let unfilled = "## Context\n- **Problem:** \n- **Target state:** \n- **Intent:** \n\
                    \n## Implementation steps\n1. \n";
    let w = template_section_warnings(unfilled);
    assert!(w.iter().any(|x| x.contains("**Problem:**")));
    assert!(w.iter().any(|x| x.contains("numbered step")));

    // A filled template is quiet.
    let filled = "## Context\n- **Problem:** broken\n- **Target state:** fixed\n\
                  - **Intent:** asked\n\n## Implementation steps\n1. do the thing\n";
    assert!(template_section_warnings(filled).is_empty());

    // #374: the same template with each value on the line after its label is
    // equally quiet — completeness, not layout, is what the guard asks about.
    let continued = "## Context\n- **Problem:**\n  X is broken\n- **Target state:**\n  X works\n\
                     - **Intent:**\n  the user asked\n\n## Implementation steps\n1. do the thing\n";
    assert!(template_section_warnings(continued).is_empty());
}

/// #374: a field's value may sit on the line after its label. The predicate
/// answers completeness, so a continuation-form value counts as present while
/// the scaffold's bare labels stay unfilled.
#[test]
fn label_value_is_present_reads_the_value_across_its_lines() {
    // Inline value on the label's own line.
    assert!(label_value_is_present(
        &["- **Problem:** broken"],
        0,
        "**Problem:**"
    ));

    // Value on the continuation line — the form the guard refused.
    let continued = ["- **Problem:**", "  the writer pushed the text down"];
    assert!(label_value_is_present(&continued, 0, "**Problem:**"));

    // A bare label with nothing after it, and nothing following.
    assert!(!label_value_is_present(
        &["- **Problem:**"],
        0,
        "**Problem:**"
    ));

    // The scaffold form: bare label, then the next field immediately.
    let scaffold = ["- **Problem:** ", "- **Target state:** fixed"];
    assert!(!label_value_is_present(&scaffold, 0, "**Problem:**"));

    // A bare label followed by a blank line, then UNINDENTED prose: markdown
    // reads that prose as a sibling line, not as this field's continuation.
    assert!(!label_value_is_present(
        &["- **Problem:**", "", "prose"],
        0,
        "**Problem:**"
    ));

    // Same, with the prose directly after the label.
    assert!(!label_value_is_present(
        &["- **Problem:**", "prose"],
        0,
        "**Problem:**"
    ));

    // A bare label followed by a heading.
    assert!(!label_value_is_present(
        &["- **Problem:**", "## Context"],
        0,
        "**Problem:**"
    ));

    // The label is not on `idx` at all.
    assert!(!label_value_is_present(&["## Context"], 0, "**Problem:**"));

    // An embellished label name terminates the previous field: it is a sibling
    // bullet, and unindented, so it is not a continuation.
    let embellished = ["- **Target state:**", "- **Intent (JTBD):** asked"];
    assert!(!label_value_is_present(
        &embellished,
        0,
        "**Target state:**"
    ));

    // Indentation is the discriminator, not the bullet: a label whose value is
    // an indented sub-bullet counts as filled.
    let sub_bullet = ["- **Problem:**", "  - the gate refuses a ready design"];
    assert!(label_value_is_present(&sub_bullet, 0, "**Problem:**"));

    // A tab-indented continuation counts too.
    let tabbed = ["- **Problem:**", "\tthe guard refuses a ready design"];
    assert!(label_value_is_present(&tabbed, 0, "**Problem:**"));
}

#[tokio::test]
async fn plan_autonomy_is_a_durable_session_policy() {
    // Self-approval autonomy is granted/revoked per session, survives across
    // plans (not cleared by discard), and defaults off (#581).
    in_temp_home(async {
        let sid = Uuid::new_v4();
        assert!(!is_plan_autonomy(sid).await, "default off");

        set_plan_autonomy(sid, true).await.unwrap();
        assert!(is_plan_autonomy(sid).await);

        // A plan lifecycle does not touch the session policy.
        set_pre_init_editing(sid).await.unwrap();
        let _ = discard_plan(sid).await;
        assert!(
            is_plan_autonomy(sid).await,
            "autonomy is a session policy, not cleared by plan discard"
        );

        set_plan_autonomy(sid, false).await.unwrap();
        assert!(!is_plan_autonomy(sid).await);
    })
    .await;
}

#[tokio::test]
async fn archive_roundtrip_latest_archived_plan_finds_writer_output() {
    // #16 round 2 regression: `archive_plan_files` trims the leading dot
    // off `.opencrabs_plan_<sid>` when renaming into `archive/`, and
    // `latest_archived_plan_from_path` must prefix-match exactly those
    // dot-less names via the shared `plan_archive_stem`. Between c57de25c
    // and this fix the reader computed its own prefix WITH the dot,
    // matched nothing on disk, and every completed-plan card finalize hit
    // its no-doc branch — zero completion cards posted.
    in_temp_home(async {
        let sid = Uuid::new_v4();
        let mut plan = PlanDocument::new(sid, "Round trip".to_string());
        plan.add_task(task(1, "t1"));
        save_plan(&plan).await.unwrap();

        // The live file is dotted…
        let live = plan_json_path(sid).await;
        assert!(
            live.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.')),
            "live plan file must be dotted, got {}",
            live.display()
        );

        // …the archive name is dot-less…
        crate::utils::plan_files::archive_plan(sid).await.unwrap();
        let names: Vec<String> = std::fs::read_dir(archive_dir(sid).await)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n.starts_with("opencrabs_plan_") && n.ends_with(".json")),
            "archive writer must produce dot-less names, got {names:?}"
        );

        // …and the reader finds it again — the round trip itself.
        let doc = crate::utils::plan_files::latest_archived_plan(sid)
            .await
            .expect(
                "latest_archived_plan must match the writer's dot-less \
                 archive names (#16 round 2)",
            );
        assert_eq!(doc.title, "Round trip");
        assert_eq!(doc.tasks.len(), 1);
    })
    .await;
}

// ── #627: a completed-but-Active plan is healed on the state read ────────────

/// Build a plan whose every task is terminal, with `status` as given.
async fn write_terminal_plan(session_id: Uuid, status: PlanStatus, tasks: usize) -> PlanDocument {
    let mut plan = PlanDocument::new(session_id, "Terminal plan".to_string());
    for i in 0..tasks {
        plan.add_task(task(i + 1, &format!("t{}", i + 1)));
    }
    plan.status = status;
    for t in plan.tasks.iter_mut() {
        t.status = TaskStatus::Completed;
    }
    save_plan(&plan).await.unwrap();
    plan
}

/// Plan artifacts currently sitting in the session's archive dir (sorted,
/// the `just_archived` sidecar excluded). Empty when nothing was archived.
async fn archived_plan_names(session_id: Uuid) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(archive_dir(session_id).await) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.ends_with(".flag"))
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn complete_active_plan_is_healed_at_the_turn_boundary() {
    in_temp_home(async {
        // #627: the plan finished, but its turn never reached the settle hook,
        // so it still reads `Active` on disk with every task terminal. Before
        // the heal, `plan init` refused the lane with an instruction it could
        // not obey ("Complete its remaining tasks") — because `PlanStatus` has
        // no completed variant.
        let sid = Uuid::new_v4();
        let plan = write_terminal_plan(sid, PlanStatus::Active, 2).await;
        assert!(plan.is_complete(), "precondition: every task is terminal");
        let json = plan_json_path(sid).await;
        assert!(json.exists(), "precondition: the plan file is live on disk");

        assert!(
            heal_completed_active_plan(sid).await,
            "a completed Active plan must report itself healed"
        );
        assert_eq!(plan_mode_state(sid).await, PlanModeState::NoPlan);

        // The artifacts moved under `archive/`, so no later consumer can read
        // the file back as a live plan.
        assert!(!json.exists(), "the healed plan must leave the live path");
        assert_eq!(
            archived_plan_names(sid).await.len(),
            1,
            "exactly one plan JSON must be archived"
        );

        // The durable stamp is what lets the Telegram card FINALIZE instead of
        // being deleted — healing through `archive_plan` keeps it (#1231).
        assert!(
            peek_plan_just_archived(sid).await,
            "the heal must stamp just_archived (#1231)"
        );
    })
    .await;
}

#[tokio::test]
async fn state_read_does_not_archive_a_complete_active_plan() {
    in_temp_home(async {
        // ADR 0005 Decision 9: a finished plan stays live until the completing
        // turn SETTLES, so the user sees its all-☑ checklist in that turn's
        // message. `plan_mode_state` sits on the flow-chrome render path, so it
        // must never archive — this is the seam #627's first design got wrong
        // and the gate caught.
        let sid = Uuid::new_v4();
        let plan = write_terminal_plan(sid, PlanStatus::Active, 2).await;
        assert!(plan.is_complete(), "precondition: every task is terminal");

        assert_eq!(
            plan_mode_state(sid).await,
            PlanModeState::Active,
            "the render path must keep a finished plan live until settle (ADR 0005 D9)"
        );
        assert!(
            plan_json_path(sid).await.exists(),
            "a state read must not move the plan off the live path"
        );
        assert!(archived_plan_names(sid).await.is_empty());
        assert!(!peek_plan_just_archived(sid).await);
    })
    .await;
}

#[tokio::test]
async fn incomplete_active_plan_is_not_healed() {
    in_temp_home(async {
        // Negative control: the heal must not fire on genuinely unfinished
        // work, or a live lane would lose its checklist mid-flight.
        let sid = Uuid::new_v4();
        let mut plan = PlanDocument::new(sid, "Still running".to_string());
        plan.add_task(task(1, "done"));
        plan.add_task(task(2, "pending"));
        plan.status = PlanStatus::Active;
        plan.tasks[0].status = TaskStatus::Completed;
        save_plan(&plan).await.unwrap();

        assert!(!plan.is_complete(), "precondition: one task is still open");
        assert!(
            !heal_completed_active_plan(sid).await,
            "an unfinished plan must not be reported healed"
        );
        assert_eq!(plan_mode_state(sid).await, PlanModeState::Active);
        assert!(
            plan_json_path(sid).await.exists(),
            "an incomplete Active plan must stay live"
        );
        assert!(archived_plan_names(sid).await.is_empty());
        assert!(!peek_plan_just_archived(sid).await);
    })
    .await;
}

#[tokio::test]
async fn editing_plan_with_terminal_tasks_is_not_archived() {
    in_temp_home(async {
        // Status guard: a design-track plan can have every task terminal while
        // still awaiting approval — archiving it would delete the design gate.
        let sid = Uuid::new_v4();
        let plan = write_terminal_plan(sid, PlanStatus::Editing, 1).await;
        assert!(plan.is_complete(), "precondition: every task is terminal");
        let md = create_design_md(sid, "Terminal plan").await.unwrap();
        assert!(md.exists(), "precondition: the design .md is present");

        assert!(
            !heal_completed_active_plan(sid).await,
            "an Editing plan is never healed, whatever its task states"
        );
        assert_eq!(plan_mode_state(sid).await, PlanModeState::PostInitEditing);
        assert!(
            plan_json_path(sid).await.exists(),
            "an Editing plan is never healed, whatever its task states"
        );
        assert!(archived_plan_names(sid).await.is_empty());
        assert!(!peek_plan_just_archived(sid).await);
    })
    .await;
}

#[tokio::test]
async fn second_heal_archives_nothing_further() {
    in_temp_home(async {
        // The heal runs once per turn, so it repeats. A second call must
        // observe the already-healed state, archive nothing, and say so.
        let sid = Uuid::new_v4();
        write_terminal_plan(sid, PlanStatus::Active, 1).await;

        assert!(heal_completed_active_plan(sid).await);
        let after_first = archived_plan_names(sid).await;
        assert_eq!(after_first.len(), 1);

        assert!(
            !heal_completed_active_plan(sid).await,
            "a second heal must report that nothing was archived"
        );
        assert_eq!(
            archived_plan_names(sid).await,
            after_first,
            "a second heal must not archive a second copy"
        );
    })
    .await;
}
