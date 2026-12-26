//! Diagnosis fixtures for context-recovery failures around compaction boundaries.
//!
//! These encode the production report: boundary selection keyed on `sequence`
//! (not insertion order) plus `count + 1` sequence assignment after deletes can
//! anchor on a stale marker and drop every newer row whose sequence is lower.

use crate::brain::agent::AgentService;
use crate::brain::agent::compaction_boundary::BoundarySpec;
use crate::brain::agent::context::{COMPACTION_MARKER_PREFIX, SEGMENT_SENTINEL};
use crate::db::Database;
use crate::db::MessageRepository;
use crate::db::models::Message;
use crate::services::{MessageService, ServiceContext, SessionService};
use chrono::Utc;
use uuid::Uuid;

async fn seed(rows: &[(&str, &str, i32)]) -> (crate::db::Pool, Uuid) {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();

    let session = SessionService::new(ServiceContext::new(pool.clone()))
        .create_session(Some("context-recovery-diagnosis".to_string()))
        .await
        .unwrap();

    let repo = MessageRepository::new(pool.clone());
    for (role, content, sequence) in rows {
        repo.create(&Message {
            id: Uuid::new_v4(),
            session_id: session.id,
            role: (*role).to_string(),
            content: (*content).to_string(),
            sequence: *sequence,
            created_at: Utc::now(),
            token_count: None,
            cost: None,
            input_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            thinking: None,
            duration_secs: None,
            resolved_model: None,
            kind: crate::brain::agent::compaction_boundary::kind_of_legacy_parts(role, content)
                .map(|k| k.as_str().to_string()),
        })
        .await
        .unwrap();
    }

    (pool, session.id)
}

/// Failure mode 1: the loader must anchor on the newest FULL marker (largest
/// rowid), not an older marker whose `sequence` number is larger after reuse.
#[tokio::test]
async fn compaction_boundary_must_follow_newest_marker_not_highest_sequence() {
    let stale = format!("{COMPACTION_MARKER_PREFIX} — stale high-sequence marker");
    let fresh = format!(
        "{COMPACTION_MARKER_PREFIX} — The conversation was automatically compacted.\n\nFresh summary."
    );

    let (pool, session_id) = seed(&[
        ("user", "ancient history", 1),
        ("user", &stale, 500),
        ("user", &format!("post-stale tail {}", 1), 2),
        ("user", &format!("post-stale tail {}", 2), 3),
        ("user", &fresh, 4),
        ("assistant", "visible after fresh marker", 5),
    ])
    .await;

    let loaded = MessageRepository::new(pool.clone())
        .load_compaction_window(session_id, &BoundarySpec::canonical())
        .await
        .unwrap()
        .messages;

    assert_eq!(
        loaded.first().map(|m| m.content.as_str()),
        Some(fresh.as_str()),
        "boundary must be the newest full marker, not the stale seq=500 row"
    );
    assert!(
        loaded
            .iter()
            .any(|m| m.content == "visible after fresh marker"),
        "tail after the fresh marker must survive the reload"
    );
}

