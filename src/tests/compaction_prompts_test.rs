//! Tests for `agent::service::compaction_prompts`.
//!
//! Regression context (2026-05-29): a Telegram user (leshchenko1979)
//! forwarded a post-compaction one-liner — the model dropping into
//! Russian мат when expressing frustration after recovering context —
//! to friends, calling it a "Skynet" moment. Earlier we had silenced
//! all post-compaction narration via commit fb325fb5; this test
//! locks in that the fun variant is the DEFAULT (so those delight
//! moments keep happening) and that the silent variant is reachable
//! when `[agent] silent_compaction = true`.
//!
//! These tests are deliberately string-sentinel based, not full
//! equality. The exact wording will drift; what must not drift is:
//!
//! - Default (silent=false) keeps the explicit "POST-COMPACTION
//!   PROTOCOL" header and at least one invitation to acknowledge.
//! - Silent (silent=true) keeps the explicit "Silently" directive
//!   and excludes the fun acknowledgement invitation.
//! - The auto-approve tail is appended in both modes when
//!   auto_approve=false.

use crate::brain::agent::service::compaction_prompts::{
    CompactionKind, PlanRecovery, append_skill_stamp, build_continuation,
};

const APPROVAL_TAIL: &str = "Tool approval is REQUIRED";
const SESSION_RECOVERY: &str = "SESSION RECOVERY";

#[test]
fn fun_regular_keeps_post_compaction_protocol_header() {
    let body = build_continuation(CompactionKind::Regular, false, true, PlanRecovery::Active);
    assert!(
        body.contains("POST-COMPACTION PROTOCOL"),
        "fun regular must include the numbered protocol header so the \
         model picks up the task; got: {body}"
    );
    assert!(
        !body.contains("Silently continue"),
        "fun variant must not carry the silent directive: {body}"
    );
}

#[test]
fn silent_regular_uses_silent_directive() {
    let body = build_continuation(CompactionKind::Regular, true, true, PlanRecovery::Active);
    assert!(
        body.contains("Silently continue"),
        "silent regular must explicitly tell the model to continue silently: {body}"
    );
    assert!(
        !body.contains("POST-COMPACTION PROTOCOL"),
        "silent variant must drop the verbose protocol header: {body}"
    );
}

#[test]
fn fun_emergency_invites_fun_cheeky_remark() {
    // The emergency path is where the most-shared one-liners came
    // from. The fun variant MUST carry an explicit invitation, not
    // just allow it implicitly — otherwise the model defaults to
    // silent recovery and the personality moment never fires.
    let body = build_continuation(CompactionKind::Emergency, false, true, PlanRecovery::Active);
    assert!(
        body.contains("fun/cheeky ROAST"),
        "fun emergency must explicitly invite a fun/cheeky roast: {body}"
    );
}

#[test]
fn silent_emergency_suppresses_acknowledgement() {
    let body = build_continuation(CompactionKind::Emergency, true, true, PlanRecovery::Active);
    assert!(
        body.contains("Silently resume"),
        "silent emergency must direct silent resumption: {body}"
    );
    assert!(
        !body.contains("fun/cheeky remark"),
        "silent variant must not invite a fun remark: {body}"
    );
}

#[test]
fn fun_post_tool_keeps_cursing_allowed_explicit() {
    // The post-tool prompt historically carried "cursing allowed" as
    // an explicit license. That's the line that produces the kind
    // of in-character output users have called out. If we ever
    // trim it we break the documented feature.
    let body = build_continuation(CompactionKind::PostTool, false, true, PlanRecovery::Active);
    assert!(
        body.contains("cursing allowed"),
        "fun post-tool must keep the explicit cursing-allowed license: {body}"
    );
    assert!(body.contains("IMMEDIATE TASK"));
}

#[test]
fn silent_post_tool_drops_cursing_invitation() {
    let body = build_continuation(CompactionKind::PostTool, true, true, PlanRecovery::Active);
    assert!(!body.contains("cursing allowed"));
    assert!(body.contains("Silently continue"));
}

#[test]
fn mid_loop_variants_diverge_on_silent_flag() {
    let fun = build_continuation(CompactionKind::MidLoop, false, true, PlanRecovery::Active);
    let silent = build_continuation(CompactionKind::MidLoop, true, true, PlanRecovery::Active);
    assert_ne!(fun, silent, "the two modes must produce different prompts");
    assert!(fun.contains("POST-COMPACTION PROTOCOL"));
    assert!(silent.contains("Silently continue"));
}

