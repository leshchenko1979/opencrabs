//! `messages.kind` — what a row IS, beyond its `role` (#1305, step 1).
//!
//! `role` is an ENCODING constraint: a mid-array `system` row 400s on Anthropic
//! and is dropped by Gemini, so every synthetic row has to be stored as `user`.
//! It therefore cannot say whether the human typed the text. `kind` can, and it
//! is a fact the WRITER records rather than something a reader infers from the
//! content's first bytes.
//!
//! Step 1 ships the column with NO consumer flipped: the heal supplies it, the
//! write funnel records it, and a reader still reads the same predicate it read
//! yesterday. These tests pin the three halves that can silently regress:
//!
//! 1. **The column arrives from the heal, not a migration.** A 68th
//!    `MIGRATION_SQL` entry raises `MIGRATION_COUNT` and re-arms the
//!    pre-migration `VACUUM INTO` on every profile (#1034, measured 752–1169 s
//!    on the ops image behind a 90 s cap).
//!    `no_migration_carries_the_column_and_the_heal_supplies_it` pins both
//!    halves, and `heals_would_write` is pinned the way
//!    `sessions_parent_session_id_test` pins it — discriminating in both
//!    directions, so a "loud" leg cannot pass on someone else's precondition.
//! 2. **The funnel cannot be missed.** `create_message` takes a `MessageKind`,
//!    with no default and no role-only overload, so a new writer fails to
//!    compile rather than persisting NULL. The one NULL-producing method is
//!    `create_tool_result_row`, and it is pinned here as the population
//!    boundary.
//! 3. **The classifier is the writer's rule, not a reader's fallback.**
//!    `kind_of_legacy_parts` reads a `(role, content)` pair into the kind a row
//!    should carry: a writer calls it (through `user_row_kind`) to label a row
//!    it is about to persist, and the two heals call it to label a row that
//!    predates the column. No reader sniffs text any more — `classify_row`
//!    answers from `messages.kind` alone, and a NULL kind is a tool-result
//!    carrier, not a banner to read.
//!
//! The wire is untouched by construction — `brain::provider::Message` carries the
//! kind only as a `#[serde(skip)]` field, so it never serializes even when it is
//! populated — and `the_serialized_request_body_carries_no_kind` asserts the
//! serialized request body rather than trusting that argument.

use std::sync::Arc;

use async_trait::async_trait;

use crate::brain::agent::PushOrigin;
use crate::brain::agent::compaction_boundary::{
    MarkerKind, classify_row, kind_of_legacy_parts, user_row_kind,
};
use crate::brain::agent::context::{AgentContext, COMPACTION_MARKER_PREFIX};
use crate::brain::agent::service::AgentService;
use crate::brain::agent::service::notify_queue::BUSY_LANE_WRAPPER;
use crate::brain::provider::{
    ContentBlock, LLMRequest, LLMResponse, Message as ProviderMessage, Provider, ProviderStream,
    StopReason, TokenUsage,
};
use crate::db::Database;
use crate::db::database::MIGRATION_SQL;
use crate::db::models::{Message, MessageKind, Session};
use crate::db::repository::{MessageRepository, SessionRepository};
use crate::services::{MessageService, ServiceContext, SessionService};
use uuid::Uuid;

// ─── fixtures ────────────────────────────────────────────────────────────────

async fn has_kind_column(db: &Database) -> bool {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::has_column(conn, "messages", "kind"))
        .await
        .unwrap()
        .unwrap()
}

/// Drop the column so the next `run_migrations` meets the database the heal
/// exists for: a stamp at the full count over a schema that lacks the column.
async fn drop_kind_column(db: &Database) {
    db.pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| conn.execute_batch("ALTER TABLE messages DROP COLUMN kind;"))
        .await
        .unwrap()
        .unwrap();
}

/// A row the way the pre-column schema stored it: no `kind` at all.
fn unlabelled(role: &str, content: &str) -> Message {
    Message::new(Uuid::new_v4(), role.to_string(), content.to_string(), 0)
}

async fn setup() -> (Database, MessageService, SessionService) {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    (
        db,
        MessageService::new(context.clone()),
        SessionService::new(context),
    )
}

// ─── 1. the heal, and the migration list that must not carry it ──────────────

/// The column arrives from `heal_messages_kind`, and NO migration carries it.
///
/// Both halves matter. The first assertion is what keeps `MIGRATION_COUNT` at
/// 67 — a 68th entry is what re-arms the pre-migration snapshot on every
/// profile (#1034) — and the second proves the heal genuinely covers the
/// fresh-database path the migration would otherwise have covered.
#[tokio::test]
async fn no_migration_carries_the_column_and_the_heal_supplies_it() {
    assert!(
        !MIGRATION_SQL
            .iter()
            .any(|sql| sql.contains("ADD COLUMN kind")),
        "no migration may add messages.kind: a new index raises MIGRATION_COUNT \
         and re-arms the pre-migration snapshot on every profile (#1305, #1034)"
    );

    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    assert!(
        has_kind_column(&db).await,
        "the post-pass heal must supply the column on a fresh database"
    );
}

/// A stamp at the full count over a missing column is the #1401 shape the heal
/// exists for: startup survives it and the column arrives.
#[tokio::test]
async fn a_stamp_at_latest_over_a_missing_column_is_healed() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    drop_kind_column(&db).await;
    assert!(
        !has_kind_column(&db).await,
        "fixture: the column is gone while the stamp still claims the list is complete"
    );

    db.run_migrations()
        .await
        .expect("startup must survive a schema that is short one column");

    assert!(
        has_kind_column(&db).await,
        "the post-pass heal must add the column the stamp skipped (#1305)"
    );
}

/// The heal is a no-op on a database that already carries the column, so a
/// second boot leaves it untouched.
#[tokio::test]
async fn the_heal_is_a_no_op_on_a_correct_database() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    assert!(has_kind_column(&db).await, "fresh DB carries the column");

    let healed = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::heal_messages_kind(conn))
        .await
        .unwrap()
        .unwrap();
    assert!(!healed, "the heal must not rewrite a complete schema");
}

/// The snapshot probe must know about this heal: `ALTER TABLE ADD COLUMN` runs
/// on the largest table in the database, so the pre-write snapshot has to be
/// armed for exactly the database the heal exists for.
///
/// Discriminating both ways on purpose. The fresh-DB leg proves no OTHER heal
/// fires on a complete schema (without it the second assertion could pass on
/// someone else's precondition and prove nothing about this line); the
/// dropped-column leg proves this one does.
#[tokio::test]
async fn the_snapshot_probe_sees_the_missing_column() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let total = MIGRATION_SQL.len() as i64;

    let quiet = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(move |conn| crate::db::migration_heal::heals_would_write(conn, total))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !quiet,
        "a complete schema must not request a snapshot: no heal would write"
    );

    drop_kind_column(&db).await;

    let loud = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(move |conn| crate::db::migration_heal::heals_would_write(conn, total))
        .await
        .unwrap()
        .unwrap();
    assert!(
        loud,
        "a stamp at the full count over a missing messages.kind column must \
         request a snapshot before the heal writes (#1305)"
    );
}

