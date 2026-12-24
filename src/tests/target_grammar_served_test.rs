//! #1303 drift guard: the `oc://` target grammar is served, from ONE const.
//!
//! Before #1303 the grammar lived in the module doc of
//! `src/channels/target_resolver.rs` (repo-internal, invisible to an agent
//! running on another profile) and was duplicated by hand into four partial,
//! mutually inconsistent copies inside tool schema strings. A tool
//! `description()` / `input_schema()` string is the only instruction surface
//! that ships in every request: a built-in skill body loads only on `/slash`
//! use (#946) and a brain file need not exist for the profile addressed.
//!
//! This suite is the drift guard. `TARGET_URL_GRAMMAR` is the single const;
//! these tests prove the tools actually SERVE it (session_notify and
//! cron_manage) or point at the forms it names (a2a_send, profile_list —
//! which take no `oc://` URL and must NOT carry a second copy).

use crate::brain::tools::a2a_send::A2aSendTool;
use crate::brain::tools::cron_manage::CronManageTool;
use crate::brain::tools::profile_list::ProfileListTool;
use crate::brain::tools::session::SessionNotifyTool;
use crate::brain::tools::r#trait::Tool;
use crate::channels::target_resolver::TARGET_URL_GRAMMAR;

/// The const names every authority the resolver accepts, one compact string.
#[test]
fn target_url_grammar_const_carries_the_whole_grammar() {
    assert!(
        !TARGET_URL_GRAMMAR.trim().is_empty(),
        "TARGET_URL_GRAMMAR must not be empty"
    );
    for authority in [
        "oc://session/",
        "oc://profile/",
        "oc://telegram/",
        "oc://discord/",
        "oc://slack/",
        "oc://whatsapp/",
    ] {
        assert!(
            TARGET_URL_GRAMMAR.contains(authority),
            "grammar omits {authority}: {TARGET_URL_GRAMMAR}"
        );
    }
    // The ambient token is the BARE `here` — `oc://here` is a parse error
    // ("unknown oc:// authority"), so the served copy must never spell it
    // with a scheme.
    assert!(
        TARGET_URL_GRAMMAR.contains("'here'"),
        "grammar omits the ambient here token: {TARGET_URL_GRAMMAR}"
    );
    assert!(
        !TARGET_URL_GRAMMAR.contains("oc://here"),
        "oc://here does not resolve; serving it would be a false instruction: \
         {TARGET_URL_GRAMMAR}"
    );
    // Legacy deliver_to forms stay accepted so existing cron rows keep working.
    assert!(
        TARGET_URL_GRAMMAR.contains("telegram:<chat>"),
        "grammar omits the legacy telegram:<chat>[:<thread>] form: {TARGET_URL_GRAMMAR}"
    );
    assert!(
        TARGET_URL_GRAMMAR.contains("session:<uuid>"),
        "grammar omits the legacy session:<uuid> form: {TARGET_URL_GRAMMAR}"
    );
    // Two rules a consumer must be able to read off the served text.
    assert!(
        TARGET_URL_GRAMMAR.contains("thread=0"),
        "grammar omits the thread=0 parse error: {TARGET_URL_GRAMMAR}"
    );
    assert!(
        TARGET_URL_GRAMMAR.contains("8-char-prefix"),
        "grammar omits the session prefix form: {TARGET_URL_GRAMMAR}"
    );
}

/// session_notify is the only CORE target-taking tool — its schema ships in
/// every request, so its description must carry the const verbatim.
#[test]
fn session_notify_description_serves_the_grammar_const() {
    let desc = SessionNotifyTool.description();
    assert!(
        desc.contains(TARGET_URL_GRAMMAR),
        "session_notify description must embed TARGET_URL_GRAMMAR verbatim"
    );
    // The pre-existing semantics are still there (appended, not replaced).
    assert!(desc.contains("QUEUES"), "queue semantics lost");
    assert!(desc.contains("REDIRECTED"), "redirect semantics lost");
}

/// session_notify's `target_session` accepts the SESSION subset ONLY, and the
/// schema must not contradict the const it now sits beside.
#[test]
fn session_notify_target_session_schema_is_tightened_to_the_session_subset() {
    let schema = SessionNotifyTool.input_schema();
    let desc = schema["properties"]["target_session"]["description"]
        .as_str()
        .expect("target_session description");
    assert!(
        desc.contains("FULL uuid"),
        "the full-uuid requirement must be stated: {desc}"
    );
    assert!(
        desc.contains("REFUSED"),
        "the oc://profile/<name>-alone refusal must be stated: {desc}"
    );
    assert!(
        desc.contains("no 8-char prefix"),
        "the no-prefix rule must be stated: {desc}"
    );
}

/// cron_manage's `deliver_to` is the full grammar PLUS the cron-only
/// semantics the const cannot carry.
#[tokio::test]
async fn cron_manage_deliver_to_description_serves_the_grammar_const() {
    let db = crate::db::Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let repo = crate::db::repository::CronJobRepository::new(db.pool().clone());
    let tool = CronManageTool::new(repo);
    let schema = tool.input_schema();
    let desc = schema["properties"]["deliver_to"]["description"]
        .as_str()
        .expect("deliver_to description");
    assert!(
        desc.contains(TARGET_URL_GRAMMAR),
        "cron_manage deliver_to must embed TARGET_URL_GRAMMAR verbatim"
    );
    // The cron-specific semantics the const does not carry.
    assert!(
        desc.contains("PASSIVE") && desc.contains("ACTIVE TURN"),
        "passive-channel vs active-session split lost: {desc}"
    );
    assert!(
        desc.contains("resolved ONCE"),
        "the resolve-once-at-bake-time rule lost: {desc}"
    );
    assert!(desc.contains("HTTP(S) URL"), "the webhook arm lost: {desc}");
    assert!(
        desc.contains("THIS profile only"),
        "the same-profile-only cron limit lost: {desc}"
    );
}

/// a2a_send takes NO `oc://` URL, so it must NOT paste the grammar — only
/// state that its `profile` name is the same one `oc://profile/<name>` uses.
#[test]
fn a2a_send_names_the_shared_profile_without_copying_the_grammar() {
    let tool = A2aSendTool::new();
    let desc = tool.description();
    assert!(
        desc.contains("oc://profile/<name>"),
        "a2a_send must name the oc://profile/<name> target in session_notify: {desc}"
    );
    assert!(
        !desc.contains(TARGET_URL_GRAMMAR),
        "a2a_send accepts no oc:// URL and must not carry the grammar: {desc}"
    );
    let schema = tool.input_schema();
    let profile_desc = schema["properties"]["profile"]["description"]
        .as_str()
        .expect("profile description");
    assert!(
        profile_desc.contains("oc://profile/<name>"),
        "a2a_send's profile param must name the shared <name>: {profile_desc}"
    );
}

/// profile_list serves the map from profile name to `oc://profile/<name>`.
#[test]
fn profile_list_description_names_the_oc_profile_target() {
    let tool = ProfileListTool::new();
    let desc = tool.description();
    assert!(
        desc.contains("oc://profile/<name>"),
        "profile_list must name the oc://profile/<name> target: {desc}"
    );
    assert!(
        desc.contains("session_notify"),
        "profile_list must say which tool takes that target: {desc}"
    );
    assert!(
        !desc.contains(TARGET_URL_GRAMMAR),
        "profile_list takes no target and must not carry the grammar: {desc}"
    );
}