#[test]
fn approval_tail_appended_when_auto_approve_disabled_in_both_modes() {
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
    ] {
        let fun = build_continuation(kind, false, false, PlanRecovery::Active);
        let silent = build_continuation(kind, true, false, PlanRecovery::Active);
        assert!(
            fun.contains(APPROVAL_TAIL),
            "fun {kind:?} must append the approval reminder when auto_approve=false: {fun}"
        );
        assert!(
            silent.contains(APPROVAL_TAIL),
            "silent {kind:?} must append the approval reminder when auto_approve=false: {silent}"
        );
    }
}

#[test]
fn approval_tail_omitted_when_auto_approve_enabled() {
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
    ] {
        let fun = build_continuation(kind, false, true, PlanRecovery::Active);
        let silent = build_continuation(kind, true, true, PlanRecovery::Active);
        assert!(
            !fun.contains(APPROVAL_TAIL),
            "fun {kind:?} must NOT carry the approval tail when auto_approve=true: {fun}"
        );
        assert!(
            !silent.contains(APPROVAL_TAIL),
            "silent {kind:?} must NOT carry the approval tail when auto_approve=true: {silent}"
        );
    }
}

#[test]
fn default_agent_config_is_fun_mode() {
    // The `silent_compaction` flag is what selects between modes;
    // verify the config default keeps fun mode active so a fresh
    // install gets the personality moments out of the box.
    let cfg = crate::config::AgentConfig::default();
    assert!(
        !cfg.silent_compaction,
        "AgentConfig::default() must keep silent_compaction=false so fun \
         post-compaction narration is the out-of-the-box behaviour"
    );
}

#[test]
fn session_recovery_hint_present_in_all_variants() {
    // After compaction the agent must check for an active plan and,
    // if coding, load CODE.md. This hint is appended to ALL variants
    // (fun + silent, all 5 kinds) so it never gets lost.
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
        CompactionKind::Manual,
    ] {
        for silent in [false, true] {
            let body = build_continuation(kind, silent, true, PlanRecovery::Active);
            assert!(
                body.contains(SESSION_RECOVERY),
                "{kind:?} silent={silent} must include the SESSION RECOVERY hint: {body}"
            );
            assert!(
                body.contains("plan") && body.contains("start"),
                "{kind:?} silent={silent} must tell the agent to call plan with start: {body}"
            );
            assert!(
                body.contains("CODE.md"),
                "{kind:?} silent={silent} must mention CODE.md for coding sessions: {body}"
            );
        }
    }
}

#[test]
fn recovery_hints_defer_to_a_live_read() {
    // #967: the hint is built ONCE, when the compaction fires, and cannot
    // see anything that happens after it — an approval, a /execute, a
    // discard. Asserting that snapshot as fact put two contradictory
    // directives in one context: "the plan is in Editing, do NOT call
    // start" beside "[SYSTEM: PLAN APPROVED] ... call plan start in this
    // same turn". So each hint must frame its state as a snapshot and
    // name the live read that settles it.
    let editing = build_continuation(CompactionKind::Regular, false, true, PlanRecovery::Editing);
    assert!(
        editing.contains("AS OF COMPACTION TIME"),
        "Editing hint must frame the state as a snapshot, not live fact: {editing}"
    );
    assert!(
        editing.contains("show_plan"),
        "Editing hint must name the live read that resolves a stale snapshot: {editing}"
    );
    assert!(
        editing.contains("supersedes"),
        "Editing hint must say a later directive wins: {editing}"
    );
    // The exact phrasing that caused the collision must not come back.
    assert!(
        !editing.contains("Do NOT call `plan` with operation="),
        "Editing hint must not forbid `start` unconditionally — an approval \
         in the same turn lifts it: {editing}"
    );
    assert!(
        editing.contains("until the plan is approved"),
        "the no-start guard must be scoped to the approval, not absolute: {editing}"
    );
    assert!(
        editing.contains("CODE.md"),
        "Editing hint must keep the coding-standards hint: {editing}"
    );

    let active = build_continuation(CompactionKind::Regular, false, true, PlanRecovery::Active);
    assert!(
        active.contains("AS OF COMPACTION TIME"),
        "Active hint must carry the same snapshot framing: {active}"
    );
    assert!(
        active.contains("plan") && active.contains("start"),
        "Active hint must still tell the agent to call plan with start: {active}"
    );
}