// ─── 2. the enum and its constructors ───────────────────────────────────────

#[test]
fn the_storage_text_round_trips_for_every_variant() {
    for kind in [
        MessageKind::Human,
        MessageKind::Agent,
        MessageKind::CompactionRestart,
        MessageKind::CompactionDelta,
        MessageKind::CompactionSuspended,
        MessageKind::Scaffold,
        MessageKind::Push,
    ] {
        assert_eq!(
            MessageKind::from_str(kind.as_str()),
            Some(kind),
            "`{kind}` must round-trip through the column text"
        );
        assert_eq!(kind.to_string(), kind.as_str());
    }

    // An absent or unknown column value is a `None` to fall back FROM, never a
    // verdict about whose text it is.
    assert_eq!(MessageKind::from_str(""), None);
    assert_eq!(MessageKind::from_str("human "), None);
    assert_eq!(MessageKind::from_str("compacted"), None);
    // The pre-#1308 single `compaction` value is deliberately not readable:
    // one value covered three marker kinds, so the reader falls back to the
    // text and names the exact one.
    assert_eq!(MessageKind::from_str("compaction"), None);
}

/// Every constructor records its own kind AND the role that kind is stored
/// under — and the role is DERIVED, so a writer cannot pair `kind = Human` with
/// an `assistant` row.
#[test]
fn every_constructor_sets_its_kind_and_its_storage_role() {
    let sid = Uuid::new_v4();

    let human = Message::human(sid, "typed this".to_string(), 1);
    assert_eq!(human.kind.as_deref(), Some("human"));
    assert_eq!(human.role, "user", "a human row is stored as user");
    assert_eq!(human.kind_enum(), Some(MessageKind::Human));
    assert!(human.kind_enum().unwrap().is_human());

    let agent = Message::agent(sid, 2);
    assert_eq!(agent.kind.as_deref(), Some("agent"));
    assert_eq!(agent.role, "assistant", "the agent's answer is assistant");
    assert!(agent.content.is_empty(), "the placeholder starts empty");

    let compaction = Message::compaction_restart(sid, "[CONTEXT COMPACTION — x]".to_string(), 3);
    assert_eq!(compaction.kind.as_deref(), Some("compaction_restart"));
    assert_eq!(
        compaction.role, "user",
        "a mid-array `system` row 400s on Anthropic and is dropped by Gemini"
    );

    let delta = Message::compaction_delta(sid, "[CONTEXT COMPACTION — x]".to_string(), 4);
    assert_eq!(delta.kind.as_deref(), Some("compaction_delta"));
    assert_eq!(delta.role, "user");

    let suspended =
        Message::compaction_suspended(sid, "[CONTEXT COMPACTION SUSPENDED — x]".to_string(), 5);
    assert_eq!(suspended.kind.as_deref(), Some("compaction_suspended"));
    assert_eq!(suspended.role, "user");

    let scaffold = Message::scaffold(sid, "[System: notice]".to_string(), 4);
    assert_eq!(scaffold.kind.as_deref(), Some("scaffold"));
    assert_eq!(scaffold.role, "user");

    let push = Message::push(sid, "sub-agent finished".to_string(), 5);
    assert_eq!(push.kind.as_deref(), Some("push"));
    assert_eq!(push.role, "user");

    // A row built with no kind is the shape that predates the column, and it
    // reads as `None` rather than as a default.
    let bare = Message::new(sid, "user".to_string(), "hi".to_string(), 6);
    assert_eq!(bare.kind, None);
    assert_eq!(bare.kind_enum(), None);
}

// ─── 3. the writer's classifier (the heals' oracle) ─────────────────────────

/// The three banner shapes, composed from the same constants the writers use,
/// classify into their granular kinds. `kind_of_legacy_parts` is the WRITER's
/// rule and the heals' oracle — no reader calls it any more.
#[test]
fn a_compaction_banner_labels_the_row_with_its_marker_kind() {
    let restart = format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted.");
    let delta = format!(
        "{COMPACTION_MARKER_PREFIX} — {} only the tail",
        crate::brain::agent::context::SEGMENT_SENTINEL
    );
    let suspended = format!(
        "{} — Nothing was summarised.",
        crate::brain::agent::compaction_boundary::SUSPENDED_MARKER_PREFIX
    );

    for (banner, expected) in [
        (&restart, MessageKind::CompactionRestart),
        (&delta, MessageKind::CompactionDelta),
        (&suspended, MessageKind::CompactionSuspended),
    ] {
        assert_eq!(
            kind_of_legacy_parts("user", banner),
            Some(expected),
            "{banner}"
        );
    }

    // Banner-shaped text in an ASSISTANT row is that row's answer, never a
    // marker — the boundary rule's role test applies to the kind too.
    assert_eq!(
        kind_of_legacy_parts("assistant", &restart),
        Some(MessageKind::Agent)
    );

    // A human who quotes the banner mid-sentence is still human.
    let quoting = format!("please explain {restart}");
    assert_eq!(
        kind_of_legacy_parts("user", &quoting),
        Some(MessageKind::Human)
    );

    // #1308 step 4: the READER no longer sniffs. An unlabelled row carrying the
    // banner is a NULL kind — a tool-result carrier or a row outside the kind
    // population — so `classify_row` answers `None` from the column alone. Only
    // a writer's stamp (or a heal's) makes these bytes a marker.
    assert_eq!(classify_row(&unlabelled("user", &restart)), None);
}

/// A queued push that landed on a busy lane reads as `Push`, NOT as a fresh
/// instruction: the wrapper sits IN FRONT of the `[System:` marker, so a
/// classifier that tested the marker first would mislabel it.
#[test]
fn the_busy_lane_frame_is_stripped_before_anything_else() {
    let framed = format!("{BUSY_LANE_WRAPPER}[System: sub-agent result] done.");
    assert_eq!(
        kind_of_legacy_parts("user", &framed),
        Some(MessageKind::Push),
        "the frame outranks what it frames"
    );

    // Stacked frames (rows written before the frame was excluded from the
    // durable text) are one push, not two.
    let stacked = format!("{BUSY_LANE_WRAPPER}{BUSY_LANE_WRAPPER}[System: x] y");
    assert_eq!(
        kind_of_legacy_parts("user", &stacked),
        Some(MessageKind::Push)
    );

    // The notify header is a push too, and it never carries the frame.
    assert_eq!(
        kind_of_legacy_parts("user", "[session-notify from=cli:x] hi"),
        Some(MessageKind::Push)
    );
}

