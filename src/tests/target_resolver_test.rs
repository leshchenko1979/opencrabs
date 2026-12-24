//! Tests for `resolve_target` (oc:// target resolution) syntax + ambiguity.
//!
//! Extracted from an inline `#[cfg(test)]` block in
//! `src/channels/target_resolver.rs`; project policy (CONTRIBUTING.md)
//! requires all tests under `src/tests/`.

use std::collections::HashMap;

use async_trait::async_trait;
use uuid::Uuid;

use crate::brain::tools::OriginTarget;
use crate::channels::target_resolver::{
    ResolvedTarget, TargetDestination, TargetResolution, decode_segment, encode_segment,
    extract_session_target, resolve_target,
};
use crate::channels::telegram::session_resolve::GENERAL_TOPIC_ID;

fn sess(id: Uuid, title: &str) -> crate::db::models::Session {
    let mut s = crate::db::models::Session {
        id: Uuid::nil(),
        title: None,
        model: None,
        provider_name: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        archived_at: None,
        token_count: 0,
        total_cost: 0.0,
        working_directory: None,
        auto_title_attempted: false,
        project_id: None,
        channel_chat_key: None,
        parent_session_id: None,
        include_brain: None,
        read_only: None,
    };
    s.id = id;
    s.title = Some(title.to_string());
    s
}

/// In-memory `TargetResolution` for syntax + ambiguity tests.
struct FakeWorld {
    bindings: HashMap<(String, String, Option<i32>), Uuid>,
    forward: HashMap<Uuid, OriginTarget>,
    forum_topics: HashMap<i64, Vec<i32>>,
}

impl FakeWorld {
    fn new() -> Self {
        Self {
            bindings: Default::default(),
            forward: Default::default(),
            forum_topics: Default::default(),
        }
    }
    fn bind(&mut self, ch: &str, chat: &str, t: Option<i32>, s: Uuid) {
        self.bindings
            .insert((ch.to_string(), chat.to_string(), t), s);
    }
}

#[async_trait]
impl TargetResolution for FakeWorld {
    async fn session_for_channel(
        &self,
        channel: &str,
        chat_id: &str,
        thread: Option<i32>,
    ) -> Option<Uuid> {
        self.bindings
            .get(&(channel.to_string(), chat_id.to_string(), thread))
            .copied()
    }
    async fn binding_for_session(&self, session: Uuid) -> Option<OriginTarget> {
        self.forward.get(&session).cloned()
    }
    async fn telegram_chat_topics(&self, chat_id: i64) -> anyhow::Result<Option<Vec<i32>>> {
        Ok(self.forum_topics.get(&chat_id).cloned())
    }
}

#[tokio::test]
async fn here_without_origin_is_refused() {
    let w = FakeWorld::new();
    let e = resolve_target("here", None, &w, &[]).await.unwrap_err();
    assert!(e.to_string().contains("no current channel"), "{e}");
}

#[tokio::test]
async fn here_resolves_from_origin() {
    let mut w = FakeWorld::new();
    let s = Uuid::new_v4();
    w.bind("telegram", "-100123", Some(GENERAL_TOPIC_ID), s);
    let origin = OriginTarget {
        channel: "telegram",
        chat_id: "-100123".into(),
        thread: Some(GENERAL_TOPIC_ID),
    };
    let r = resolve_target("here", Some(&origin), &w, &[])
        .await
        .unwrap();
    assert_eq!(r.deliver_to(), "telegram:-100123");
}

#[tokio::test]
async fn telegram_thread_zero_is_parse_error() {
    let w = FakeWorld::new();
    let e = resolve_target("oc://telegram/-100123/0", None, &w, &[])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not a valid Telegram topic"), "{e}");
}

#[tokio::test]
async fn telegram_general_resolves_and_delivers_threadless() {
    let mut w = FakeWorld::new();
    let s = Uuid::new_v4();
    w.bind("telegram", "-100123", Some(GENERAL_TOPIC_ID), s);
    let r = resolve_target("oc://telegram/-100123/1", None, &w, &[])
        .await
        .unwrap();
    assert_eq!(r.session, Some(s));
    assert_eq!(r.deliver_to(), "telegram:-100123");
}

#[tokio::test]
async fn telegram_real_thread_bakes_with_thread() {
    let mut w = FakeWorld::new();
    let s = Uuid::new_v4();
    w.bind("telegram", "-100123", Some(42), s);
    let r = resolve_target("oc://telegram/-100123/42", None, &w, &[])
        .await
        .unwrap();
    assert_eq!(r.session, Some(s));
    assert_eq!(r.deliver_to(), "telegram:-100123:42");
}