#[test]
fn manual_compaction_is_brief() {
    // Manual /compact uses a short sentence, not the full POST-COMPACTION
    // PROTOCOL with numbered steps. The user explicitly triggered it.
    for silent in [false, true] {
        let body = build_continuation(CompactionKind::Manual, silent, true, PlanRecovery::Active);
        assert!(
            !body.contains("POST-COMPACTION PROTOCOL"),
            "Manual compaction must NOT use the full protocol: {body}"
        );
        assert!(
            !body.contains("session_search"),
            "Manual compaction must NOT instruct session_search (brief only): {body}"
        );
        assert!(
            body.contains("IMMEDIATE TASK"),
            "Manual compaction must still reference the IMMEDIATE TASK: {body}"
        );
    }
}

// ── #125: advisory skill-inventory stamp ────────────────────────────────────
//
// The stamp must: (1) carry the sorted skill list with the advisory
// "consider, reload only those" framing, (2) be absent entirely when no
// skills were active (zero marginal tokens), (3) ride EVERY compaction
// kind in both fun and silent variants. String sentinels, same policy
// as the rest of this file: exact wording may drift, these invariants
// must not.

const STAMP_HEADER: &str = "SKILLS LOADED PRE-COMPACTION:";
const STAMP_ADVISORY: &str = "reload only those that are";

#[test]
fn skill_stamp_lists_active_skills_with_advisory_framing() {
    let body = build_continuation(CompactionKind::Regular, false, true, PlanRecovery::Active);
    let stamped = append_skill_stamp(body, &["opencrabs-dev".to_string(), "grafana".to_string()]);
    assert!(
        stamped.contains(STAMP_HEADER),
        "stamp must carry the inventory header: {stamped}"
    );
    assert!(
        stamped.contains("opencrabs-dev") && stamped.contains("grafana"),
        "stamp must list every active skill: {stamped}"
    );
    assert!(
        stamped.contains(STAMP_ADVISORY),
        "stamp must be advisory (consider, reload selectively) not prescriptive: {stamped}"
    );
}

#[test]
fn skill_stamp_is_silent_when_no_skills_active() {
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
        CompactionKind::Manual,
    ] {
        for silent in [false, true] {
            let body = build_continuation(kind, silent, true, PlanRecovery::NoPlan);
            let stamped = append_skill_stamp(body, &[]);
            assert!(
                !stamped.contains(STAMP_HEADER),
                "{kind:?} silent={silent}: no skills → no stamp, zero marginal tokens: {stamped}"
            );
        }
    }
}

#[test]
fn skill_stamp_rides_all_kinds_and_variants() {
    let skills = vec!["opencrabs-dev".to_string()];
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
        CompactionKind::Manual,
    ] {
        for silent in [false, true] {
            let body = build_continuation(kind, silent, true, PlanRecovery::Active);
            let stamped = append_skill_stamp(body, &skills);
            assert!(
                stamped.contains(STAMP_HEADER) && stamped.contains(STAMP_ADVISORY),
                "{kind:?} silent={silent}: stamp must ride every kind/variant: {stamped}"
            );
        }
    }
}

#[test]
fn skill_stamp_sorts_names_for_determinism() {
    let body = build_continuation(CompactionKind::Regular, false, true, PlanRecovery::NoPlan);
    let stamped = append_skill_stamp(
        body,
        &["zeta".to_string(), "alpha".to_string(), "mid".to_string()],
    );
    let header_pos = stamped.find(STAMP_HEADER).expect("stamp present");
    let list = &stamped[header_pos..];
    let alpha = list.find("alpha").expect("alpha present");
    let mid = list.find("mid").expect("mid present");
    let zeta = list.find("zeta").expect("zeta present");
    assert!(
        alpha < mid && mid < zeta,
        "stamp list must be sorted for deterministic rendering: {list}"
    );
}

