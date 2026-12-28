//! Which lines of a compaction marker carry its own self-cancelling stamp.
//!
//! One question, asked from four places: the summariser's apply rewrites the
//! marker it is writing ([`reconcile_done_next_stamp`] from
//! `service::context`), the reload path rewrites every marker it loads
//! ([`MessageRepository::load_compaction_window`]), and the #1022 obligation
//! stripper shares [`marker_head`] so both read a line's head the same way.
//! Two copies of that rule would drift (#854, #987's lesson), so it lives here.
//!
//! The predicate and its incident history are in [`reconcile_done_next_stamp`].
//!
//! [`MessageRepository::load_compaction_window`]: crate::db::MessageRepository::load_compaction_window

/// The imperative verbs that make a "nothing owed" stamp self-cancelling
/// (#1295).
///
/// Matched as the FIRST word of the named act, never as a substring: the real
/// offenders read `deliver the final SUMMARY …` and `report to parent.`, while
/// `none — wait for the worker's report` and `none — the item is already filed`
/// name somebody ELSE's act and are lawful. A substring list repaired those two
/// as well (measured against both stores 2026-12-28), which is why the
/// predicate anchors on the verb that opens the clause.
const OUTBOUND_ACTS: &[&str] = &[
    "deliver", "send", "post", "report", "push", "comment", "notify", "close", "paste", "reply",
    "emit", "file", "write",
];

/// Neutralise the self-cancelling `next:` stamp (#1295).
///
/// The compaction prompt allows exactly two answers for section 8 when section
/// 0 is DONE — the empty ledger (`nothing owed — waiting for the user`) or the
/// next REAL call — and the summariser routinely writes both at once:
///
/// ```text
/// PROGRESS: … · next: none — deliver the final SUMMARY / DELTA report.
/// ```
///
/// The claim and the order share one line, so a resumed lane reads the order
/// (it is the imperative) and re-emits a report the user already has. Measured
/// 2026-12-28 across both profiles: 36 `DONE` summaries carried this shape, and
/// 10 of them were written AFTER the prompt-side permission landed in
/// `8ebcd8511` — a prompt is a hint, this is the guarantee.
///
/// Repair, never erasure: the "nothing owed" CLAIM is dropped and the named
/// action kept, because deleting a genuinely owed delivery is the worse error.
/// Left untouched when the stamp names no outbound act (a bare `next: none`),
/// when the line is not a `PROGRESS:` stamp, and inside every fenced block — a
/// document that quotes the shape is content, not a live stamp. Idempotent: the
/// repaired line carries no `none —` prefix to match again.
///
/// Runs at BOTH ends of a marker's life, because either alone leaves the
/// incident uncovered (#1311): the apply repairs the marker being written, and
/// the reload path repairs a stored one before any consumer reads it — a lane
/// that resumes a two-day-old marker never passes through an apply.
pub(crate) fn reconcile_done_next_stamp(document: &str) -> String {
    let mut out = String::with_capacity(document.len() + 160);
    let mut fence: Option<char> = None;
    let mut changed = false;
    for line in document.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        let was_fenced = fence.is_some();
        match (fence, marker) {
            (None, Some(c)) => fence = Some(c),
            (Some(c), Some(c2)) if c == c2 => fence = None,
            _ => {}
        }
        if was_fenced || marker.is_some() || !marker_head(line).starts_with("progress:") {
            out.push_str(line);
            continue;
        }
        match repaired_stamp_line(line) {
            Some(fixed) => {
                out.push_str(&fixed);
                changed = true;
            }
            None => out.push_str(line),
        }
    }
    if changed { out } else { document.to_string() }
}

/// One `PROGRESS:` line → itself with a self-cancelling `next:` neutralised,
/// or `None` when it is already coherent.
fn repaired_stamp_line(line: &str) -> Option<String> {
    let newline = line.ends_with('\n');
    let body = line.trim_end_matches(['\n', '\r']);
    let lower = body.to_ascii_lowercase();
    let at = lower.find("next:")?;
    let rest = body[at + "next:".len()..].trim_start();
    let rest_lower = rest.to_ascii_lowercase();

    // Only the "nothing owed" claim is in scope. The word boundary matters:
    // `nonetheless …` must not be read as the claim `none`.
    let claim = if rest_lower.starts_with("nothing owed") {
        "nothing owed"
    } else if rest_lower.starts_with("none")
        && !rest_lower[4..].starts_with(|c: char| c.is_alphanumeric())
    {
        "none"
    } else {
        return None;
    };

    let tail = rest[claim.len()..]
        .trim_start_matches([' ', '—', '–', '-', ':', ',', '(', ')'])
        .trim();
    // A bare claim is the lawful empty ledger, and an action it does not name
    // is none of this guard's business.
    if tail.is_empty() || !names_an_outbound_act(tail) {
        return None;
    }
    // A tail that is itself a negation — `write nothing`, `no action` — is not
    // an order. Repairing it would mint the claim it denies.
    let tail_lower = tail.to_ascii_lowercase();
    if tail_lower.contains("nothing") || tail_lower.starts_with("no ") {
        return None;
    }

    let head = &body[..at];
    let repaired = format!(
        "{head}next: {tail} (the \"{claim}\" prefix was dropped: section 0 is DONE, yet this \
         action is named, so it is owed — if the user already has it, report that and do NOT \
         repeat it)"
    );
    Some(if newline {
        format!("{repaired}\n")
    } else {
        repaired
    })
}

/// Does the named act OPEN with an outbound verb — a send, a report, a close?
///
/// First-word only, and the word may be a gerund (`delivering`). `report to
/// parent.` matches; `wait for the worker's report` does not.
fn names_an_outbound_act(text: &str) -> bool {
    let low = text.trim_start().to_ascii_lowercase();
    let first: String = low.chars().take_while(|c| c.is_alphabetic()).collect();
    let stem = first.trim_end_matches("ing");
    OUTBOUND_ACTS
        .iter()
        .any(|act| *act == first || *act == stem)
}

/// A line's start with its markdown decoration stripped, lowercased:
/// `**Obligation status: OPEN**` and `- **CONTINUE THIS TASK:** ...` both
/// reduce to the bare phrase.
pub(crate) fn marker_head(line: &str) -> String {
    line.trim()
        .trim_start_matches(['#', '-', '*', '_', '>', ' '])
        .to_ascii_lowercase()
}
