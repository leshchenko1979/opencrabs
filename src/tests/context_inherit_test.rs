//! #1357: `session_context` carries across a channel session replacement.
//!
//! A channel session is replaced on idle expiry or on `/new` (non-owner) and
//! every replacement gets a **new uuid** — so the successor's store path
//! (`context_<uuid>.json`) pointed at a file that could not exist, and
//! `ContextStore::load` answers a missing path with an empty store rather than
//! an error. The loss was silent. `working_directory` already survives through
//! `create_channel_session`'s `inherit_wd_from`; these arms pin the same
//! carry-over for context.
//!
//! Every test runs under `with_home_override_async` on a `tempfile` directory:
//! the store path resolves through `opencrabs_home()`, so a test that forgot
//! the override would read and write the LIVE profile's stores. That is a hard
//! violation, not a flake.
//!
//! One arm per guard, because they have four different rules — same-id no-op,
//! existing-target no-clobber, absent-predecessor no-file, source preservation,
//! and the happy path.

use crate::brain::tools::context::{inherit_for_new_session, store_path_for};
use crate::config::profile::with_home_override_async;
use serde_json::Value;
use std::path::Path;
use tempfile::tempdir;

const PRIOR: &str = "prior-session-1357";

/// A real store body: one variable, one fact, one decision.
///
/// Written as raw JSON rather than through `ContextStore` because the store's
/// `variables`/`decisions` fields are private to its module — and a copy test
/// must not require widening that visibility. The shape is the persisted one:
/// `created_at`/`updated_at` are required, `description`/`tags` are optional.
fn prior_store_json(session_id: &str) -> String {
    format!(
        r#"{{
  "session_id": "{session_id}",
  "variables": {{
    "carried_key": {{
      "key": "carried_key",
      "value": "carried_value",
      "created_at": "2027-01-01T00:00:00Z",
      "updated_at": "2027-01-01T00:00:00Z"
    }}
  }},
  "facts": ["the clippy sweep is half done"],
  "decisions": ["shape 1: copy at replacement"],
  "created_at": "2027-01-01T00:00:00Z",
  "updated_at": "2027-01-01T00:00:00Z"
}}"#
    )
}

fn write_store_at(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create store dir");
    }
    std::fs::write(path, body).expect("write store");
}

fn write_prior_store(session_id: &str) {
    write_store_at(&store_path_for(session_id), &prior_store_json(session_id));
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read store")
}

fn parsed(path: &Path) -> Value {
    serde_json::from_str(&read(path)).expect("parse store")
}

/// Guard 1 (happy path) plus the identity rewrite: a successor whose row
/// already exists inherits the predecessor's variables, facts and decisions,
/// and the copied store names the NEW uuid — not the predecessor's.
///
/// The `session_id` assertion is what proves `load` rewrote the identity on the
/// way through. Without it the file could be a byte copy carrying the old id,
/// and the successor's filename would disagree with its contents.
#[tokio::test]
async fn context_is_inherited_into_the_successor_under_its_own_uuid() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        write_prior_store(PRIOR);
        let successor = "successor-session-1357";

        let copied = inherit_for_new_session(PRIOR, successor).await;
        assert!(copied, "a populated predecessor must be inherited");

        let new_path = store_path_for(successor);
        assert!(new_path.exists(), "the successor must have a store");

        let store = parsed(&new_path);
        assert_eq!(
            store["variables"]["carried_key"]["value"], "carried_value",
            "the variable must carry over with its value"
        );
        assert_eq!(
            store["facts"][0], "the clippy sweep is half done",
            "facts must carry over"
        );
        assert_eq!(
            store["decisions"][0], "shape 1: copy at replacement",
            "decisions must carry over"
        );
        assert_eq!(
            store["session_id"], successor,
            "the copied store must carry the SUCCESSOR uuid"
        );
    })
    .await;
}

/// Guard 2: an existing target store is never clobbered.
///
/// This is the arm that matters under `insert_or_resolve_channel_session`
/// (#1721) — the losing racer joins the winner's row, so it must not overwrite
/// a store the winner may already be writing. Asserted byte-identical, not
/// merely "still present": a merge instead of a skip would pass a presence
/// check and still corrupt the winner.
#[tokio::test]
async fn an_existing_successor_store_is_never_clobbered() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        write_prior_store(PRIOR);
        let successor = "successor-already-written";

        // The winner's store, written first.
        write_store_at(
            &store_path_for(successor),
            &prior_store_json(successor).replace("carried", "winner"),
        );
        let before = read(&store_path_for(successor));

        let copied = inherit_for_new_session(PRIOR, successor).await;
        assert!(!copied, "an occupied target must report no copy");

        let after = read(&store_path_for(successor));
        assert_eq!(
            before, after,
            "the existing store must be byte-identical, not merged"
        );
        assert!(
            after.contains("winner_value"),
            "the winner's variable must survive, got: {after}"
        );
        assert!(
            !after.contains("carried_value"),
            "nothing from the predecessor may leak into an occupied target"
        );
    })
    .await;
}

