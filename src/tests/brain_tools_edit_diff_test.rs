//! #1296: the `edit_file` / `hashline_edit` receipt diff must be a real patch.
//!
//! The renderer this replaced was a "how far ahead does the other line appear"
//! heuristic, not an LCS. On a reordering it emitted `+ b` / `- b` for the same
//! line and never named the line that actually moved, so its output did not
//! replay: applying the receipt to the old file did NOT reproduce the new one
//! (measured 600/600 invalid on adjacent swaps, 38.3% over 8,000 random pairs).
//!
//! Every leg here is a REPLAY assertion — parse the receipt as a patch, apply
//! it to the old content, demand the new content back — because "the diff
//! looks plausible" is exactly the property that already failed.
//!
//! `build_edit_diff` caps at 40 diff lines. A capped receipt is NOT a patch, so
//! truncation is now announced (`DIFF_TRUNCATED_MARKER`) and those cases are
//! counted and skipped explicitly rather than being read as a pass.

use crate::brain::tools::edit::{
    DIFF_TRUNCATED_MARKER, EditTool, build_batch_diff, build_edit_diff,
};
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};
use serde_json::json;
use std::fs;
use tempfile::TempDir;
use uuid::Uuid;

/// Deterministic xorshift64 — a property test needs no `rand` dependency, and
/// a fixed seed makes a failure reproducible from the seed alone.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // xorshift64 must not start at 0.
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Uniform in `0..n`.
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    /// Uniform in `lo..=hi`.
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// Apply a unified diff (as emitted by [`build_edit_diff`]) to `old` and return
/// the result. Errors on anything that is not a well-formed patch or that does
/// not apply — a receipt the reader cannot replay must not slip through.
fn replay(old: &[&str], diff: &str) -> Result<Vec<String>, String> {
    let lines: Vec<&str> = diff.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cursor = 0usize; // index into `old`
    let mut i = 0usize;

    while i < lines.len() {
        let header = lines[i];
        if !header.starts_with("@@ -") {
            return Err(format!("not a hunk header: {header:?}"));
        }
        i += 1;
        let inner = header[4..]
            .split(" @@")
            .next()
            .ok_or_else(|| format!("malformed header: {header:?}"))?;
        let (old_range, new_range) = inner
            .split_once(" +")
            .ok_or_else(|| format!("header without old/new: {header:?}"))?;
        let (old_start, old_len) = parse_range(old_range, header)?;
        let (_new_start, new_len) = parse_range(new_range, header)?;

        // A zero-length old range names the line BEFORE its insertion point;
        // otherwise `old_start` is a 1-based line number.
        let start = if old_len == 0 {
            old_start
        } else {
            old_start - 1
        };
        if start < cursor {
            return Err(format!(
                "hunks out of order at line {i} (start {start} < {cursor})"
            ));
        }
        while cursor < start {
            out.push(old[cursor].to_string());
            cursor += 1;
        }

        let (mut done_old, mut done_new) = (0usize, 0usize);
        while done_old < old_len || done_new < new_len {
            let line = *lines.get(i).ok_or_else(|| {
                format!("hunk ended early: {done_old}/{old_len} old, {done_new}/{new_len} new")
            })?;
            i += 1;
            let (tag, body) = line
                .split_at_checked(2)
                .ok_or_else(|| format!("diff line shorter than two chars: {line:?}"))?;
            match tag {
                "  " => {
                    let expect = old
                        .get(cursor)
                        .ok_or_else(|| format!("context past end of old at {cursor}"))?;
                    if *expect != body {
                        return Err(format!(
                            "context mismatch at {cursor}: {expect:?} != {body:?}"
                        ));
                    }
                    out.push(body.to_string());
                    cursor += 1;
                    done_old += 1;
                    done_new += 1;
                }
                "- " => {
                    let expect = old
                        .get(cursor)
                        .ok_or_else(|| format!("delete past end of old at {cursor}"))?;
                    if *expect != body {
                        return Err(format!(
                            "delete mismatch at {cursor}: {expect:?} != {body:?}"
                        ));
                    }
                    cursor += 1;
                    done_old += 1;
                }
                "+ " => {
                    out.push(body.to_string());
                    done_new += 1;
                }
                other => return Err(format!("unexpected diff line prefix {other:?}: {line:?}")),
            }
        }
    }

    while cursor < old.len() {
        out.push(old[cursor].to_string());
        cursor += 1;
    }
    Ok(out)
}