/// A `[System:` notice is scaffolding in either casing, `system` rows are
/// scaffolding, `assistant` rows are the agent's answer — and a role nobody
/// writes is `None` rather than a guess.
///
/// The uppercase casing is the manual-compact prompt the TUI emits
/// (`tui/app/messaging.rs`), which reaches the DB as an ordinary `user` row and
/// so has to read as scaffolding here — otherwise a `/compact` would be
/// recorded as something the human typed.
///
/// The residual cost is stated rather than hidden: a human whose OWN text
/// begins with the literal `[SYSTEM:` is indistinguishable from that prompt AT
/// THE ROW LEVEL — one flattened string, no other signal — so this classifier
/// reads it as scaffolding. A WRITER knows what it wrote and stamps the column,
/// which is what ends that; the classifier has only the bytes and says so in
/// [`kind_of_legacy_parts`]'s doc.
#[test]
fn system_notices_are_scaffold_and_role_decides_the_rest() {
    assert_eq!(
        kind_of_legacy_parts("user", "[System: reaction added]"),
        Some(MessageKind::Scaffold)
    );
    assert_eq!(
        kind_of_legacy_parts("user", "[SYSTEM: Compact context now.]"),
        Some(MessageKind::Scaffold)
    );
    assert_eq!(
        kind_of_legacy_parts("system", "plan discarded"),
        Some(MessageKind::Scaffold),
        "the pre-existing `system` rows are harness notices"
    );
    assert_eq!(
        kind_of_legacy_parts("assistant", "the answer"),
        Some(MessageKind::Agent)
    );

    // Plain user text is a positive claim, not a default: it is the human.
    assert_eq!(
        kind_of_legacy_parts("user", "run the suite"),
        Some(MessageKind::Human)
    );

    // The sniff is a PREFIX sniff on the ROW. A human who MENTIONS the marker
    // mid-sentence is still the human — the position is what decides.
    assert_eq!(
        kind_of_legacy_parts("user", "why does it say [System: here?"),
        Some(MessageKind::Human)
    );

    // A role nobody writes cannot be a kind this classifier invents — the
    // `None` arm is what `user_row_text` keys on to write NO row at all.
    assert_eq!(kind_of_legacy_parts("tool", "output"), None);
}

/// The writer's rule and the classifier the heals use are the same function, so
/// the column can never record a second opinion: a durable `history_text` record
/// IS a push (the model saw a `[System:` frame the row does not carry), and
/// everything else is what [`kind_of_legacy_parts`] answers for its bytes.
#[test]
fn the_writer_records_what_the_classifier_answers() {
    assert_eq!(
        user_row_kind("🤖 sub-agent finished: report body", true),
        MessageKind::Push,
        "a durable record is harness chrome — the frame is what the model saw"
    );
    assert_eq!(user_row_kind("run the suite", false), MessageKind::Human);
    assert_eq!(
        user_row_kind("[System: reaction added]", false),
        MessageKind::Scaffold
    );
    assert_eq!(
        user_row_kind(&format!("{COMPACTION_MARKER_PREFIX} — x"), false),
        MessageKind::CompactionRestart
    );
    assert_eq!(
        user_row_kind(&format!("{BUSY_LANE_WRAPPER}[System: x]"), false),
        MessageKind::Push
    );

    // The writer's entry point and the classifier are ONE implementation: for
    // every shape above, the kind the writer stamps is exactly what the
    // classifier answers for the same bytes — a writer and a heal can never
    // disagree about one text.
    let banner = format!("{COMPACTION_MARKER_PREFIX} — x");
    let framed = format!("{BUSY_LANE_WRAPPER}[System: x]");
    let shapes: [&str; 5] = [
        "🤖 sub-agent finished: report body",
        "run the suite",
        "[System: reaction added]",
        banner.as_str(),
        framed.as_str(),
    ];
    for text in shapes {
        assert_eq!(
            user_row_kind(text, false),
            kind_of_legacy_parts("user", text).expect("a `user` row always classifies"),
            "the writer and the classifier must agree on {text}"
        );
    }
}

/// A producer that KNOWS what it wrote records it (#1305): a daemon-authored
/// notice about a restart is Scaffold, never the human — while a plain
/// `Recovery` (the `pending_requests` replay) may be a genuine queued human
/// turn, so it must keep falling through to the text classifier.
#[test]
fn a_restart_notice_records_scaffold_and_a_replay_still_defers() {
    assert_eq!(
        PushOrigin::RecoveryNotice.row_kind(),
        Some(MessageKind::Scaffold),
        "a daemon-authored restart notice is harness chrome"
    );
    assert_eq!(
        PushOrigin::Recovery.row_kind(),
        None,
        "a recovery replay may be a queued human turn — the text decides"
    );
}

/// The reader answers from the `messages.kind` column ALONE (#1308 step 4): the
/// text is never read, and a row with no readable kind is `None`.
///
/// This replaces the pre-step-4 test that pinned `kind_or_legacy` — the column
/// winning over a banner read, and falling back to it when the column was NULL
/// or unreadable. Both fallbacks are gone: the heals (`heal_messages_kind_backfill`
/// and `heal_messages_kind_granular`) stamped every row that could be named, so a
/// NULL `kind` is a tool-result carrier and an unreadable value is a row no
/// reader can classify.
#[test]
fn the_recorded_column_is_the_only_answer() {
    let recorded = Message::compaction_restart(Uuid::new_v4(), "plain words".to_string(), 0);
    assert_eq!(
        recorded.kind_enum(),
        Some(MessageKind::CompactionRestart),
        "the column must survive the constructor"
    );
    assert_eq!(classify_row(&recorded), Some(MarkerKind::Restart));

    // Same bytes, no column: a NULL kind is NOT text to sniff, so the row is
    // not a marker — where the deleted fallback read it as the human's own text.
    let bare = unlabelled("user", "plain words");
    assert_eq!(bare.kind, None);
    assert_eq!(classify_row(&bare), None);

    // A banner-shaped row with NO column is not a marker either: this is the
    // population `create_tool_result_row` writes, and its block shape — never
    // its flattened text — decides what it is.
    let carrier = unlabelled(
        "user",
        &format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted."),
    );
    assert_eq!(classify_row(&carrier), None);
    assert!(!crate::brain::agent::compaction_boundary::is_reload_boundary(&carrier));

    // A value from a build that knew a sixth kind (or a hand-edited row) reads
    // as no column at all — the reader invents NO variant and does NOT degrade
    // to the deleted text read. `Message::compaction_restart` stores role `user`,
    // so the banner bytes are there and must be ignored.
    let mut unreadable = recorded.clone();
    unreadable.kind = Some("who-knows".to_string());
    assert_eq!(unreadable.kind_enum(), None);
    assert_eq!(classify_row(&unreadable), None);
}