/// Guard 3: `prior.id == new.id` is a no-op.
///
/// Resolve can hand back the same row, and copying a file onto itself is both
/// pointless and momentarily unsafe — a concurrent reader could observe the
/// truncation window.
#[tokio::test]
async fn a_same_uuid_replacement_is_a_no_op() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        write_prior_store(PRIOR);
        let before = read(&store_path_for(PRIOR));

        let copied = inherit_for_new_session(PRIOR, PRIOR).await;
        assert!(!copied, "copying a store onto itself must do nothing");

        assert_eq!(
            before,
            read(&store_path_for(PRIOR)),
            "the store must be untouched when the ids are equal"
        );
    })
    .await;
}

/// Guard 5: a predecessor that never used `session_context` produces NO file.
///
/// Most sessions never touch the tool (12 of 19 replacement chains measured on
/// this box have no store anywhere). An empty store would litter the directory
/// and give the `#1193` sweep work for nothing, so absence must propagate as
/// absence.
#[tokio::test]
async fn a_predecessor_without_a_store_creates_no_file() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let successor = "successor-of-an-empty-predecessor";

        let copied = inherit_for_new_session("never-used-the-tool", successor).await;
        assert!(!copied, "there is nothing to inherit");
        assert!(
            !store_path_for(successor).exists(),
            "no file may be created when the predecessor had none"
        );
    })
    .await;
}

/// Guard 4 (source preservation): the predecessor's store is byte-identical
/// afterwards.
///
/// It must survive because the archived session's store is what
/// `unarchive_session` restores, and because the `#1193` sweep owns its
/// lifetime (`archived_days`, default `0` = keep forever). This helper must not
/// age it out or rewrite it as a side effect.
#[tokio::test]
async fn the_predecessor_store_is_left_byte_identical() {
    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        write_prior_store(PRIOR);
        let prior_path = store_path_for(PRIOR);
        let before = read(&prior_path);

        assert!(
            inherit_for_new_session(PRIOR, "successor-source-preserved").await,
            "the copy itself must succeed"
        );

        assert_eq!(
            before,
            read(&prior_path),
            "the predecessor's store must not be modified by an inheritance"
        );
        assert!(
            store_path_for("successor-source-preserved").exists(),
            "and the successor's store must exist"
        );
    })
    .await;
}

/// The seam: `create_channel_session` with `inherit_wd_from = None` writes no
/// store at all.
///
/// A brand-new chat has no predecessor, so the guard must short-circuit before
/// any store work. This arm pins the wiring in `src/channels/session_init.rs`
/// rather than the helper in `context.rs`.
#[tokio::test]
async fn a_none_prior_writes_no_store() {
    use crate::channels::session_init::create_channel_session;
    use crate::services::SessionService;

    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let ctx = crate::a2a::test_helpers::helpers::placeholder_service_context().await;
        let svc = SessionService::new(ctx);

        let session = create_channel_session(&svc, Some("brand-new-chat".to_string()), None)
            .await
            .expect("channel session creates with no prior");

        assert!(
            !store_path_for(&session.id.to_string()).exists(),
            "a chat with no predecessor must not get a store"
        );
    })
    .await;
}

/// The seam: `create_channel_session` with `inherit_wd_from = None` writes no
/// store at all.
///
/// A brand-new chat has no predecessor, so the guard must short-circuit before
/// any store work. This arm pins the wiring in `src/channels/session_init.rs`
/// rather than the helper in `context.rs`.
#[tokio::test]
async fn a_none_prior_writes_no_store() {
    use crate::channels::session_init::create_channel_session;
    use crate::services::SessionService;

    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let ctx = crate::a2a::test_helpers::helpers::placeholder_service_context().await;
        let svc = SessionService::new(ctx);

        let session = create_channel_session(&svc, Some("brand-new-chat".to_string()), None)
            .await
            .expect("channel session creates with no prior");

        assert!(
            !store_path_for(&session.id.to_string()).exists(),
            "a chat with no predecessor must not get a store"
        );
    })
    .await;
}

/// The mechanism, end to end: the successor reads what the predecessor stored,
/// through the SAME `operation="summary"` / read path a user hits.
///
/// The other arms assert the files; this one asserts the OBSERVABLE — a
/// successor created by the real seam returns a non-zero count for entries it
/// never wrote, which is exactly the smoke discriminator in the issue.
#[tokio::test]
async fn a_successor_reads_the_predecessors_context_through_the_real_seam() {
    use crate::brain::tools::context::summary_counts;
    use crate::channels::session_init::create_channel_session;
    use crate::services::SessionService;

    let home = tempdir().expect("tempdir");
    with_home_override_async(home.path().to_path_buf(), async {
        let ctx = crate::a2a::test_helpers::helpers::placeholder_service_context().await;
        let svc = SessionService::new(ctx);

        // The predecessor: a real session row that has used session_context.
        let prior = svc
            .create_session(Some("replaced-session".to_string()))
            .await
            .expect("predecessor creates");
        write_store_at(
            &store_path_for(&prior.id.to_string()),
            &prior_store_json(&prior.id.to_string()),
        );

        // The replacement, through the production seam.
        let successor = create_channel_session(
            &svc,
            Some("replaced-session [chat:4242]".to_string()),
            Some(&prior),
        )
        .await
        .expect("successor creates");
        assert_ne!(prior.id, successor.id, "a replacement must mint a new uuid");

        // The observable: counts, read the way the tool reads them.
        let (facts, decisions, variables) = summary_counts(&successor.id.to_string());
        assert_eq!(
            (facts, decisions, variables),
            (1, 1, 1),
            "the successor must see the predecessor's fact, decision and variable"
        );
    })
    .await;
}