/// The roast is a per-kind obligation inside `fun_body`, and that is
/// exactly how it vanished. `d3c239c1e` (2026-05-30, "restore fun
/// post-compaction narration") shipped the fun variant with the
/// acknowledgement line in only two of five arms, Emergency and
/// PostTool, leaving `Regular` and `MidLoop` with none. Those two are
/// the dominant auto paths (11 of 18 continuations across the logs
/// surviving on 2026-09-22), so the delight feature the restore commit
/// was meant to bring back stayed dark for 115 days.
///
/// `compaction_single_continuation_path_test.rs` guards the CALL SITE
/// (the loop reaches the builder exactly once). Nothing guarded the
/// ARMS, so a missing arm was invisible to every test in this file.
/// This pins the property the sentinel tests cannot.
#[test]
fn every_fun_arm_except_manual_invites_a_roast_by_name() {
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
    ] {
        let body = build_continuation(kind, false, true, PlanRecovery::Active);
        assert!(
            body.to_lowercase().contains("roast"),
            "fun {kind:?} must name the ROAST explicitly. The model follows \
             the loudest directive and drops a parenthetical aside, which is \
             how a 'fun/cheeky remark' lost to an 'IMMEDIATELY continue ... \
             NOT optional' sibling for 115 days: {body}"
        );
    }
}

/// Manual is the deliberate exception: the user typed `/compact`, so they
/// already saw the confirmation and acknowledging it back to them is
/// noise. Pinned as an exception rather than an oversight, so the next
/// contributor does not "fix" it back in.
#[test]
fn manual_still_forbids_the_acknowledgement() {
    let body = build_continuation(CompactionKind::Manual, false, true, PlanRecovery::Active);
    assert!(
        body.contains("Do NOT acknowledge the compaction"),
        "manual must stay acknowledgement-free, the user asked for it: {body}"
    );
    assert!(
        !body.to_lowercase().contains("roast"),
        "manual must not invite a roast: {body}"
    );
}

/// The silent variant must stay free of the roast invitation, or
/// `silent_compaction = true` leaks personality into corporate
/// deployments, which is the only reason the flag exists.
#[test]
fn silent_arms_never_invite_a_roast() {
    for kind in [
        CompactionKind::Regular,
        CompactionKind::MidLoop,
        CompactionKind::Emergency,
        CompactionKind::PostTool,
        CompactionKind::Manual,
    ] {
        let body = build_continuation(kind, true, true, PlanRecovery::Active);
        assert!(
            !body.to_lowercase().contains("roast"),
            "silent {kind:?} must not invite a roast: {body}"
        );
    }
}

// ---------------------------------------------------------------------
// Issue #499 — a continuation document must never re-bless a COMPLETED
// obligation as the critical immediate task.
//
// Section 0 now carries an explicit status on its first line, and every
// continuation body defers to it. The population is 5 kinds x 2 modes =
// 10 bodies: the original design enumerated only four, and the missing
// kind (Emergency) carried an unconditional resume directive in its
// silent arm.
// ---------------------------------------------------------------------

const ALL_KINDS: [CompactionKind; 5] = [
    CompactionKind::Regular,
    CompactionKind::MidLoop,
    CompactionKind::Emergency,
    CompactionKind::PostTool,
    CompactionKind::Manual,
];

/// Positive arm: all 10 bodies must carry the status rule, so no body can
/// tell the model to continue an obligation unconditionally.
#[test]
fn every_body_carries_the_obligation_status_rule() {
    for kind in ALL_KINDS {
        for silent in [false, true] {
            let body = build_continuation(kind, silent, true, PlanRecovery::Active);
            assert!(
                body.contains("Obligation status"),
                "{kind:?} silent={silent} must defer to section 0's obligation \
                 status — otherwise it re-blesses a completed task: {body}"
            );
        }
    }
}

/// The rule must name all three statuses, must forbid redoing DONE work,
/// and must default an ABSENT status line to UNKNOWN — never to OPEN. An
/// absent status read as OPEN is the original defect with a new coat of
/// paint.
#[test]
fn status_rule_names_all_three_tokens_and_defaults_absent_to_unknown() {
    let body = build_continuation(CompactionKind::Regular, false, true, PlanRecovery::Active);
    for token in ["OPEN", "DONE", "UNKNOWN"] {
        assert!(
            body.contains(token),
            "the status rule must name the {token} status: {body}"
        );
    }
    assert!(
        body.contains("absent status line means UNKNOWN"),
        "an absent status line must default to UNKNOWN, never OPEN: {body}"
    );
    assert!(
        body.contains("do NOT redo"),
        "the DONE branch must forbid redoing the completed work: {body}"
    );
}