fn parse_range(text: &str, header: &str) -> Result<(usize, usize), String> {
    let (start, len) = text
        .split_once(',')
        .ok_or_else(|| format!("range without a length: {header:?}"))?;
    let start = start
        .parse::<usize>()
        .map_err(|e| format!("bad start in {header:?}: {e}"))?;
    let len = len
        .parse::<usize>()
        .map_err(|e| format!("bad length in {header:?}: {e}"))?;
    Ok((start, len))
}

/// Lines that consume the [`MAX_DIFF_LINES`] budget: everything except the
/// `@@` hunk headers and the truncation marker itself. The cap counts diff
/// BODY — a 20-line rewrite is 40 body lines and fits exactly, while its
/// `@@` header does not spend budget — so a test asserting the cap counts
/// these, not `diff.lines()`.
fn budgeted_lines(diff: &str) -> usize {
    diff.lines()
        .filter(|l| !l.starts_with("@@") && *l != DIFF_TRUNCATED_MARKER)
        .count()
}

/// Replay a single `old` → `new` pair rendered by [`build_edit_diff`], or
/// `None` when the receipt was truncated (which the marker announces).
fn replay_pair(old: &[&str], new: &[&str]) -> Option<Result<Vec<String>, String>> {
    let old_text = old.join("\n");
    let new_text = new.join("\n");
    let diff = build_edit_diff(&old_text, &new_text);
    if diff.contains(DIFF_TRUNCATED_MARKER) {
        return None;
    }
    Some(replay(old, &diff).map(|got| {
        assert_eq!(
            got,
            new.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "the receipt must replay to the new content\ndiff:\n{diff}"
        );
        got
    }))
}

/// Split a batch receipt into `(entry index, block)` pairs and replay each
/// block against the previous entry's output, in order.
fn replay_batch(content: &str, receipt: &str) -> Result<Vec<String>, String> {
    let mut current: Vec<String> = content.lines().map(|s| s.to_string()).collect();
    let lines: Vec<&str> = receipt.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let label = lines[i];
        i += 1;
        if !label.starts_with("edits[") || !label.contains("]:") {
            return Err(format!("expected an `edits[i]:` label, got {label:?}"));
        }
        if label.ends_with("(no change)") {
            continue;
        }

        let mut block = String::new();
        while i < lines.len() && !lines[i].starts_with("edits[") {
            block.push_str(lines[i]);
            block.push('\n');
            i += 1;
        }
        if block.is_empty() {
            return Err(format!("entry label with no diff under it: {label:?}"));
        }
        let old_refs: Vec<&str> = current.iter().map(String::as_str).collect();
        current = replay(&old_refs, &block)?;
    }
    Ok(current)
}

fn context(dir: &TempDir) -> ToolExecutionContext {
    ToolExecutionContext::new(Uuid::new_v4()).with_working_directory(dir.path().to_path_buf())
}

fn fixture(content: &str) -> (TempDir, std::path::PathBuf) {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("doc.txt");
    fs::write(&path, content).unwrap();
    (temp, path)
}