/// #1308: the three compaction kinds are as fine-grained as `MarkerKind`, so a
/// recorded `compaction_delta` row answers the WHOLE question — `classify_row`
/// returns `DeltaSegment` WITHOUT reading a byte of the text.
///
/// The proof is the DELIBERATELY unclassifiable content: plain words would
/// classify as `None` (not a marker at all) and a restart banner would
/// classify as `Restart`; the column alone says `DeltaSegment`. Step 4 removed
/// the last text read, so a NULL kind is `None` — no banner is sniffed.
#[test]
fn a_recorded_compaction_kind_answers_without_reading_the_text() {
    // 1. Would NOT classify: plain prose, no banner prefix at all.
    let mut prose = Message::compaction_delta(Uuid::new_v4(), "just some words".to_string(), 0);
    assert_eq!(prose.kind.as_deref(), Some("compaction_delta"));
    assert_eq!(classify_row(&prose), Some(MarkerKind::DeltaSegment));

    // 2. Would classify as a RESTART from its text: the recorded delta kind
    //    wins, so the row is not a reload boundary.
    let mut restart_shaped = Message::compaction_delta(
        Uuid::new_v4(),
        format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted."),
        0,
    );
    assert_eq!(
        classify_row(&restart_shaped),
        Some(MarkerKind::DeltaSegment)
    );
    assert!(!crate::brain::agent::compaction_boundary::is_reload_boundary(&restart_shaped));

    // Each compaction kind maps to its own marker kind, from the column alone.
    for (kind, expected) in [
        (MessageKind::CompactionRestart, MarkerKind::Restart),
        (MessageKind::CompactionDelta, MarkerKind::DeltaSegment),
        (MessageKind::CompactionSuspended, MarkerKind::Suspended),
    ] {
        let row = Message::of_kind(Uuid::new_v4(), "no banner here".to_string(), 0, kind);
        assert_eq!(classify_row(&row), Some(expected), "{kind}");
    }

    // A non-compaction recorded kind is never a marker, banner text or not.
    let mut human = Message::human(
        Uuid::new_v4(),
        format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted."),
        0,
    );
    assert_eq!(classify_row(&human), None);

    // The NULL arm reads NOTHING: a row with no recorded kind is outside the
    // kind population (a tool-result carrier), so even a restart banner in its
    // text does not make it a marker — the deleted sniff was the only thing
    // that ever read those bytes.
    prose.kind = None;
    restart_shaped.kind = None;
    assert_eq!(classify_row(&prose), None, "plain words are not a marker");
    assert_eq!(
        classify_row(&restart_shaped),
        None,
        "a banner with no recorded kind is not a marker"
    );
    assert!(!crate::brain::agent::compaction_boundary::is_reload_boundary(&restart_shaped));

    // The pre-#1308 `"compaction"` spelling is not a variant, and it must NOT
    // fall back to a text read: `from_str` returns `None`, so `kind_enum()`
    // does too and the row is not a marker. `heal_messages_kind_granular` folds
    // those rows into their granular spelling so no reader ever sees this one.
    human.kind = Some("compaction".to_string());
    assert_eq!(human.kind_enum(), None);
    assert_eq!(classify_row(&human), None);
}

// ─── 4. the write funnel ────────────────────────────────────────────────────

/// The funnel: `create_message` takes a KIND, derives the role, and the row
/// that comes back out of SQLite carries both.
#[tokio::test]
async fn the_funnel_persists_kind_and_reads_it_back() {
    let (_db, message_service, session_service) = setup().await;
    let session = session_service
        .create_session(Some("Kinds".to_string()))
        .await
        .unwrap();

    let human = message_service
        .create_message(session.id, MessageKind::Human, "typed".to_string())
        .await
        .unwrap();
    assert_eq!(human.role, "user");
    assert_eq!(human.kind.as_deref(), Some("human"));

    let agent = message_service
        .create_message(session.id, MessageKind::Agent, "answered".to_string())
        .await
        .unwrap();
    assert_eq!(agent.role, "assistant");
    assert_eq!(agent.kind.as_deref(), Some("agent"));

    let compaction = message_service
        .create_message(
            session.id,
            MessageKind::CompactionRestart,
            "[CONTEXT COMPACTION — summary]".to_string(),
        )
        .await
        .unwrap();
    assert_eq!(compaction.role, "user");
    assert_eq!(compaction.kind.as_deref(), Some("compaction_restart"));

    for created in [human, agent, compaction] {
        let loaded = message_service
            .get_message(created.id)
            .await
            .unwrap()
            .expect("the row must be readable");
        assert_eq!(
            loaded.kind, created.kind,
            "kind must survive the INSERT and the row mapping"
        );
    }
}

/// The two escape hatches the funnel keeps, and the population boundary.
#[tokio::test]
async fn the_system_and_tool_result_writers_are_distinct() {
    let (_db, message_service, session_service) = setup().await;
    let session = session_service
        .create_session(Some("Hatches".to_string()))
        .await
        .unwrap();

    // A `system` row keeps its role: a reader selects on it.
    let system = message_service
        .create_system_scaffold(session.id, "plan discarded".to_string())
        .await
        .unwrap();
    assert_eq!(system.role, "system");
    assert_eq!(system.kind.as_deref(), Some("scaffold"));

    // A tool-result carrier is OUTSIDE the kind population: the block that
    // decides that lives in the provider message, not in the flattened row, so
    // its kind stays NULL — exactly what a historical row reads.
    let tool = message_service
        .create_tool_result_row(session.id, "tool output".to_string())
        .await
        .unwrap();
    assert_eq!(tool.role, "user");
    assert_eq!(tool.kind, None);
    let loaded = message_service.get_message(tool.id).await.unwrap().unwrap();
    assert_eq!(loaded.kind, None, "NULL must read back as None");
}

/// A historical row — one written before the column existed — reads back as
/// `None` rather than failing to load, and the repository's UPDATE path carries
/// the kind too (the assistant row is created first and updated in place).
#[tokio::test]
async fn a_null_kind_round_trips_and_update_carries_the_column() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let session_repo = SessionRepository::new(db.pool().clone());
    let message_repo = MessageRepository::new(db.pool().clone());

    let session = Session::new(Some("Legacy".to_string()), Some("model".to_string()), None);
    session_repo.create(&session).await.unwrap();

    // The pre-column shape.
    let bare = Message::new(session.id, "user".to_string(), "hi".to_string(), 1);
    message_repo.create(&bare).await.unwrap();
    let loaded = message_repo.find_by_id(bare.id).await.unwrap().unwrap();
    assert_eq!(loaded.kind, None, "NULL must read back as None");

    // The UPDATE path: an agent placeholder is created empty and stamped later.
    let mut placeholder = Message::agent(session.id, 2);
    message_repo.create(&placeholder).await.unwrap();
    placeholder.content = "the answer".to_string();
    message_repo.update(&placeholder).await.unwrap();
    let reloaded = message_repo
        .find_by_id(placeholder.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reloaded.kind.as_deref(),
        Some("agent"),
        "the UPDATE must not drop the kind"
    );
}

