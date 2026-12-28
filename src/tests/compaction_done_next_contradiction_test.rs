//! #1295 — the self-cancelling `next:` stamp.
//!
//! The compaction prompt permits exactly two answers for section 8 when section
//! 0 is `DONE`: the empty ledger (`nothing owed — waiting for the user`) or the
//! next REAL call. The summariser writes both at once:
//!
//! ```text
//! PROGRESS: … · next: none — deliver the final SUMMARY / DELTA report.
//! ```
//!
//! A resumed lane reads the imperative and re-emits a report the user already
//! has. Measured 2026-12-28 across both profiles: 36 `DONE` summaries carried
//! an empty `next:` that still named an outbound act, 10 of them written AFTER
//! the prompt-side permission landed in `8ebcd8511`.
//!
//! The guard repairs the stamp rather than trusting the prompt. It is
//! deliberately narrow: only a stamp whose `next:` claims NOTHING OWED *and*
//! opens with an outbound verb. Against both live stores it repaired 2 lines and
//! left 11 alone — every spared one was waiting on the owner or on a worker.

use crate::brain::agent::service::context::reconcile_done_next_stamp;

const OFFENDER: &str =
    "PROGRESS: nothing landed · next: none — deliver the final SUMMARY / DELTA report.\n";

#[test]
fn a_none_stamp_that_names_a_delivery_is_repaired_and_keeps_the_delivery() {
    let out = reconcile_done_next_stamp(OFFENDER);
    assert!(
        !out.contains("none —"),
        "the nothing-owed claim must be dropped: {out}"
    );
    assert!(
        out.contains("deliver the final SUMMARY / DELTA report."),
        "the named delivery must SURVIVE — erasing it is the worse error: {out}"
    );
    assert!(
        out.contains("if the user already has it, report that and do NOT repeat it"),
        "the repair must carry the anti-duplication clause: {out}"
    );
    assert!(
        out.starts_with("PROGRESS: nothing landed · next: deliver"),
        "the stamp shape must survive the repair: {out}"
    );
}

#[test]
fn the_nothing_owed_wording_is_covered_too() {
    let doc = "PROGRESS: x · next: nothing owed — report to parent.\n";
    let out = reconcile_done_next_stamp(doc);
    assert!(
        !out.contains("nothing owed —"),
        "claim must be dropped: {out}"
    );
    assert!(
        out.contains("report to parent."),
        "action must survive: {out}"
    );
}

#[test]
fn a_genuine_empty_ledger_is_untouched() {
    // The lawful answer the prompt asks for. Nothing to repair.
    for doc in [
        "PROGRESS: x · next: none\n",
        "PROGRESS: x · next: none owed — waiting for the user**\n",
        "PROGRESS: x · next: nothing owed — waiting for the user\n",
        "PROGRESS: x · next: none — nothing owed, waiting for the user\n",
    ] {
        assert_eq!(
            reconcile_done_next_stamp(doc),
            doc,
            "a lawful empty ledger must pass through byte-identical: {doc}"
        );
    }
}

#[test]
fn an_empty_claim_naming_someone_elses_act_is_untouched() {
    // These are the real lines the first, substring-based predicate wrongly
    // repaired against the live stores: neither names an act of the agent's.
    for doc in [
        "PROGRESS: x · next: nothing owed; wait for worker's #297 item-2 report\n",
        "PROGRESS: x · next: none — wait for the next HQ dispatch\n",
        "PROGRESS: x · next: nothing owed; awaiting owner `/execute`.\n",
        "PROGRESS: x · next: none owed — #370 is the worker's\n",
    ] {
        assert_eq!(
            reconcile_done_next_stamp(doc),
            doc,
            "an act belonging to the owner or a worker is not a contradiction: {doc}"
        );
    }
}

#[test]
fn a_negated_tail_is_not_an_order() {
    // `write nothing` opens with an outbound verb and denies it in the same
    // breath; repairing it would mint the claim the line denies.
    for doc in [
        "PROGRESS: x · next: none — write nothing further\n",
        "PROGRESS: x · next: none — no action needed\n",
    ] {
        assert_eq!(
            reconcile_done_next_stamp(doc),
            doc,
            "a negated tail states no owed act: {doc}"
        );
    }
}

#[test]
fn a_real_next_step_is_never_touched() {
    let doc = "PROGRESS: x · next: edit `src/foo.rs:12` — drop the guard\n";
    assert_eq!(reconcile_done_next_stamp(doc), doc);
}

#[test]
fn a_fenced_quotation_of_the_shape_is_content_not_a_stamp() {
    let doc =
        "PROGRESS: x · next: none\n\n```\nPROGRESS: x · next: none — deliver the report.\n```\n";
    assert_eq!(
        reconcile_done_next_stamp(doc),
        doc,
        "a fenced sample that quotes the shape must not be rewritten"
    );
}

#[test]
fn a_non_progress_line_carrying_the_shape_is_untouched() {
    let doc = "Some prose: next: none — deliver the report.\n";
    assert_eq!(
        reconcile_done_next_stamp(doc),
        doc,
        "only a PROGRESS: stamp is in scope"
    );
}

#[test]
fn the_repair_is_idempotent() {
    let once = reconcile_done_next_stamp(OFFENDER);
    let twice = reconcile_done_next_stamp(&once);
    assert_eq!(once, twice, "a repaired stamp must not be repaired again");
}

#[test]
fn a_document_with_no_stamp_is_returned_unchanged() {
    let doc = "## 0. IMMEDIATE TASK\n**Obligation status: DONE**\n\nNo stamp here.\n";
    assert_eq!(reconcile_done_next_stamp(doc), doc);
}