/// The headline regression: swapping `a` and `b` in `a\nb\nc\nd` must name `a`,
/// and must not render as `+ b` / `- b` (the old output, which said `b` was
/// both added and removed and never mentioned `a` at all).
#[test]
fn swap_of_two_adjacent_lines_renders_faithfully() {
    let old = ["a", "b", "c", "d"];
    let diff = build_edit_diff("a\nb\nc\nd", "b\na\nc\nd");

    assert!(
        !diff.contains(DIFF_TRUNCATED_MARKER),
        "a 4-line swap must fit the 40-line cap: {diff}"
    );
    assert!(
        diff.contains("- a") || diff.contains("+ a"),
        "the line that actually moved (`a`) must be named: {diff}"
    );
    assert!(
        !(diff.contains("+ b\n") && diff.contains("- b\n")),
        "`b` must not be shown as both added and removed: {diff}"
    );
    assert_eq!(
        replay(&old, &diff).unwrap(),
        vec!["b", "a", "c", "d"],
        "the swap receipt must replay:\n{diff}"
    );
}

/// The positive control: a plain single-line replace still renders as a patch.
/// Without this leg a renderer that only handled reorderings could pass.
#[test]
fn a_plain_replacement_still_renders_and_replays() {
    let diff = build_edit_diff("alpha\nbeta\ngamma\n", "alpha\nBETA\ngamma\n");
    assert!(
        diff.contains("- beta"),
        "the replaced line must be shown: {diff}"
    );
    assert!(
        diff.contains("+ BETA"),
        "the new line must be shown: {diff}"
    );
    assert!(
        diff.starts_with("@@ -1,"),
        "a real hunk header is required: {diff}"
    );
    assert_eq!(
        replay(&["alpha", "beta", "gamma"], &diff).unwrap(),
        vec!["alpha", "BETA", "gamma"],
        "a plain replace must replay:\n{diff}"
    );
}

/// Insert, delete and no-op all replay too — the three operations the old
/// heuristic happened to get right, so they must not regress.
#[test]
fn insert_delete_and_noop_replay() {
    for (old, new) in [
        (vec!["a", "b", "c"], vec!["a", "x", "b", "c"]),
        (vec!["a", "b", "c"], vec!["a", "c"]),
        (vec!["a", "b", "c"], vec!["a", "b", "c"]),
    ] {
        let result = replay_pair(&old, &new).expect("small edits must not truncate");
        result.expect("must replay");
    }

    // The no-op case: no change means an empty receipt, not a bogus hunk.
    assert_eq!(build_edit_diff("a\nb\nc", "a\nb\nc"), "");
}

/// The cap counts diff BODY, so a change that needs exactly 40 body lines is
/// NOT truncated — it is a complete patch and must replay. This is the leg
/// that keeps the cap from over-reporting truncation: a renderer that marked
/// every large edit would skip the property instead of passing it.
#[test]
fn a_change_of_exactly_the_cap_is_complete_and_replays() {
    let old: Vec<String> = (0..20).map(|i| format!("old-{i}")).collect();
    let new: Vec<String> = (0..20).map(|i| format!("new-{i}")).collect();
    let diff = build_edit_diff(&old.join("\n"), &new.join("\n"));

    assert_eq!(
        budgeted_lines(&diff),
        40,
        "20 deletions + 20 insertions is exactly the cap: {diff}"
    );
    assert!(
        !diff.contains(DIFF_TRUNCATED_MARKER),
        "an exact fit is complete, not truncated: {diff}"
    );
    let old_refs: Vec<&str> = old.iter().map(String::as_str).collect();
    assert_eq!(
        replay(&old_refs, &diff).unwrap(),
        new,
        "an exact-fit receipt must still replay: {diff}"
    );
}