/// No NULL `kind` rows are written by a driven turn: the funnel is closed by
/// the type system (there is no role-only overload and no default), and this is
/// the runtime check that nothing in the turn path takes the NULL arm.
#[tokio::test]
async fn a_driven_turn_writes_no_unlabelled_rows() {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());

    let session_service = SessionService::new(context.clone());
    let session = session_service
        .create_session(Some("Driven".to_string()))
        .await
        .unwrap();

    let agent_service =
        AgentService::new_for_test(Arc::new(CaptureProvider), context.clone()).await;
    agent_service
        .send_message(session.id, "hello".to_string(), None)
        .await
        .unwrap();

    let rows = MessageRepository::new(db.pool().clone())
        .find_by_session(session.id)
        .await
        .unwrap();
    assert!(
        !rows.is_empty(),
        "fixture: the turn must have persisted its own rows"
    );
    let missing: Vec<&Message> = rows.iter().filter(|m| m.kind.is_none()).collect();
    assert!(
        missing.is_empty(),
        "a driven turn must not leave NULL `kind` rows behind (found {}: {:?})",
        missing.len(),
        missing
            .iter()
            .map(|m| (
                m.role.as_str(),
                m.content.chars().take(40).collect::<String>()
            ))
            .collect::<Vec<_>>()
    );

    // The turn's user row is the human; the answer is the agent's.
    let user_row = rows
        .iter()
        .find(|m| m.kind.as_deref() == Some("human"))
        .expect("the human's own turn must be recorded as human");
    assert_eq!(user_row.role, "user");
    assert_eq!(user_row.content, "hello");
}

// ─── 5. the wire ────────────────────────────────────────────────────────────

/// `Provider` that records the request and answers with one text block.
struct CaptureProvider;

#[async_trait]
impl Provider for CaptureProvider {
    async fn complete(&self, _request: LLMRequest) -> crate::brain::provider::Result<LLMResponse> {
        Ok(LLMResponse {
            id: "captured".to_string(),
            model: "capture-model".to_string(),
            resolved_model: None,
            content: vec![ContentBlock::Text {
                text: "ack".to_string(),
            }],
            stop_reason: Some(StopReason::EndTurn),
            usage: TokenUsage {
                input_tokens: 5,
                output_tokens: 1,
                ..Default::default()
            },
            streaming_active_secs: None,
            tool_text_leak: false,
        })
    }

    async fn stream(&self, request: LLMRequest) -> crate::brain::provider::Result<ProviderStream> {
        self.complete(request).await?;
        let events: Vec<crate::brain::provider::Result<crate::brain::provider::StreamEvent>> =
            Vec::new();
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "capture"
    }

    fn default_model(&self) -> &str {
        "capture-model"
    }

    fn supported_models(&self) -> Vec<String> {
        vec!["capture-model".to_string()]
    }

    fn context_window(&self, _model: &str) -> Option<u32> {
        Some(200_000)
    }

    fn calculate_cost(&self, _model: &str, _input: u32, _output: u32) -> f64 {
        0.0
    }
}

/// A `kind`-bearing row must reach the encoder as the SAME message it was
/// before the column existed.
///
/// The assertion is on the SERIALIZED body, not on a mapping: Anthropic
/// forwards `request.messages` verbatim (`anthropic.rs:251`), so what matters
/// is the bytes a provider would receive. `brain::provider::Message` does carry
/// the kind (`pub kind: Option<MessageKind>`) so the in-memory marker readers can
/// answer from the column — but it is `#[serde(skip)]`, which is exactly what
/// this test pins: the field exists and STILL cannot leak into the request body.
#[tokio::test]
async fn the_serialized_request_body_carries_no_kind() {
    let (_db, message_service, session_service) = setup().await;
    let session = session_service
        .create_session(Some("Wire".to_string()))
        .await
        .unwrap();

    // One session carrying every kind the funnel can write.
    message_service
        .create_message(session.id, MessageKind::Human, "typed".to_string())
        .await
        .unwrap();
    message_service
        .create_message(session.id, MessageKind::Agent, "answered".to_string())
        .await
        .unwrap();
    message_service
        .create_message(
            session.id,
            MessageKind::CompactionRestart,
            format!("{COMPACTION_MARKER_PREFIX} — summary"),
        )
        .await
        .unwrap();
    message_service
        .create_message(
            session.id,
            MessageKind::Scaffold,
            "[System: notice]".to_string(),
        )
        .await
        .unwrap();
    message_service
        .create_message(session.id, MessageKind::Push, "pushed".to_string())
        .await
        .unwrap();

    // The rows really do carry their kinds — otherwise the assertion below
    // would pass on an empty column and prove nothing.
    let rows = message_service
        .list_messages_for_session(session.id)
        .await
        .unwrap();
    let kinds: Vec<&str> = rows.iter().filter_map(|m| m.kind.as_deref()).collect();
    for expected in ["human", "agent", "compaction_restart", "scaffold", "push"] {
        assert!(
            kinds.contains(&expected),
            "fixture: the session must carry a `{expected}` row, got {kinds:?}"
        );
    }

    // The rows become provider messages, and the provider message is what gets
    // serialized.
    let context = AgentContext::from_db_messages(session.id, rows, 200_000);
    let request = LLMRequest::new("capture-model", context.messages.clone());
    let body = serde_json::to_string(&request).unwrap();

    assert!(
        !body.contains("\"kind\""),
        "no `kind` field may reach the request body: {body}"
    );
    // The shape a provider sees is role + content blocks, unchanged.
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    let messages = parsed["messages"].as_array().expect("messages array");
    assert_eq!(
        messages.len(),
        5,
        "every row became one provider message: {messages:?}"
    );
    for message in messages {
        let object = message.as_object().expect("a message is an object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["content", "role"],
            "a provider message is exactly role + content"
        );
    }
    // And the roles are the encoded ones, not the kinds.
    assert_eq!(
        messages.iter().filter(|m| m["role"] == "user").count(),
        4,
        "the four `user`-stored rows (human, compaction, scaffold, push)"
    );
    assert_eq!(
        messages.iter().filter(|m| m["role"] == "assistant").count(),
        1
    );

    // The provider message type carries the kind only behind `#[serde(skip)]`:
    // the seam exists for the in-memory readers, and it still cannot serialize.
    let provider_message = ProviderMessage::user("typed");
    let serialized = serde_json::to_string(&provider_message).unwrap();
    assert!(!serialized.contains("kind"), "{serialized}");

    // Same message, now stamped by the loader from a real `messages.kind` row:
    // the recorded kind is in the field and STILL absent from the body.
    let stamped = ProviderMessage::user("typed").with_kind(MessageKind::CompactionRestart);
    let serialized = serde_json::to_string(&stamped).unwrap();
    assert!(
        !serialized.contains("kind"),
        "a stamped provider message must still serialize without `kind`: {serialized}"
    );
    // And the stamp survives the JSON round-trip as `None`: a deserialized
    // message has no recorded kind, so it falls back to the text read.
    let round_tripped: ProviderMessage = serde_json::from_str(&serialized).unwrap();
    assert!(
        round_tripped.kind.is_none(),
        "a deserialized provider message must read `kind: None`"
    );
}

// ─── #1308 step 3: the in-memory readers answer from the field ───────────────
//
// `provider::Message` now carries the `messages.kind` it was recorded with, so
// the two in-memory marker questions — `AgentContext::is_compaction_marker_msg`
// and `retire_superseded_marker_obligations` — answer from the field when it is
// known and only read the banner bytes when it is `None`. The tests below pin
// the precedence and both fallback arms.