/// Failure mode 2: rows after the boundary with reused `sequence` values must
/// not be dropped when the boundary row used a higher sequence number.
///
/// The failure this pins is the SEQUENCE-keyed tail predicate: anchoring on the
/// stale `seq=500` marker and keeping `sequence > 500` dropped every row the
/// reuse made numerically smaller — the 328 rows between the two markers plus
/// the fresh marker and the row after it. Anchored on `rowid` the tail is those
/// last two rows, and the 329 rows BEFORE the boundary are excluded on purpose,
/// which is what `total_rows - tail` measures (#987).
#[tokio::test]
async fn compaction_tail_must_not_drop_newer_rows_after_sequence_reuse() {
    let stale = format!("{COMPACTION_MARKER_PREFIX} — stale anchor");
    let (pool, session_id) = seed(&[("user", &stale, 500)]).await;

    let svc = MessageService::new(ServiceContext::new(pool.clone()));
    let excluded = 328usize;
    for i in 0..excluded {
        svc.create_message(
            session_id,
            crate::db::models::MessageKind::Human,
            format!("newer message {i}"),
        )
        .await
        .unwrap();
    }
    svc.create_message(
        session_id,
        crate::db::models::MessageKind::CompactionRestart,
        format!(
            "{COMPACTION_MARKER_PREFIX} — The conversation was automatically compacted.\n\nAfter reuse."
        ),
    )
    .await
    .unwrap();
    svc.create_message(
        session_id,
        crate::db::models::MessageKind::Agent,
        "must stay visible".to_string(),
    )
    .await
    .unwrap();

    let window = {
        let repo = MessageRepository::new(pool.clone());
        repo.load_compaction_window(session_id, &BoundarySpec::canonical())
            .await
            .unwrap()
    };
    let (loaded, total) = (window.messages, window.total_rows);

    // The window is exactly the newest marker and the row after it. `excluded`
    // rows sit BEFORE the boundary and are supposed to be skipped; the bug this
    // pins was the tail being empty because the SEQUENCE predicate dropped them.
    assert_eq!(
        loaded.len(),
        2,
        "the window must be the newest marker plus the assistant row after it — a \
         sequence-keyed tail drops both"
    );
    assert!(
        loaded[0].content.starts_with(COMPACTION_MARKER_PREFIX),
        "the window must OPEN on the newest marker, got {:?}",
        loaded[0].content
    );
    assert_eq!(
        loaded[1].content, "must stay visible",
        "the row after the newest marker must be the assistant tail"
    );
    assert_eq!(
        total.saturating_sub(loaded.len()),
        excluded + 1,
        "only the {excluded} pre-boundary rows and the stale marker may be skipped"
    );
}

/// Failure mode 3 (historical): a full-window marker whose body quotes the
/// delta sentinel must still count as a boundary. Fixed by anchored
/// `starts_with` / `instr = 1` matching (#1928); this test is the regression lock.
#[test]
fn full_marker_quoting_sentinel_in_body_remains_the_boundary() {
    let rows = vec![
        Message {
            id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            role: "user".to_string(),
            content: "pre-marker".to_string(),
            sequence: 1,
            created_at: Utc::now(),
            token_count: None,
            cost: None,
            input_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            thinking: None,
            duration_secs: None,
            resolved_model: None,
            kind: None,
        },
        Message {
            id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            role: "user".to_string(),
            content: format!(
                "{COMPACTION_MARKER_PREFIX} — automatically compacted.\n\nBody mentions {SEGMENT_SENTINEL} in prose."
            ),
            sequence: 2,
            created_at: Utc::now(),
            token_count: None,
            cost: None,
            input_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            thinking: None,
            duration_secs: None,
            resolved_model: None,
            // #1308 step 4: the boundary is answered from the column alone, so a
            // row that is a marker carries the kind its writer recorded.
            kind: Some(
                crate::db::models::MessageKind::CompactionRestart
                    .as_str()
                    .to_string(),
            ),
        },
        Message {
            id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            role: "user".to_string(),
            content: format!("{COMPACTION_MARKER_PREFIX} — {SEGMENT_SENTINEL} delta segment"),
            sequence: 3,
            created_at: Utc::now(),
            token_count: None,
            cost: None,
            input_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            thinking: None,
            duration_secs: None,
            resolved_model: None,
            kind: Some(
                crate::db::models::MessageKind::CompactionDelta
                    .as_str()
                    .to_string(),
            ),
        },
        Message {
            id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            role: "assistant".to_string(),
            content: "tail".to_string(),
            sequence: 4,
            created_at: Utc::now(),
            token_count: None,
            cost: None,
            input_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            thinking: None,
            duration_secs: None,
            resolved_model: None,
            kind: None,
        },
    ];

    let kept = AgentService::messages_from_last_compaction(rows);
    assert_eq!(kept.len(), 3);
    assert!(
        kept[0].content.contains("Body mentions"),
        "full marker with quoted sentinel must anchor reload"
    );
}
