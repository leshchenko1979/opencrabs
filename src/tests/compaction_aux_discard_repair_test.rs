//! #1099 — an auxiliary-file discard must not outlive its parent skill.
//!
//! A continuation document can carry `active_skills: [opencrabs-dev]` beside
//! `discard_skills: [opencrabs-dev/editor.md]`. Applying both is
//! self-contradictory: the aux branch of `unregister_active_skill` removes ONLY
//! the file from `seen_aux` and leaves the parent slug ACTIVE, so a lane wakes
//! holding the ROUTER (`SKILL.md`) and not the PROCEDURE (`editor.md`) — and the
//! surviving ACTIVE slug makes the loss invisible in the next inventory block.
//!
//! These drive the repair helper directly. It is the apply chokepoint's whole
//! filter, so what it returns IS the discard set the loop iterates.

use crate::brain::agent::service::context::ContextManifest;
use crate::brain::agent::service::tool_loop::refuse_aux_discards_of_active_skills;

/// Build a manifest from the two skill lists, leaving tools and documents empty.
fn manifest(active: &[&str], discard: &[&str]) -> ContextManifest {
    ContextManifest {
        active_skills: active.iter().map(|s| s.to_string()).collect(),
        discard_skills: discard.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

/// The defect itself: the summary keeps `x` and throws away `x/y.md`. Honouring
/// that would strip the procedure while the router stayed ACTIVE, so the entry
/// is refused and the discard set comes back EMPTY.
#[test]
fn an_aux_discard_of_a_kept_skill_is_refused() {
    let m = manifest(&["x"], &["x/y.md"]);
    let honoured = refuse_aux_discards_of_active_skills(&m);
    assert!(
        honoured.is_empty(),
        "an aux discard whose parent stays active must be refused, got: {honoured:?}"
    );
}

/// The unload surface must survive: a WHOLE-slug discard carries no aux file, so
/// it is not the contradiction — it drops the skill and its aux files together
/// and is the only way a session can shed a finished job's skill.
#[test]
fn a_whole_slug_discard_is_still_honoured() {
    let m = manifest(&["x"], &["x"]);
    assert_eq!(
        refuse_aux_discards_of_active_skills(&m),
        vec!["x".to_string()],
        "a whole-skill discard is the product's only unload path and must pass"
    );
}

/// The legitimate aux drop: the parent is not being kept, so dropping one of its
/// documents is a narrowing the next inventory can see.
#[test]
fn an_aux_discard_of_an_inactive_skill_is_still_honoured() {
    let m = manifest(&[], &["x/y.md"]);
    assert_eq!(
        refuse_aux_discards_of_active_skills(&m),
        vec!["x/y.md".to_string()],
        "an aux discard with no live parent is legitimate and must pass"
    );
}

/// Collision is exact slug equality, never a raw prefix match: `dev` must not
/// collide with `dev-tools`, or an unrelated live skill would shield a discard
/// the summary asked for.
#[test]
fn a_prefix_sharing_slug_is_not_a_collision() {
    let m = manifest(&["dev-tools"], &["dev/x.md"]);
    assert_eq!(
        refuse_aux_discards_of_active_skills(&m),
        vec!["dev/x.md".to_string()],
        "`dev-tools` must not shield a discard of `dev`"
    );
}

/// Both sides normalise through the crate's single rule (#179): the manifest
/// writes `/x` and `x` interchangeably, so the leading-slash spelling of the
/// SAME skill must still collide.
#[test]
fn a_leading_slash_on_the_active_side_still_collides() {
    let m = manifest(&["/x"], &["x/y.md"]);
    assert!(
        refuse_aux_discards_of_active_skills(&m).is_empty(),
        "`/x` and `x` are the same skill; the contradiction must be refused"
    );
}

/// The refusal is observable: exactly one WARN per dropped spec, naming both the
/// dropped spec and the slug that kept it. Silence would make the refusal
/// indistinguishable from a manifest that never asked for the discard.
#[test]
fn each_refused_spec_emits_one_warn_naming_both_sides() {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone, Default)]
    struct Capture {
        events: Arc<Mutex<Vec<String>>>,
    }

    struct Visitor<'a> {
        out: &'a mut String,
    }

    impl tracing::field::Visit for Visitor<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            let _ = write!(self.out, "{}={:?} ", field.name(), value);
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write;
            let _ = write!(self.out, "{}={} ", field.name(), value);
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = String::new();
            event.record(&mut Visitor { out: &mut fields });
            self.events.lock().unwrap().push(fields);
        }
    }

    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let m = manifest(&["x", "y"], &["x/a.md", "y/b.md", "z/c.md"]);
    let honoured =
        tracing::subscriber::with_default(subscriber, || refuse_aux_discards_of_active_skills(&m));

    assert_eq!(
        honoured,
        vec!["z/c.md".to_string()],
        "only the discard with no live parent survives"
    );
    let warns: Vec<String> = capture
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.contains("#1099"))
        .cloned()
        .collect();
    assert_eq!(
        warns.len(),
        2,
        "one WARN per dropped spec (2 dropped, 1 honoured), got: {warns:?}"
    );
    for (warn, (spec, slug)) in warns.iter().zip([("x/a.md", "x"), ("y/b.md", "y")]) {
        // Field values render quoted or bare depending on the tracing layer, so
        // strip the quotes before matching — the requirement is that both sides
        // are NAMED, not how they are punctuated.
        let flat = warn.replace('"', "");
        assert!(
            flat.contains(&format!("dropped_spec={spec}")),
            "the WARN must name the dropped spec {spec}: {warn}"
        );
        assert!(
            flat.contains(&format!("kept_active_slug={slug}")),
            "the WARN must name the slug that kept it ({slug}): {warn}"
        );
    }
}