/// A marker whose banner says RESTART and whose recorded kind says DELTA. The
/// field must win: the kind is what the writer declared, and a reader that
/// re-read the banner would disagree with the row it came from.
#[test]
fn a_recorded_kind_wins_over_a_banner_that_says_something_else() {
    let restart_shaped = format!("{COMPACTION_MARKER_PREFIX} — summary of the work");
    let mut context = AgentContext::new(Uuid::new_v4(), 200_000);
    // kind: None — the text read is the only evidence, so this IS a marker.
    context.add_message(ProviderMessage::user(restart_shaped.clone()));
    assert!(
        AgentContext::is_compaction_marker_msg(&context.messages[0]),
        "a None-kinded restart banner must still read as a marker (legacy fallback)"
    );

    // Now the same bytes recorded as a non-marker kind. A human typing a line
    // that opens with the marker prefix is NOT a compaction marker, and the
    // column is what says so.
    context.add_message(ProviderMessage::user(restart_shaped).with_kind(MessageKind::Human));
    assert!(
        !AgentContext::is_compaction_marker_msg(&context.messages[1]),
        "a recorded Human kind must not be string-scanned as a compaction marker"
    );
    assert_eq!(
        context.marker_indices(),
        vec![0],
        "only the unrecorded one is a marker"
    );
}

/// Every compaction kind is a marker; every other kind is not, whatever the
/// bytes say. This is the whole claim of the field, enumerated.
#[test]
fn only_the_compaction_kinds_answer_as_markers() {
    let banner = format!("{COMPACTION_MARKER_PREFIX} — summary");
    let cases = [
        (MessageKind::CompactionRestart, true),
        (MessageKind::CompactionDelta, true),
        (MessageKind::CompactionSuspended, true),
        (MessageKind::Human, false),
        (MessageKind::Agent, false),
        (MessageKind::Scaffold, false),
        (MessageKind::Push, false),
    ];
    for (kind, expected) in cases {
        // Text is deliberately banner-shaped in every arm, so a reader that
        // ignored the field would answer `true` seven times.
        let message = ProviderMessage::user(banner.clone()).with_kind(kind);
        assert_eq!(
            AgentContext::is_compaction_marker_msg(&message),
            expected,
            "recorded kind {kind:?}"
        );
    }
}

/// The retirement reader applies the same rule: a suspended pass is not a
/// newer summary, and the recorded kind is what says so.
#[test]
fn a_recorded_suspended_kind_is_skipped_without_reading_the_banner() {
    let mut context = AgentContext::new(Uuid::new_v4(), 200_000);
    // Oldest: a real restart marker with an OPEN obligation.
    context.compact_with_verbatim_tail(
        "## 0. IMMEDIATE TASK\n**Obligation status: OPEN**\nCONTINUE THIS TASK: x.\n".to_string(),
        0,
    );
    // Newest: marked Suspended, but its banner is a RESTART banner — a reader
    // that read the text would treat it as the newest summary and retire the
    // restart above it.
    let restart_banner = format!("{COMPACTION_MARKER_PREFIX} — a summary-shaped banner");
    context.add_message(
        ProviderMessage::user(restart_banner).with_kind(MessageKind::CompactionSuspended),
    );

    let rewritten =
        crate::brain::agent::service::context::retire_superseded_marker_obligations(&mut context);
    assert_eq!(
        rewritten, 0,
        "a Suspended marker is not a newer summary, so nothing may be retired"
    );
    assert!(
        marker_text(&context.messages[0])
            .to_lowercase()
            .contains("obligation status: open"),
        "the restart marker's live obligation was stripped"
    );
}