/// The replay property over randomized `old`/`new` pairs drawn from a small
/// alphabet — the case where a heuristic has no anchor to cling to.
#[test]
fn random_old_new_pairs_replay() {
    let mut rng = Rng::new(0x1296_0001);
    let alphabet = ["a", "b", "c", "d"];
    let (mut cases, mut skipped, mut bad) = (0usize, 0usize, 0usize);

    for _ in 0..2_000 {
        let old_len = rng.range(1, 7);
        let new_len = rng.range(1, 7);
        let old: Vec<&str> = (0..old_len).map(|_| *rng.pick(&alphabet)).collect();
        let new: Vec<&str> = (0..new_len).map(|_| *rng.pick(&alphabet)).collect();
        cases += 1;

        match replay_pair(&old, &new) {
            None => skipped += 1,
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                bad += 1;
                if bad <= 3 {
                    eprintln!("pair failed to replay: {old:?} -> {new:?}: {e}");
                }
            }
        }
    }

    assert_eq!(
        bad, 0,
        "{bad} of {cases} random pairs did not replay ({skipped} skipped as truncated)"
    );
    assert!(
        skipped < cases / 10,
        "the cap must not swallow the property: {skipped} of {cases} skipped as truncated"
    );
}

/// The three reordering classes the issue measured at 100% / 91.2% / 68.8%
/// invalid. Every one of them must now replay.
#[test]
fn reordering_operations_replay() {
    let mut rng = Rng::new(0x1296_0002);
    let (mut cases, mut skipped, mut bad) = (0usize, 0usize, 0usize);

    for round in 0..1_800 {
        let len = rng.range(6, 20);
        let old: Vec<String> = (0..len).map(|i| format!("line-{i}")).collect();
        let mut new = old.clone();

        match round % 3 {
            0 => {
                // Swap two adjacent lines (measured 600/600 invalid before).
                let i = rng.below(len - 1);
                new.swap(i, i + 1);
            }
            1 => {
                // Move one line elsewhere (measured 91.2% invalid before).
                let from = rng.below(len);
                let line = new.remove(from);
                let to = rng.below(new.len() + 1);
                new.insert(to, line);
            }
            _ => {
                // Reverse a small block in place (measured 68.8% invalid).
                let start = rng.below(len - 2);
                let span = rng.range(2, 4.min(len - start));
                new[start..start + span].reverse();
            }
        }
        if new == old {
            continue;
        }

        let old_refs: Vec<&str> = old.iter().map(String::as_str).collect();
        let new_refs: Vec<&str> = new.iter().map(String::as_str).collect();
        cases += 1;

        match replay_pair(&old_refs, &new_refs) {
            None => skipped += 1,
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                bad += 1;
                if bad <= 3 {
                    eprintln!("reorder failed to replay: {old:?} -> {new:?}: {e}");
                }
            }
        }
    }

    assert!(cases > 1_500, "the generator must produce cases: {cases}");
    assert_eq!(
        bad, 0,
        "{bad} of {cases} reorderings did not replay ({skipped} skipped as truncated)"
    );
    assert!(
        skipped < cases / 10,
        "the cap must not swallow the reorderings: {skipped} of {cases} skipped"
    );
}

/// When the change does not fit the 40-line cap the receipt says so, and says
/// the diff is NOT replayable — so a caller (and this test suite) can tell a
/// partial receipt from a complete one instead of silently trusting it.
#[test]
fn a_large_change_is_marked_not_replayable_rather_than_silently_wrong() {
    let old: Vec<String> = (0..100).map(|i| format!("line-{i}")).collect();
    let new: Vec<String> = (0..100)
        .map(|i| {
            if (10..80).contains(&i) {
                format!("changed-{i}")
            } else {
                format!("line-{i}")
            }
        })
        .collect();
    let diff = build_edit_diff(&old.join("\n"), &new.join("\n"));

    assert!(
        diff.contains(DIFF_TRUNCATED_MARKER),
        "a 70-line change cannot fit 40 lines and must be marked: {diff}"
    );
    assert!(
        DIFF_TRUNCATED_MARKER.contains("not replayable"),
        "the marker must say the receipt is not a patch: {DIFF_TRUNCATED_MARKER}"
    );
    // The marker is the last thing emitted — nothing trails a truncated receipt
    // that a reader could mistake for the rest of the change.
    assert!(
        diff.trim_end().ends_with(DIFF_TRUNCATED_MARKER),
        "the marker must close the receipt: {diff}"
    );
    let body = budgeted_lines(&diff);
    assert!(
        body <= 40,
        "the 40-line body cap must hold even cut short: {body} body lines"
    );
    // The cut landed mid-hunk: the marker must not sit under a header whose
    // body was withheld, or the receipt would read as a hunk that says nothing.
    assert!(
        diff.lines().any(|l| l.starts_with("- ")),
        "the diff must carry the part that DID fit: {diff}"
    );
}

