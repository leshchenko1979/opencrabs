# #1141 trace + fix plan (working note, deleted before the final commit)

## Verified chain (matches the issue's correction comment)

1. `src/brain/tools/subagent/spawn.rs:1010` `else if interrupted_by_shutdown` —
   stamps `status.mark_interrupted()` (line 1034) and delivers nothing.
2. `SubAgentState::is_terminal()` includes `Interrupted`.
3. `crates/subagent-core/src/work_status.rs` `WorkState::Interrupted` is terminal,
   so boot reconcile's `!s.state.is_terminal()` (`reconcile.rs:208`) skips the record.
4. `record_interrupted_if_unfinished` (`manager.rs:349`) returns false on a terminal
   record — the drain's `0 recorded interrupted` is benign, as the issue says.

Net: the only path that knows about the interruption is the one that stays silent.

## Approach chosen: (b) — durable pending report from the shutdown leg

Why (b) over (a):
- (a) needs a "reported exactly once" marker anyway. `Interrupted` records from a
  *shutdown* and from a *previous boot pass* both carry a `finish.completed_at`
  from a process that has already exited, so **time cannot distinguish them**.
  Any (a) fix must therefore invent a persisted marker.
- The tombstone table (`pending_tombstones`) already IS that marker, and
  `redeliver_persisted_tombstones` already delivers-and-clears it. Reusing it
  means one durable mechanism, not two.
- Exactly-once falls out of the existing contract: the row is cleared the moment
  the report reaches a route; while no route exists it parks (in memory only),
  so a boot loop re-offers without ever re-delivering a notice to the parent.

## Design

- New `pub(crate) async fn queue_shutdown_interruption(status: &WorkStatus)` in
  `restart_recovery.rs`: builds the message via the existing
  `subagent_interrupted_message` (one wording source) and calls `persist_tombstone`.
- Call site: `SubAgentManager::drain_for_shutdown` step 3, for each drained child
  whose record now reads `Interrupted`. The drain already has the ids, and the
  record on disk is the authority (a child that completed naturally says
  `Completed` and is skipped).
- Boot: nothing to add — `redeliver_persisted_tombstones` already runs in
  `recover()`.
- Do NOT touch `is_terminal()`, `written_during_pass`, or the reconcile predicate.

## Regression test

`src/tests/subagent_shutdown_interrupt_notice_test.rs`:
- write a `Running` agent record, run the shutdown-interruption path
  (mark_interrupted + queue), assert one tombstone row exists;
- run `redeliver_persisted_tombstones` with a route installed → exactly one
  notice, row cleared;
- run it a second time → zero notices.