/// Negative arm, in code: no body may carry an UNGATED directive to
/// continue the obligation. Every directive must sit on a line that also
/// carries the status gate.
#[test]
fn no_body_carries_an_ungated_continue_directive() {
    const DIRECTIVES: [&str; 5] = [
        "IMMEDIATELY continue the task described",
        "Silently continue the IMMEDIATE TASK",
        "Silently resume from the IMMEDIATE TASK",
        "Silently resume the IMMEDIATE TASK",
        "Resume the IMMEDIATE TASK",
    ];
    let mut checked = 0usize;
    for kind in ALL_KINDS {
        for silent in [false, true] {
            let body = build_continuation(kind, silent, true, PlanRecovery::Active);
            for line in body.lines() {
                if DIRECTIVES.iter().any(|d| line.contains(d)) {
                    checked += 1;
                    assert!(
                        line.contains("Obligation status"),
                        "{kind:?} silent={silent} continues the obligation without \
                         an OPEN gate: {line}"
                    );
                }
            }
        }
    }
    assert!(
        checked >= 9,
        "the negative arm inspected only {checked} directive lines — the guard is \
         measuring the wrong surface"
    );
}

/// #886 ask 4: a partial inventory of remainder ("only X remains") reads as a
/// complete one, and a resumed lane stops early on it. The ban rides the
/// status rule, so it reaches all 10 bodies — fun and silent alike — and no
/// body can invite the phrasing without also forbidding it.
#[test]
fn every_body_bans_an_inventory_of_remainder() {
    let mut checked = 0usize;
    for kind in ALL_KINDS {
        for silent in [false, true] {
            let body = build_continuation(kind, silent, true, PlanRecovery::Active);
            assert!(
                body.contains("Never write \"only X remains\""),
                "{kind:?} silent={silent} must ban the inventory-of-remainder \
                 phrasing: {body}"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 10,
        "the ban was checked on only {checked} bodies — the guard is measuring \
         the wrong surface"
    );
}

// ── #817: the summariser prompt must not teach a read-only loop ──────────────
//
// The pre-#817 §7 example was `git status` -> `git diff` -> `read_file` ->
// `session_search`: four reads and no action. A summariser copying it produced
// plans that could never complete — measured 2026-11-10, ten consecutive
// compactions on one lane, zero commits in 4h28m. These three guards lock the
// prompt to action-carrying guidance so the example cannot be reintroduced.
//
// #929: the text lives in `prompts/compaction.default.toml` and these guards read
// the SHIPPED prompt set, not a Rust constant. That is deliberate — an operator
// editing the TOML is exactly the change these sentences must keep policing, so
// the assertions follow the artifact rather than a copy of it.

#[test]
fn recovery_playbook_guidance_forbids_a_state_check() {
    let prompts = crate::brain::agent::service::prompt_file::CompactionPrompts::compiled_default();
    let g = prompts.recovery_playbook();
    assert!(
        g.contains("must produce something THIS DOCUMENT DOES NOT ALREADY CONTAIN"),
        "§7 must require each step to add information the document lacks: {g}"
    );
    assert!(
        g.contains("NOT a step"),
        "§7 must name a state-confirming read as not-a-step: {g}"
    );
    assert!(
        !g.contains("Run `git status` and `git diff`"),
        "§7 must not re-introduce the read-only example that produced the loop: {g}"
    );
}

#[test]
fn next_step_guidance_requires_one_concrete_call() {
    let prompts = crate::brain::agent::service::prompt_file::CompactionPrompts::compiled_default();
    let g = prompts.next_step();
    assert!(
        g.contains("ONE concrete call carrying its exact value"),
        "§8 must demand a single call with its exact value: {g}"
    );
    assert!(
        g.contains("NEVER phrase this as a state check"),
        "§8 must forbid a state check, which is satisfiable forever: {g}"
    );
    assert!(
        g.contains("always satisfiable, so it is never done"),
        "§8 must state WHY a state check is rejected: {g}"
    );
    // #1295: a DONE obligation must have a lawful way to owe nothing. Without
    // these two sentences every answer in §8's vocabulary is an imperative, so
    // the summariser invents a next step out of the agent's own closing offer.
    assert!(
        g.contains("nothing owed — waiting for the user"),
        "§8 must name the nothing-owed answer a DONE obligation writes: {g}"
    );
    assert!(
        g.contains("is NOT an obligation"),
        "§8 must say an unaccepted offer is not an obligation: {g}"
    );
}

#[test]
fn progress_stamp_guidance_forces_landed_state_on_one_line() {
    let prompts = crate::brain::agent::service::prompt_file::CompactionPrompts::compiled_default();
    let g = prompts.progress_stamp();
    assert!(
        g.contains("PROGRESS:"),
        "§0 must mandate a PROGRESS stamp line: {g}"
    );
    assert!(
        g.contains("clean tree is not evidence that no work happened"),
        "§0 must say a clean tree is not evidence of no work: {g}"
    );
    assert!(
        g.contains("recon paid, work not started"),
        "§0 must name the misreading it prevents: {g}"
    );
    // #1295: the stamp is mandatory even when the ledger is empty, so the
    // trailing `next:` must be allowed to say `none` — otherwise the mandatory
    // stamp forces a pointer into a section 8 that has no call to point at.
    assert!(
        g.contains("may read `none`"),
        "§0 must allow `next: none` when section 0 is DONE: {g}"
    );
}

/// #1295: the DONE branch is where the empty-ledger permission has to live.
///
/// Measured 2026-12-23 (default profile, session `c0271c73`, marker row seq
/// 274): §0 said `**Obligation status: DONE**`, §8 ordered a walkthrough, and
/// the resumed lane re-answered the owner — the answer had already been sent.
/// The DONE branch ordered "name the NEXT actual work instead", and §8's
/// vocabulary has no word for "nothing", so the summariser lifted the agent's
/// own closing offer out of the last message and wrote it as an imperative.
#[test]
fn done_branch_permits_an_empty_ledger() {
    let prompts = crate::brain::agent::service::prompt_file::CompactionPrompts::compiled_default();
    let body = prompts.raw_body();
    let done_at = body.find("- DONE ").expect("the DONE branch must exist");
    let unknown_at = body
        .find("- UNKNOWN ")
        .expect("the UNKNOWN branch must exist");
    assert!(
        done_at < unknown_at,
        "the DONE branch must precede the UNKNOWN branch"
    );
    let done_arm = &body[done_at..unknown_at];
    assert!(
        done_arm.contains("nothing owed — waiting for the user"),
        "the DONE branch must name the empty-ledger answer: {done_arm}"
    );
    assert!(
        done_arm.contains("offer the agent made"),
        "the DONE branch must say an offer the agent made is not work owed: {done_arm}"
    );
    // The #499 ban must survive the edit: an empty ledger is not a licence to
    // re-bless the completed obligation as the live task.
    assert!(
        done_arm.contains("Do NOT restate the completed obligation as a directive"),
        "the DONE branch must keep the #499 ban: {done_arm}"
    );
}

/// #1295, second pass: the DONE branch must not ORDER a next step before it
/// permits none.
///
/// `8ebcd8511` added the empty-ledger permission but left the order in front of
/// it — `Say so in one line and name the NEXT actual work instead.` An order
/// followed by a permission reads as order-with-exception, and it kept
/// producing summaries whose §8 named work: measured 2026-12-28, 10 offenders
/// were written AFTER that commit landed on both profiles. The permission now
/// comes FIRST and the order applies only once something is actually owed.
#[test]
fn done_branch_does_not_order_a_next_step_before_permitting_none() {
    let prompts = crate::brain::agent::service::prompt_file::CompactionPrompts::compiled_default();
    let body = prompts.raw_body();
    let done_at = body.find("- DONE ").expect("the DONE branch must exist");
    let unknown_at = body
        .find("- UNKNOWN ")
        .expect("the UNKNOWN branch must exist");
    let done_arm = &body[done_at..unknown_at];
    let permit_at = done_arm
        .find("IF NOTHING IS OWED")
        .expect("the DONE branch must still permit an empty ledger");
    let order_at = done_arm
        .find("Only when something is genuinely still owed")
        .expect("the DONE branch must still say what to write when work IS owed");
    assert!(
        permit_at < order_at,
        "the empty-ledger permission must come BEFORE the order, or it reads as an \
         exception to it: {done_arm}"
    );
    // The contradiction itself is named and banned: the stamp form that 36 of
    // 187 stored DONE summaries carried (10 of them written after 8ebcd8511).
    assert!(
        done_arm.contains(
            "NEVER write a `next:` that claims nothing is owed AND names an outbound act"
        ),
        "the DONE branch must name the contradiction it forbids: {done_arm}"
    );
}