/// The LCS table is capped (`MAX_LCS_CELLS`). Above the cap the middle renders
/// as one whole-block delete group then one whole-block insert group: coarser
/// than an LCS, but still a correct patch rather than garbage — and the receipt
/// is marked truncated, so nothing claims it is replayable.
///
/// 1,001 × 1,001 middles are just over 1M cells, which would also be a slow
/// DP if the cap did not hold — so this leg is a runtime witness that the cap
/// exists, not only a shape assertion.
#[test]
fn an_oversized_lcs_middle_falls_back_to_a_block_and_is_marked() {
    let old: Vec<String> = (0..1_001).map(|i| format!("old-{i}")).collect();
    let new: Vec<String> = (0..1_001).map(|i| format!("new-{i}")).collect();
    let diff = build_edit_diff(&old.join("\n"), &new.join("\n"));

    assert!(
        diff.contains(DIFF_TRUNCATED_MARKER),
        "a 2,002-body-line diff cannot fit 40 lines"
    );
    // The fallback emits the deletes as one block, then the inserts — so the
    // first body lines are a run of `- ` and no `+ ` appears among them.
    let first: Vec<&str> = diff
        .lines()
        .filter(|l| !l.starts_with("@@"))
        .take(5)
        .collect();
    assert!(
        first.len() == 5 && first.iter().all(|l| l.starts_with("- ")),
        "the block fallback deletes first, got {first:?}"
    );
    assert!(
        budgeted_lines(&diff) <= 40,
        "the cap must hold after the fallback: {}",
        budgeted_lines(&diff)
    );
}

/// A batch receipt shows each entry's OWN effect, labelled by index — the
/// chain `alpha → ALPHA-ONE → ALPHA-CHAINED` must name BOTH entries, not the
/// net `- alpha` / `+ ALPHA-CHAINED` the old receipt printed.
#[tokio::test]
async fn a_chained_batch_receipt_names_both_entries() {
    let (temp, path) = fixture("alpha\nbeta\n");
    let tool = EditTool;

    let result = tool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "edits": [
                    {"old_text": "alpha", "new_text": "ALPHA-ONE"},
                    {"old_text": "ALPHA-ONE", "new_text": "ALPHA-CHAINED"}
                ]
            }),
            &context(&temp),
        )
        .await
        .unwrap();
    assert!(result.success, "the chain must apply: {:?}", result.error);
    assert_eq!(fs::read_to_string(&path).unwrap(), "ALPHA-CHAINED\nbeta\n");

    let out = result.output;
    assert!(
        out.contains("2 edits applied"),
        "the count must still be reported: {out}"
    );
    assert!(
        out.contains("edits[0]:") && out.contains("edits[1]:"),
        "each entry must be labelled by its index: {out}"
    );
    assert!(
        out.contains("ALPHA-ONE"),
        "the intermediate the chain passed through must be visible: {out}"
    );
    assert!(
        out.contains("ALPHA-CHAINED"),
        "the final value must be visible: {out}"
    );

    let body = out.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    let replayed = replay_batch("alpha\nbeta\n", body)
        .unwrap_or_else(|e| panic!("batch receipt must replay entry by entry: {e}\n{out}"));
    assert_eq!(
        replayed,
        vec!["ALPHA-CHAINED".to_string(), "beta".to_string()],
        "the receipts applied in order must reproduce the file: {out}"
    );
}