/// Leg B: the repair is the net, not the fix. The summariser must be TOLD, in
/// the §10 manifest rules it reads, that an aux file of a skill it keeps is not
/// individually discardable — otherwise the refusal is silent hygiene on every
/// single compaction. Source-level, like the other prompt-spec guards: the
/// wording may drift, the requirement may not.
#[test]
fn the_manifest_spec_states_an_aux_file_of_a_kept_skill_is_not_discardable() {
    const SPEC: &str = include_str!("../../prompts/compaction.default.toml");
    assert!(
        SPEC.contains("is NOT individually discardable"),
        "the §10 manifest rules must state that an aux file of a kept skill cannot be \
         discarded on its own (#1099)"
    );
    assert!(
        SPEC.contains("discard its whole `<skill-slug>`"),
        "the rule must name the remedy — discarding the whole slug — or the summariser \
         is told what it cannot do and not what it can (#1099)"
    );
}

// ---------------------------------------------------------------------------
// The acceptance state, against the real registries.
//
// The helper returns the set the loop iterates; these apply it through the real
// `unregister_active_skill` so the END STATE the issue names is asserted, not
// just the filter's opinion. The control arm runs the unfiltered sequence and
// shows it loses the role file — without it the first assertion would pass on a
// `unregister_active_skill` that had quietly stopped doing anything.
// ---------------------------------------------------------------------------

use crate::brain::agent::service::AgentService;
use crate::brain::provider::Provider;
use crate::brain::tools::seen_skills;
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use std::sync::Arc;
use uuid::Uuid;

async fn make_service() -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();
    let context = ServiceContext::new(pool);
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    AgentService::new_for_test(provider, context).await
}

/// A session holding skill `x` ACTIVE with `y.md` consumed as its role file.
fn seed_lane(sid: Uuid) {
    seen_skills::mark_seen(sid, "x");
    seen_skills::mark_active(sid, "x");
    seen_skills::mark_aux_seen(sid, "x", "y.md");
}

/// The issue's first acceptance clause: after applying the manifest, `x` is
/// still active AND `y.md` is still in `seen_aux`. The unfiltered sequence — the
/// control arm — loses `y.md` while keeping `x` active, which is exactly the
/// invisible loss #1099 is about.
#[tokio::test]
async fn applying_the_repaired_manifest_keeps_the_role_file_and_the_router() {
    let svc = make_service().await;
    let m = manifest(&["x"], &["x/y.md"]);

    // Control: the pre-fix apply, verbatim.
    let control = Uuid::new_v4();
    seed_lane(control);
    for spec in &m.discard_skills {
        svc.unregister_active_skill(control, spec);
    }
    assert!(
        !seen_skills::aux_seen_for_session(control)
            .get("x")
            .is_some_and(|files| files.contains(&"y.md".to_string())),
        "control arm: the unfiltered apply must LOSE the role file, or this test \
         cannot distinguish the fix from a no-op"
    );

    // The fix: filter first, then apply what survives.
    let sid = Uuid::new_v4();
    seed_lane(sid);
    for spec in refuse_aux_discards_of_active_skills(&m) {
        svc.unregister_active_skill(sid, &spec);
    }
    assert!(
        seen_skills::active_for_session(sid).contains("x"),
        "the router must stay ACTIVE — it is what the manifest asked to keep"
    );
    assert!(
        seen_skills::aux_seen_for_session(sid)
            .get("x")
            .is_some_and(|files| files.contains(&"y.md".to_string())),
        "the procedure must survive the compaction: #1099 is the loss of exactly this file"
    );
}

/// The issue's second acceptance clause: a whole-slug discard still drops the
/// skill AND its aux files, so a session can unload a finished job's skill.
#[tokio::test]
async fn a_whole_slug_discard_still_unloads_the_skill_and_its_role_file() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();
    seed_lane(sid);

    let m = manifest(&[], &["x"]);
    for spec in refuse_aux_discards_of_active_skills(&m) {
        svc.unregister_active_skill(sid, &spec);
    }

    assert!(
        !seen_skills::active_for_session(sid).contains("x"),
        "the only unload surface must still work"
    );
    assert!(
        !seen_skills::aux_seen_for_session(sid).contains_key("x"),
        "a whole-skill discard must take the aux files with it"
    );
}