/// The text of a message, for the assertions that care about the document.
fn marker_text(message: &ProviderMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `kind: None` keeps yesterday's behaviour: the banner is read.
#[test]
fn a_none_kind_falls_back_to_the_banner_text() {
    let suspended_banner = "[CONTEXT COMPACTION SUSPENDED — Nothing was summarised.]";
    let restart_banner = format!("{COMPACTION_MARKER_PREFIX} — summary");

    assert!(AgentContext::is_compaction_marker_msg(
        &ProviderMessage::user(suspended_banner)
    ));
    assert!(AgentContext::is_compaction_marker_msg(
        &ProviderMessage::user(restart_banner)
    ));
    assert!(!AgentContext::is_compaction_marker_msg(
        &ProviderMessage::user("just a human question")
    ));
    // A non-user message is never a marker, whatever it carries.
    assert!(!AgentContext::is_compaction_marker_msg(
        &ProviderMessage::assistant("typed").with_kind(MessageKind::CompactionRestart)
    ));
}

/// The markers the in-memory writers build carry the kind they are, so the two
/// readers never have to re-read the banner the writer just composed.
#[test]
fn in_memory_marker_writers_record_their_kind() {
    let mut context = AgentContext::new(Uuid::new_v4(), 200_000);
    context.add_message(ProviderMessage::user("first task"));
    context.compact_with_verbatim_tail("summary".to_string(), 0);
    let restart = context
        .messages
        .iter()
        .find(|m| AgentContext::is_compaction_marker_msg(m))
        .expect("the compaction marker disappeared");
    assert_eq!(
        restart.kind,
        Some(MessageKind::CompactionRestart),
        "a full-window swap restarts the window"
    );

    context.add_message(ProviderMessage::user("second task"));
    context.compact_with_delta_summary("delta summary".to_string());
    let last = context
        .messages
        .iter()
        .rev()
        .find(|m| AgentContext::is_compaction_marker_msg(m))
        .expect("the delta marker disappeared");
    assert_eq!(
        last.kind,
        Some(MessageKind::CompactionDelta),
        "a delta segment extends the window"
    );

    // Consolidation replaces every segment with one fresh boundary.
    context.consolidate_segments("consolidated".to_string());
    let consolidated = context
        .messages
        .iter()
        .find(|m| AgentContext::is_compaction_marker_msg(m))
        .expect("the consolidated marker disappeared");
    assert_eq!(
        consolidated.kind,
        Some(MessageKind::CompactionRestart),
        "consolidation writes a restart, not an extension"
    );
}

/// A reloaded row carries its column into the provider message, so the two
/// in-memory readers and the DB loader answer from the same evidence.
#[tokio::test]
async fn a_loaded_row_carries_its_kind_into_the_context() {
    let (_db, message_service, session_service) = setup().await;
    let session = session_service
        .create_session(Some("Loaded kind".to_string()))
        .await
        .unwrap();
    message_service
        .create_message(
            session.id,
            MessageKind::CompactionDelta,
            format!("{COMPACTION_MARKER_PREFIX} — delta segment"),
        )
        .await
        .unwrap();
    message_service
        .create_message(session.id, MessageKind::Human, "typed".to_string())
        .await
        .unwrap();

    let rows = message_service
        .list_messages_for_session(session.id)
        .await
        .unwrap();
    let context = AgentContext::from_db_messages(session.id, rows, 200_000);
    assert_eq!(
        context.messages[0].kind,
        Some(MessageKind::CompactionDelta),
        "the loader must carry the recorded kind into the provider message"
    );
    assert_eq!(context.messages[1].kind, Some(MessageKind::Human));
    assert_eq!(
        context.marker_indices(),
        vec![0],
        "the column, not the text, decides which loaded rows are markers"
    );
}

// ─── 4. the one-time backfill (#1308, step 4) ────────────────────────────────

/// Every classifier arm, as the `(role, content)` pair a pre-column row could
/// carry. One fixture, so the backfill and the classifier it stands in for are
/// pinned to the SAME answer row by row — the two must be checked against each
/// other before the sniff is deleted, or there is no oracle left.
fn backfill_fixture() -> Vec<(&'static str, String)> {
    let restart = format!("{COMPACTION_MARKER_PREFIX} — The conversation was compacted.");
    let delta = format!(
        "{COMPACTION_MARKER_PREFIX} — {} only the tail",
        crate::brain::agent::context::SEGMENT_SENTINEL
    );
    let suspended = format!(
        "{} — Nothing was summarised.",
        crate::brain::agent::compaction_boundary::SUSPENDED_MARKER_PREFIX
    );
    vec![
        // role decides on its own, before any text is read
        ("assistant", "the answer".to_string()),
        ("assistant", restart.clone()),
        ("system", "plan discarded".to_string()),
        // the busy-lane wrapper outranks everything it frames
        (
            "user",
            format!("{BUSY_LANE_WRAPPER}[System: sub-agent result] done."),
        ),
        (
            "user",
            format!("{BUSY_LANE_WRAPPER}{BUSY_LANE_WRAPPER}[System: x] y"),
        ),
        // …and because the strip repeats, a framed notify header is a push too
        (
            "user",
            format!("{BUSY_LANE_WRAPPER}[session-notify from=cli:x] hi"),
        ),
        ("user", "[session-notify from=cli:x] hi".to_string()),
        // the suspended banner outranks the general compaction prefix
        ("user", suspended),
        ("user", delta),
        ("user", restart),
        // `[System:` in either casing, and a human who only MENTIONS it
        ("user", "[System: reaction added]".to_string()),
        ("user", "[SYSTEM: Compact context now.]".to_string()),
        ("user", "why does it say [System: here?".to_string()),
        ("user", "run the suite".to_string()),
        // a role nobody writes: the classifier says None, so NOTHING is stamped
        ("tool", "output".to_string()),
    ]
}

/// The backfill stamps every pre-column row with exactly what
/// `kind_of_legacy_parts` answers for it, records a state file, and never stamps
/// again — so a tool-result carrier written afterwards (NULL `kind`,
/// deliberately: the block that decides that lives in the provider message and
/// not in the row) keeps its NULL.
///
/// A FILE-backed database on purpose: the state file sits beside the database
/// file, and a `:memory:` database has nowhere to put it (which is why the heal
/// skips one).
#[tokio::test]
async fn the_backfill_stamps_every_arm_once_and_never_touches_a_carrier() {
    use crate::config::profile::with_home_override_async;
    use crate::db::migration_heal::KIND_BACKFILL_DONE_SUFFIX;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(".opencrabs");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("opencrabs.db");
    let state = db_path.with_file_name(format!(
        "{}{}",
        db_path.file_name().unwrap().to_string_lossy(),
        KIND_BACKFILL_DONE_SUFFIX
    ));

    let fixture = backfill_fixture();
    let expected: Vec<Option<MessageKind>> = fixture
        .iter()
        .map(|(role, content)| kind_of_legacy_parts(role, content))
        .collect();
    assert_eq!(
        expected.last().copied().flatten(),
        None,
        "fixture: the unknown-role arm must classify as None, or the NULL-count \
         assertion below proves nothing"
    );

    let db = with_home_override_async(home.clone(), async {
        let db = Database::connect(&db_path).await.unwrap();
        db.run_migrations().await.unwrap();
        db
    })
    .await;

    // `run_migrations` on a fresh database already ran the pass — over zero
    // rows, since every row a compiled build writes carries a kind — and left
    // its marker behind. The state this heal exists for is the other one: rows
    // that arrived BEFORE the pass, carrying NULL. So the marker comes off and
    // the rows go in, exactly as a pre-column profile looks.
    let _ = std::fs::remove_file(&state);
    assert!(
        !state.exists(),
        "fixture: the state file must be gone before the pass under test"
    );

    let session_repo = SessionRepository::new(db.pool().clone());
    let message_repo = MessageRepository::new(db.pool().clone());
    let session = Session::new(
        Some("Backfill".to_string()),
        Some("model".to_string()),
        None,
    );
    session_repo.create(&session).await.unwrap();
    for (i, (role, content)) in fixture.iter().enumerate() {
        // `Message::new` is the pre-column constructor: it stamps NO kind.
        let row = Message::new(session.id, role.to_string(), content.clone(), i as i32 + 1);
        message_repo.create(&row).await.unwrap();
    }

    // First pass: everything the classifier can name is stamped.
    let stamped = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::heal_messages_kind_backfill(conn))
        .await
        .unwrap()
        .unwrap();
    let nameable = expected.iter().filter(|k| k.is_some()).count();
    assert!(
        stamped,
        "the first pass must report that it stamped the {nameable} nameable row(s)"
    );
    let null_left: i64 = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| {
            conn.query_row(
                "SELECT count(*) FROM messages WHERE kind IS NULL",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        null_left as usize,
        fixture.len() - nameable,
        "only the rows the classifier cannot name may stay NULL"
    );

    // Row-by-row agreement with the classifier whose place this takes.
    let rows: Vec<(String, String, Option<String>)> = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| {
            let mut stmt =
                conn.prepare("SELECT role, content, kind FROM messages ORDER BY rowid")?;
            let out = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, rusqlite::Error>(out)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rows.len(), fixture.len());
    for ((role, content), (db_role, db_content, db_kind)) in fixture.iter().zip(rows.iter()) {
        assert_eq!(db_role.as_str(), *role);
        assert_eq!(db_content.as_str(), content.as_str());
        let want = kind_of_legacy_parts(role, content).map(|k| k.as_str().to_string());
        assert_eq!(
            db_kind, &want,
            "the backfill and kind_of_legacy_parts must agree on {role}: {content:?}"
        );
    }

    // The state file is written only after a clean pass, beside the database.
    assert!(
        state.exists(),
        "a clean pass must record itself at {}",
        state.display()
    );
    assert_eq!(
        std::fs::metadata(&state).unwrap().len(),
        0,
        "the marker is empty — its presence is the whole assertion"
    );

    // A tool-result carrier written AFTER the pass keeps NULL, and a second pass
    // stamps nothing: the marker short-circuits it before it can mislabel a row
    // whose NULL is a block-shape fact rather than a missing label.
    let carrier = Message::new(
        session.id,
        "user".to_string(),
        "tool output that looks like a human typed it".to_string(),
        2_000,
    );
    message_repo.create(&carrier).await.unwrap();
    let again = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::heal_messages_kind_backfill(conn))
        .await
        .unwrap()
        .unwrap();
    assert!(!again, "a second pass must stamp nothing");
    let carrier_after = message_repo.find_by_id(carrier.id).await.unwrap().unwrap();
    assert_eq!(
        carrier_after.kind, None,
        "a tool-result carrier's NULL kind must survive: it is outside the kind \
         population, and a re-running scan would label it by accident"
    );
}

