//! #1311 — a STORED marker must not reload in the self-cancelling shape.
//!
//! #1295 put the repair on the write path: the summariser's apply rewrites the
//! marker it is composing, so anything written after that shipped is coherent.
//! But the incident #1295 was filed for is a RESUME — a lane waking into a
//! marker written two days earlier, obeying its `next:`, and re-sending a report
//! the owner already had. That document never passes through an apply, so the
//! write-path repair cannot reach it.
//!
//! What is pinned here:
//! 1. A marker row that sits in the store in the offending shape is repaired by
//!    `load_compaction_window`, which is the single seam every consumer reads
//!    through.
//! 2. The row on disk keeps its original bytes — the repair is a read-time
//!    projection, so it is idempotent across reloads and cannot bake a wrong
//!    repair into the store.
//! 3. A non-marker user row carrying the same text is NOT rewritten. This pass
//!    runs on every load; a repair that reached ordinary conversation would
//!    edit the user's own words.
//! 4. A lawful empty ledger (`next: none` and nothing else) survives untouched.

use crate::brain::agent::compaction_boundary::BoundarySpec;
use crate::db::Database;
use crate::db::repository::MessageRepository;
use crate::services::{MessageService, ServiceContext, SessionService};

/// The restart banner a real marker row carries.
const BANNER: &str = "[CONTEXT COMPACTION — The conversation was automatically \
                      compacted. Below is a structured summary of everything before \
                      this point.]";

/// The offending body: section 0 says DONE and the stamp still orders a send.
fn offender_body() -> String {
    format!(
        "{BANNER}\n\n\
## 0. IMMEDIATE TASK\n\
**Obligation status: DONE**\n\n\
## 1. Chronological Analysis\n\
Worked the queue, gate went green, landed the sha.\n\n\
PROGRESS: two rounds done, gate green · next: none — deliver the final SUMMARY / DELTA report.\n\n\
## 2. Files Modified\n\
None.\n"
    )
}

/// A lawful body: the empty ledger names no act, so nothing is repaired.
fn lawful_body() -> String {
    format!(
        "{BANNER}\n\n\
## 0. IMMEDIATE TASK\n\
**Obligation status: DONE**\n\n\
PROGRESS: nothing owed · next: nothing owed — waiting for the user\n"
    )
}

async fn service() -> (MessageService, SessionService, MessageRepository) {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    (
        MessageService::new(context.clone()),
        SessionService::new(context.clone()),
        MessageRepository::new(context.pool()),
    )
}

#[tokio::test]
async fn a_stored_offender_is_repaired_on_load() {
    let (messages, sessions, repo) = service().await;
    let session = sessions
        .create_session(Some("load path stamp repair".to_string()))
        .await
        .unwrap();

    messages
        .create_message(
            session.id,
            crate::db::models::MessageKind::CompactionRestart,
            offender_body(),
        )
        .await
        .unwrap();

    let window = repo
        .load_compaction_window(session.id, &BoundarySpec::canonical())
        .await
        .expect("the window failed to load");

    let marker = window
        .messages
        .iter()
        .find(|m| m.content.contains("## 1. Chronological Analysis"))
        .expect("the marker row vanished from the window");

    assert!(
        !marker.content.contains("next: none — deliver"),
        "the claim survived the load path: {}",
        marker.content
    );
    assert!(
        marker.content.contains("next: deliver the final SUMMARY"),
        "the named action was erased instead of repaired: {}",
        marker.content
    );
    assert!(
        marker.content.contains("do NOT repeat it"),
        "the repaired stamp does not warn against a repeat: {}",
        marker.content
    );
}

#[tokio::test]
async fn the_row_on_disk_keeps_its_original_bytes() {
    let (messages, sessions, repo) = service().await;
    let session = sessions
        .create_session(Some("load path is a projection".to_string()))
        .await
        .unwrap();

    messages
        .create_message(
            session.id,
            crate::db::models::MessageKind::CompactionRestart,
            offender_body(),
        )
        .await
        .unwrap();

    // Load it — the projection repairs the COPY the window holds.
    repo.load_compaction_window(session.id, &BoundarySpec::canonical())
        .await
        .expect("the window failed to load");

    // The store still has the shape it was written with.
    let rows = messages
        .list_messages_for_session(session.id)
        .await
        .unwrap();
    let stored = rows
        .iter()
        .find(|r| r.content.contains("## 1. Chronological Analysis"))
        .expect("the marker row vanished from the store");
    assert!(
        stored.content.contains("next: none — deliver"),
        "the repair was written back to the store, so it is no longer a projection: {}",
        stored.content
    );

    // And a second load produces the same repaired text — idempotent.
    let again = repo
        .load_compaction_window(session.id, &BoundarySpec::canonical())
        .await
        .expect("the second load failed");
    let second = again
        .messages
        .iter()
        .find(|m| m.content.contains("## 1. Chronological Analysis"))
        .expect("the marker row vanished on reload");
    assert!(
        !second.content.contains("next: none — deliver"),
        "the second load handed back the raw offender: {}",
        second.content
    );
}

#[tokio::test]
async fn a_lawful_empty_ledger_is_untouched() {
    let (messages, sessions, repo) = service().await;
    let session = sessions
        .create_session(Some("lawful ledger".to_string()))
        .await
        .unwrap();

    let body = lawful_body();
    messages
        .create_message(
            session.id,
            crate::db::models::MessageKind::CompactionRestart,
            body.clone(),
        )
        .await
        .unwrap();

    let window = repo
        .load_compaction_window(session.id, &BoundarySpec::canonical())
        .await
        .expect("the window failed to load");
    let marker = window
        .messages
        .iter()
        .find(|m| m.content.contains("## 0. IMMEDIATE TASK"))
        .expect("the marker row vanished from the window");
    assert_eq!(
        marker.content, body,
        "a lawful empty ledger was rewritten by the load path"
    );
}

#[tokio::test]
async fn ordinary_user_text_is_never_rewritten() {
    let (messages, sessions, repo) = service().await;
    let session = sessions
        .create_session(Some("not a marker".to_string()))
        .await
        .unwrap();

    // The same offending line, in a row that is NOT a compaction marker: a
    // user quoting the shape while discussing the defect.
    let user_text =
        "look at this stamp:\n\nPROGRESS: x · next: none — deliver the final report.\n".to_string();
    messages
        .create_message(
            session.id,
            crate::db::models::MessageKind::Human,
            user_text.clone(),
        )
        .await
        .unwrap();

    let window = repo
        .load_compaction_window(session.id, &BoundarySpec::canonical())
        .await
        .expect("the window failed to load");
    let row = window
        .messages
        .iter()
        .find(|m| m.content.contains("look at this stamp"))
        .expect("the user row vanished from the window");
    assert_eq!(
        row.content, user_text,
        "the load path edited ordinary user text — the marker predicate is not gating it"
    );
}