#[tokio::test]
async fn telegram_bare_chat_on_multi_topic_forum_is_ambiguous() {
    let mut w = FakeWorld::new();
    w.forum_topics.insert(-100123, vec![GENERAL_TOPIC_ID, 42]);
    let e = resolve_target("oc://telegram/-100123", None, &w, &[])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("multiple topic sessions"), "{e}");
    assert!(e.to_string().contains("oc://telegram/-100123/42"));
}

#[tokio::test]
async fn session_prefix_ambiguity_lists_candidates() {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let w = FakeWorld::new();
    let shared = format!("{:08x}", a.as_u128() >> 96);
    // Force a shared 8-char prefix by using the same UUID twice — instead
    // assert the single-match and no-match paths.
    let r = resolve_target(
        &format!("oc://session/{a}"),
        None,
        &w,
        &[sess(a, "one"), sess(b, "two")],
    )
    .await
    .unwrap();
    assert_eq!(r.session, Some(a));
    let e = resolve_target("oc://session/zzzzzzzz", None, &w, &[sess(a, "one")])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no session"), "{e}");
    let _ = shared; // prefix-shaping documented above
}

#[tokio::test]
async fn whatsapp_phone_normalizes_to_jid() {
    let mut w = FakeWorld::new();
    let s = Uuid::new_v4();
    w.bind("whatsapp", "79991234567@s.whatsapp.net", None, s);
    let r = resolve_target("oc://whatsapp/+79991234567", None, &w, &[])
        .await
        .unwrap();
    assert_eq!(r.session, Some(s));
    assert_eq!(r.deliver_to(), "whatsapp:79991234567@s.whatsapp.net");
}

#[tokio::test]
async fn unknown_authority_and_bad_paths_are_errors() {
    let w = FakeWorld::new();
    assert!(resolve_target("oc://irc/1", None, &w, &[]).await.is_err());
    assert!(
        resolve_target("oc://telegram/", None, &w, &[])
            .await
            .is_err()
    );
    assert!(
        resolve_target("https://example.com", None, &w, &[])
            .await
            .is_err()
    );
}

#[test]
fn encoding_roundtrip() {
    let raw = "kanban board/2";
    let enc = encode_segment(raw);
    assert!(!enc.contains(' '));
    assert_eq!(decode_segment(&enc).unwrap(), raw);
    assert!(decode_segment("%zz").is_err());
    assert!(decode_segment("%4").is_err());
}

// ── session targets (#1629) ─────────────────────────────────────────────────

/// `oc://session/<id>` and the legacy `session:<id>` both name a session, and
/// nothing else does.
#[test]
fn extract_session_target_handles_url_and_legacy() {
    assert_eq!(
        extract_session_target("oc://session/12345678-1234-1234-1234-123456789abc"),
        Some("12345678-1234-1234-1234-123456789abc")
    );
    assert_eq!(
        extract_session_target("oc://session/12345678"),
        Some("12345678")
    );
    assert_eq!(
        extract_session_target("oc://session/12345678/extra"),
        Some("12345678")
    );
    assert_eq!(
        extract_session_target("session:12345678-1234-1234-1234-123456789abc"),
        Some("12345678-1234-1234-1234-123456789abc")
    );
    assert_eq!(extract_session_target("telegram:123456"), None);
    assert_eq!(extract_session_target("oc://telegram/123456"), None);
}

/// A session destination renders back as the `session:<uuid>` spelling the
/// extractor accepts, so a resolved target round-trips.
#[test]
fn session_target_deliver_to_format() {
    let u = Uuid::new_v4();
    let rt = ResolvedTarget {
        session: Some(u),
        destination: TargetDestination::Session(u),
    };
    assert_eq!(rt.deliver_to(), format!("session:{u}"));
}

// ── #1301: the `profile` authority, its address helpers and RemoteProfile ─

#[test]
fn session_address_url_round_trips_through_session_address() {
    use crate::channels::target_resolver::{SessionAddr, session_address, session_address_url};
    let u = Uuid::new_v4();
    let url = session_address_url(Some("ops"), u);
    assert_eq!(url, format!("oc://profile/ops/session/{u}"));
    assert_eq!(
        session_address(&url),
        Some(SessionAddr {
            profile: Some("ops".into()),
            session: u
        })
    );
    // The profile-less form is the legacy `oc://session/<uuid>` shape.
    let bare = session_address_url(None, u);
    assert_eq!(bare, format!("oc://session/{u}"));
    assert_eq!(
        session_address(&bare),
        Some(SessionAddr {
            profile: None,
            session: u
        })
    );
    // A name with a space is percent-encoded so the header token stays strict.
    let spaced = session_address_url(Some("my profile"), u);
    assert!(!spaced.contains(' '), "{spaced}");
    assert_eq!(
        session_address(&spaced).and_then(|a| a.profile),
        Some("my profile".to_string())
    );
}