/// The pre-granular `kind = 'compaction'` rows are folded into the granular
/// spelling by their OWN text, once, and the state file
/// `-kind-granular-done` records the pass.
///
/// Three populations share this database and must be told apart:
///
/// - a COARSE row (`kind = 'compaction'`, the pre-#1308 spelling that
///   `MessageKind::from_str` deliberately refuses) is rewritten to the kind
///   `kind_of_legacy_parts` answers for its own bytes;
/// - an ALREADY-GRANULAR row (`compaction_restart`) is not in this pass's
///   population at all and keeps both its kind and its text;
/// - a TOOL-RESULT CARRIER (`kind IS NULL`) is outside the population too and
///   must still be NULL afterwards — the fold never promotes a NULL.
///
/// The coarse delta row is the classifier-follows-text leg: the fold does not
/// assume "coarse means restart", it asks the classifier.
///
/// A FILE-backed database on purpose: the state file sits beside the database
/// file, and a `:memory:` database has nowhere to put it (which is why the heal
/// skips one).
#[tokio::test]
async fn the_granular_fold_rewrites_only_the_coarse_compaction_rows() {
    use crate::config::profile::with_home_override_async;
    use crate::db::migration_heal::KIND_GRANULAR_DONE_SUFFIX;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(".opencrabs");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("opencrabs.db");
    // The state file this pass records itself with, beside the database:
    // `opencrabs.db-kind-granular-done`.
    let state = db_path.with_file_name(format!(
        "{}{}",
        db_path.file_name().unwrap().to_string_lossy(),
        KIND_GRANULAR_DONE_SUFFIX
    ));

    let db = with_home_override_async(home.clone(), async {
        let db = Database::connect(&db_path).await.unwrap();
        db.run_migrations().await.unwrap();
        db
    })
    .await;

    let session_repo = SessionRepository::new(db.pool().clone());
    let message_repo = MessageRepository::new(db.pool().clone());
    let session = Session::new(
        Some("Granular fold".to_string()),
        Some("model".to_string()),
        None,
    );
    session_repo.create(&session).await.unwrap();

    // Exactly the shape the 66 measured ops rows carry: a `user` row opening
    // the cron-boundary banner, stored under the coarse pre-#1308 value.
    let coarse_restart_text = format!(
        "{COMPACTION_MARKER_PREFIX} — Cron job execution boundary] the window above was \
         compacted."
    );
    let mut coarse_restart = Message::new(
        session.id,
        "user".to_string(),
        coarse_restart_text.clone(),
        1,
    );
    coarse_restart.kind = Some("compaction".to_string());
    message_repo.create(&coarse_restart).await.unwrap();

    // A coarse DELTA row: the fold must follow the classifier, not assume that
    // the coarse value always means a restart.
    let coarse_delta_text = format!(
        "{COMPACTION_MARKER_PREFIX} — {} only the tail",
        crate::brain::agent::context::SEGMENT_SENTINEL
    );
    let mut coarse_delta = Message::new(session.id, "user".to_string(), coarse_delta_text, 2);
    coarse_delta.kind = Some("compaction".to_string());
    message_repo.create(&coarse_delta).await.unwrap();

    // A coarse row in a role the classifier cannot name keeps its coarse value:
    // NULL would claim it is outside the kind population, which it is not.
    let mut coarse_unknown = Message::new(session.id, "tool".to_string(), "output".to_string(), 3);
    coarse_unknown.kind = Some("compaction".to_string());
    message_repo.create(&coarse_unknown).await.unwrap();

    // Already granular: not this pass's population.
    let mut already = Message::new(
        session.id,
        "user".to_string(),
        format!("{COMPACTION_MARKER_PREFIX} — the conversation was compacted."),
        4,
    );
    already.kind = Some(MessageKind::CompactionRestart.as_str().to_string());
    message_repo.create(&already).await.unwrap();

    // A tool-result carrier: deliberately NULL, and must stay NULL.
    let carrier = Message::new(
        session.id,
        "user".to_string(),
        "tool output that looks like a human typed it".to_string(),
        5,
    );
    message_repo.create(&carrier).await.unwrap();

    let _ = std::fs::remove_file(&state);
    assert!(
        !state.exists(),
        "fixture: the state file must be gone before the pass under test"
    );

    let folded = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::heal_messages_kind_granular(conn))
        .await
        .unwrap()
        .unwrap();
    assert!(
        folded,
        "the first pass must report that it folded the coarse rows"
    );

    // What the row reads back as, after the fold.
    async fn kind_of(repo: &MessageRepository, id: Uuid) -> Option<String> {
        repo.find_by_id(id).await.unwrap().unwrap().kind
    }
    assert_eq!(
        kind_of(&message_repo, coarse_restart.id).await,
        Some(MessageKind::CompactionRestart.as_str().to_string()),
        "the coarse cron-boundary row must become the kind its banner names"
    );
    assert_eq!(
        kind_of(&message_repo, coarse_delta.id).await,
        Some(MessageKind::CompactionDelta.as_str().to_string()),
        "a coarse DELTA row follows the classifier, not an assumption that coarse means restart"
    );
    assert_eq!(
        kind_of(&message_repo, coarse_unknown.id).await,
        Some("compaction".to_string()),
        "a coarse row the classifier cannot name keeps its value — it is never nulled"
    );
    assert_eq!(
        kind_of(&message_repo, already.id).await,
        Some(MessageKind::CompactionRestart.as_str().to_string()),
        "an already-granular row is outside this pass's population and is untouched"
    );
    assert_eq!(
        kind_of(&message_repo, carrier.id).await,
        None,
        "a tool-result carrier's NULL kind must survive the fold"
    );

    // A clean pass records itself at `opencrabs.db-kind-granular-done`.
    assert!(
        state.exists(),
        "a clean pass must record itself at {}",
        state.display()
    );
    assert_eq!(
        std::fs::metadata(&state).unwrap().len(),
        0,
        "the marker is empty — its presence is the whole assertion"
    );

    // A second pass is a no-op: the state file short-circuits it, and it must
    // report that it changed nothing.
    let again = db
        .pool()
        .get()
        .await
        .unwrap()
        .interact(|conn| crate::db::migration_heal::heal_messages_kind_granular(conn))
        .await
        .unwrap()
        .unwrap();
    assert!(!again, "a second pass must fold nothing");
    assert_eq!(
        kind_of(&message_repo, coarse_unknown.id).await,
        Some("compaction".to_string()),
        "the second pass must not touch the row the first pass left alone"
    );
}
