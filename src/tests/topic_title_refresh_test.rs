//! #1328 — a forum-topic rename must move the bound session's title.
//!
//! The title was written once at session creation and never revisited: the
//! lazy label refresh rebuilt its template from the same stale name (so the
//! middle label matched and the predicate never fired), and auto-title skips
//! group/topic titles entirely (`is_default_channel_title` is false for them).
//!
//! `refresh_bound_session_title` is the eager path that runs at the rename
//! event. Two contracts are pinned here:
//! 1. a session whose title still carries the machine-generated topic name
//!    gets the new name;
//! 2. a MANUAL title — written by the `rename_session` tool, which goes
//!    straight to `update_session_title` — is never stomped.
//!
//! Every test runs against an in-memory DB and the `ServiceContext` is built on
//! that same pool (CODE.md item 10 — nothing here can reach a live profile).

use crate::channels::telegram::handler::refresh_bound_session_title;
use crate::db::{BindingOrigin, Database, SessionBindingRepository};
use crate::services::{ServiceContext, SessionService};
use uuid::Uuid;

const CHAT: i64 = -1_003_936_827;
const CHAT_STR: &str = "-1003936827";
const TOPIC: i32 = 77;

async fn setup(stored_title: &str) -> (Database, SessionService, Uuid) {
    let db = Database::connect_in_memory().await.expect("in-memory db");
    db.run_migrations().await.expect("migrations");
    let svc = SessionService::new(ServiceContext::new(db.pool().clone()));
    let session = svc
        .create_session(Some(stored_title.to_string()))
        .await
        .expect("create session");
    (db, svc, session.id)
}

async fn bind(db: &Database, session: Uuid) {
    SessionBindingRepository::new(db.pool().clone())
        .upsert(
            session.to_string(),
            "telegram",
            CHAT_STR,
            Some(TOPIC),
            BindingOrigin::Text,
        )
        .await
        .expect("bind session to topic");
}

fn topic_title(topic_name: &str) -> String {
    format!("Telegram: Dev Group / {topic_name} [chat:{CHAT}:topic:{TOPIC}]")
}

#[tokio::test]
async fn topic_rename_refreshes_bound_session_title() {
    let (db, svc, sid) = setup(&topic_title("Old Name")).await;
    bind(&db, sid).await;

    refresh_bound_session_title(
        &SessionBindingRepository::new(db.pool().clone()),
        &svc,
        CHAT,
        "Dev Group",
        "New Name",
        TOPIC,
    )
    .await;

    let session = svc.get_session(sid).await.expect("get").expect("exists");
    assert_eq!(
        session.title.as_deref(),
        Some(topic_title("New Name").as_str())
    );
}

#[tokio::test]
async fn manual_title_is_not_stomped_by_topic_rename() {
    let (db, svc, sid) = setup("Property matching audit").await;
    bind(&db, sid).await;

    refresh_bound_session_title(
        &SessionBindingRepository::new(db.pool().clone()),
        &svc,
        CHAT,
        "Dev Group",
        "New Name",
        TOPIC,
    )
    .await;

    let session = svc.get_session(sid).await.expect("get").expect("exists");
    assert_eq!(
        session.title.as_deref(),
        Some("Property matching audit"),
        "a manual rename_session title must win over the topic-name refresh"
    );
}

#[tokio::test]
async fn topic_rename_without_a_binding_is_a_noop() {
    let (db, svc, sid) = setup(&topic_title("Old Name")).await;
    // Deliberately no binding row: the rename is not ours to title.
    refresh_bound_session_title(
        &SessionBindingRepository::new(db.pool().clone()),
        &svc,
        CHAT,
        "Dev Group",
        "New Name",
        TOPIC,
    )
    .await;

    let session = svc.get_session(sid).await.expect("get").expect("exists");
    assert_eq!(
        session.title.as_deref(),
        Some(topic_title("Old Name").as_str())
    );
}