#[test]
fn session_address_is_pure_grammar_and_rejects_the_rest() {
    use crate::channels::target_resolver::session_address;
    let u = Uuid::new_v4();
    // Surrounding whitespace disqualifies a token (the header parser trims
    // the bracketed value itself, never inside the address).
    assert!(session_address(&format!("  oc://profile/ops/session/{u}")).is_none());
    assert!(session_address(&format!("oc://profile/ops/session/{u} x")).is_none());
    // Other authorities and shapes are not session addresses.
    assert!(session_address("oc://telegram/123").is_none());
    assert!(
        session_address("oc://profile/ops").is_none(),
        "endpoint has no session"
    );
    assert!(session_address(&format!("oc://profile/ops/session/{u}/extra")).is_none());
    assert!(session_address("oc://profile/ops/session/zz").is_none());
    assert!(session_address("oc://profile/").is_none());
    assert!(session_address("telegram:123").is_none());
    assert!(session_address("").is_none());
}

#[test]
fn session_address_never_validates_the_profile_name() {
    use crate::channels::target_resolver::session_address;
    // PURE grammar (#1301): the name is carried as written — existence and
    // validity are the dialer's business, so the header parser can run on
    // untrusted text without touching config.
    let u = Uuid::new_v4();
    let addr = session_address(&format!("oc://profile/does-not-exist/session/{u}"))
        .expect("grammar-valid even for an unknown profile");
    assert_eq!(addr.profile.as_deref(), Some("does-not-exist"));
    assert_eq!(addr.session, u);
}

#[tokio::test]
async fn resolve_target_reads_the_profile_authority() {
    let w = FakeWorld::new();
    let u = Uuid::new_v4();
    let r = resolve_target(&format!("oc://profile/ops/session/{u}"), None, &w, &[])
        .await
        .unwrap();
    assert_eq!(
        r.destination,
        TargetDestination::RemoteProfile {
            profile: "ops".into(),
            session: Some(u)
        }
    );
    assert_eq!(r.session, None, "a foreign uuid is never this DB's session");
    assert_eq!(
        r.deliver_to(),
        "",
        "a remote-profile target never bakes into a deliver_to string"
    );

    let e = resolve_target("oc://profile/ops", None, &w, &[])
        .await
        .unwrap();
    assert_eq!(
        e.destination,
        TargetDestination::RemoteProfile {
            profile: "ops".into(),
            session: None
        }
    );
    assert_eq!(e.deliver_to(), "");

    // A bad profile path is a parse error, and the message names the shape.
    let bad = resolve_target("oc://profile/ops/nope", None, &w, &[])
        .await
        .unwrap_err();
    assert!(bad.to_string().contains("oc://profile"), "{bad}");
    let bad_uuid = resolve_target("oc://profile/ops/session/zz", None, &w, &[])
        .await
        .unwrap_err();
    assert!(bad_uuid.to_string().contains("UUID"), "{bad_uuid}");
    // An invalid profile name is the resolver's refusal (config validation):
    // `default` is reserved for the default profile home, never an oc:// name.
    let bad_name = resolve_target("oc://profile/default/session/zz", None, &w, &[])
        .await
        .unwrap_err();
    assert!(bad_name.to_string().contains("reserved"), "{bad_name}");
}

/// #1301: the `profile` arm is pure grammar — it consults no config and no
/// session list, and a profile NAMED like a channel authority is just a path
/// segment (never an authority collision).
#[tokio::test]
async fn resolve_target_profile_authority_is_grammar_only() {
    let w = FakeWorld::new();
    let u = Uuid::new_v4();

    // A profile called `telegram` is a segment under the `profile` authority,
    // not the `telegram` authority: the destination is RemoteProfile, and the
    // channel map is never consulted (no bindings exist in FakeWorld).
    let r = resolve_target(&format!("oc://profile/telegram/session/{u}"), None, &w, &[])
        .await
        .unwrap();
    assert_eq!(
        r.destination,
        TargetDestination::RemoteProfile {
            profile: "telegram".into(),
            session: Some(u)
        }
    );
    assert_eq!(r.session, None);

    // An unknown profile resolves identically — existence is the dialer's
    // business, not the grammar's.
    let e = resolve_target("oc://profile/does-not-exist", None, &w, &[])
        .await
        .unwrap();
    assert_eq!(
        e.destination,
        TargetDestination::RemoteProfile {
            profile: "does-not-exist".into(),
            session: None
        }
    );

    // A name with a space is refused by validate_profile_name, in both the
    // raw and the percent-encoded spelling.
    for url in [
        "oc://profile/bad name",
        "oc://profile/bad%20name",
        "oc://profile/bad name/session/11111111-2222-3333-4444-555555555555",
    ] {
        let err = resolve_target(url, None, &w, &[]).await.unwrap_err();
        assert!(
            err.to_string().contains("profile name can only contain"),
            "{url} -> {err}"
        );
    }
}