/// The batch renderer at the unit level: replaying `snapshots` entry by entry
/// reproduces the final buffer, and an entry that changed nothing says so.
#[test]
fn batch_diff_replays_per_entry_and_marks_no_change() {
    let content = "one\ntwo\nthree\n";
    let snapshots = vec![
        "ONE\ntwo\nthree\n".to_string(),
        "ONE\nTWO\nthree\n".to_string(),
    ];
    let diff = build_batch_diff(content, &snapshots);
    assert!(!diff.contains(DIFF_TRUNCATED_MARKER), "must fit: {diff}");
    assert!(diff.contains("edits[0]:"), "{diff}");
    assert!(diff.contains("edits[1]:"), "{diff}");

    let replayed = replay_batch(content, &diff).expect("batch diff must replay");
    assert_eq!(
        replayed,
        vec!["ONE".to_string(), "TWO".to_string(), "three".to_string()]
    );

    // An entry whose edit leaves the buffer byte-identical still gets a label,
    // marked as no change rather than printing a bare heading.
    let same = vec!["one\ntwo\nthree\n".to_string()];
    let noop = build_batch_diff(content, &same);
    assert!(noop.contains("edits[0]: (no change)"), "{noop}");
    let replayed = replay_batch(content, &noop).expect("a no-change entry must replay");
    assert_eq!(
        replayed,
        vec!["one".to_string(), "two".to_string(), "three".to_string()]
    );
}

/// The batch shares one global 40-line cap across entries: a batch too large
/// for it is marked truncated and says the receipt is not replayable.
#[test]
fn a_batch_over_the_cap_is_marked_not_replayable() {
    let content: String = (0..80).map(|i| format!("line-{i}\n")).collect();
    let snapshots: Vec<String> = (0..8)
        .map(|e| {
            (0..80)
                .map(|i| {
                    if i % 10 == e {
                        format!("changed-{e}-{i}\n")
                    } else {
                        format!("line-{i}\n")
                    }
                })
                .collect()
        })
        .collect();
    let diff = build_batch_diff(&content, &snapshots);

    assert!(
        diff.contains(DIFF_TRUNCATED_MARKER),
        "the global cap must apply to a batch too: {diff}"
    );
    assert!(
        diff.trim_end().ends_with(DIFF_TRUNCATED_MARKER),
        "the marker must close the truncated receipt: {diff}"
    );
    assert!(
        budgeted_lines(&diff) <= 40,
        "the global body cap must hold: {} body lines",
        budgeted_lines(&diff)
    );
}

/// The single-pair receipt wording is pinned by
/// `brain_tools_edit_batch_test.rs:198`; this restates the diff half of that
/// contract — a single pair gets a bare patch, with no `edits[i]:` labels and
/// no `edits applied` note smuggled in.
#[tokio::test]
async fn a_single_pair_receipt_carries_a_bare_patch_not_batch_labels() {
    let (temp, path) = fixture("one\ntwo\n");
    let result = EditTool
        .execute(
            json!({
                "path": path.to_str().unwrap(),
                "old_text": "one",
                "new_text": "ONE"
            }),
            &context(&temp),
        )
        .await
        .unwrap();
    assert!(
        result.success,
        "single-pair edit must work: {:?}",
        result.error
    );

    let out = result.output;
    assert!(out.starts_with("Successfully edited "), "{out}");
    assert!(out.contains("Lines: 2 → 2"), "{out}");
    assert!(!out.contains("edits applied"), "{out}");
    assert!(!out.contains("edits[0]:"), "{out}");
    assert!(out.contains("- one") && out.contains("+ ONE"), "{out}");

    let diff = out
        .split_once("Lines: 2 → 2\n")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    assert!(!diff.is_empty(), "the receipt must carry a diff: {out}");
    assert_eq!(
        replay(&["one", "two"], diff).unwrap(),
        vec!["ONE".to_string(), "two".to_string()],
        "a single-pair receipt must replay:\n{out}"
    );
}
