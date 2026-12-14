//! #1106 — the retained-set budget, enforced at the compaction and nowhere
//! else.
//!
//! The ACTIVE set IS the system prompt: `tool_loop` renders it into
//! `context.system_brain` on every turn. A mid-session change therefore moves
//! the prompt and misses the provider's prefix cache for the whole
//! conversation, so the set is FROZEN between compactions and the budget is
//! enforced only at the compaction — the one instant the prompt is rewritten
//! anyway.
//!
//! These drive the real `AgentService` against synthetic skills, because the
//! two things under test are the TRIGGER (every compaction, no streak gate) and
//! the ORDER (auxiliary documents before whole skills). `shed_order` itself is
//! pure; the application is not.

use crate::brain::agent::service::AgentService;
use crate::brain::provider::Provider;
use crate::brain::skills::{
    AuxiliaryFile, RETAINED_SET_BUDGET_RATIO, Skill, SkillSource, retained_set_budget_tokens,
    retained_set_tokens,
};
use crate::brain::tools::seen_skills;
use crate::db::Database;
use crate::services::ServiceContext;
use crate::tests::agent_service_mocks::MockProvider;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

/// Helper: create an in-memory AgentService for testing.
async fn make_service() -> AgentService {
    let db = Database::connect_in_memory().await.unwrap();
    db.run_migrations().await.unwrap();
    let pool = db.pool().clone();
    let context = ServiceContext::new(pool);
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    AgentService::new_for_test(provider, context).await
}

/// A run of short words — a body whose token count grows with the argument, so
/// a test can SIZE the retained set instead of guessing at it.
fn filler(words: usize) -> String {
    "lorem ipsum dolor sit amet ".repeat(words)
}

/// A synthetic skill: `body_words` of filler, plus auxiliary documents of
/// `aux` filler each.
fn skill(name: &str, body_words: usize, aux: &[(&str, usize)]) -> Skill {
    let raw = format!(
        "---\nname: {name}\ndescription: synthetic test skill {name}\n---\n\n{}\n",
        filler(body_words)
    );
    let mut parsed =
        Skill::parse(name, &raw, SkillSource::Builtin).expect("synthetic skill parses");
    parsed.auxiliary_files = aux
        .iter()
        .map(|(file, words)| AuxiliaryFile {
            name: (*file).to_string(),
            body: filler(*words),
        })
        .collect();
    parsed
}

/// The window size whose retained-set BUDGET lands strictly between `without`
/// and `with_aux` tokens — so the auxiliary document alone is what pushes the
/// set over, and dropping it is enough to come back inside.
///
/// Derived from the measured numbers rather than written down: a hard-coded
/// window would silently stop testing anything the day a body changes size.
fn window_with_budget_between(without: usize, with_aux: usize) -> (usize, usize) {
    let budget = (without + with_aux) / 2;
    let max_tokens = (budget as f64 / RETAINED_SET_BUDGET_RATIO).ceil() as usize;
    let enforced = retained_set_budget_tokens(max_tokens);
    assert!(
        enforced > without && enforced < with_aux,
        "test setup: the enforced budget ({enforced}) must sit strictly between the set \
         without its auxiliary document ({without}) and with it ({with_aux}), or this \
         test cannot distinguish the aux drop from a whole-skill drop"
    );
    (max_tokens, enforced)
}

/// **The criterion.** ONE compaction over a set that only its auxiliary
/// document pushes over budget: the shed drops that document and nothing else.
/// No streak is set up — enforcement is unconditional, because a compaction is
/// the one instant the prompt is rewritten anyway.
#[tokio::test]
async fn one_compaction_sheds_the_aux_document_before_any_whole_skill() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();

    // `alpha` carries a consumed auxiliary document — the expensive entry.
    // `beta` is a plain skill, there to prove a shed that only needs the aux
    // document does not touch anything else.
    let skills = vec![
        skill("alpha", 20, &[("procedure.md", 600)]),
        skill("beta", 20, &[]),
    ];
    svc.register_active_skill(sid, "alpha");
    svc.register_active_skill(sid, "beta");
    seen_skills::mark_aux_seen(sid, "alpha", "procedure.md");

    let active: HashSet<String> = svc.active_skills_for_session(sid);
    let aux = seen_skills::aux_seen_for_session(sid);
    let with_aux = retained_set_tokens(&active, &skills, &aux);
    let without_aux = retained_set_tokens(&active, &skills, &HashMap::new());
    let (max_tokens, budget) = window_with_budget_between(without_aux, with_aux);

    let enforcement = svc.shed_retained_set_detailed(sid, max_tokens, &skills);

    assert_eq!(
        enforcement.shed,
        vec!["alpha/procedure.md".to_string()],
        "the auxiliary document is the cheapest thing to lose and must go first"
    );
    assert_eq!(
        enforcement.budget, budget,
        "the receipt must name the budget the set was measured against"
    );
    assert!(
        enforcement.measured_before > budget,
        "the receipt must report the PRE-shed measurement, or it cannot explain the drop: \
         measured {} vs budget {}",
        enforcement.measured_before,
        budget
    );
    assert!(
        svc.active_skills_for_session(sid).contains("alpha"),
        "the skill that owns the shed auxiliary document stays active"
    );
    assert!(
        svc.active_skills_for_session(sid).contains("beta"),
        "an untouched skill must not be collateral damage"
    );
    assert!(
        !seen_skills::aux_seen_for_session(sid).contains_key("alpha"),
        "the shed must be APPLIED, not merely reported: the dropped document must \
         stop being re-injected on the next turn"
    );

    // And the set really is back inside the budget it was shed against — the
    // shed's own stopping condition, checked against the measured total.
    let after = retained_set_tokens(
        &svc.active_skills_for_session(sid),
        &skills,
        &seen_skills::aux_seen_for_session(sid),
    );
    assert!(
        after <= budget,
        "the shed must bring the set inside the budget it enforced: {after} > {budget}"
    );
}

/// A set already inside budget is left alone — with no streak bookkeeping at
/// all, which is the whole point of #1106: the check no longer waits for a run
/// of bad compactions, so it must be exactly as harmless on a healthy one.
#[tokio::test]
async fn an_in_budget_set_is_untouched_by_the_unconditional_check() {
    let svc = make_service().await;
    let skills = vec![skill("alpha", 20, &[("procedure.md", 600)])];

    let comfortable_window = 200_000;
    let sid_roomy = Uuid::new_v4();
    svc.register_active_skill(sid_roomy, "alpha");
    seen_skills::mark_aux_seen(sid_roomy, "alpha", "procedure.md");

    let active: HashSet<String> = svc.active_skills_for_session(sid_roomy);
    let aux = seen_skills::aux_seen_for_session(sid_roomy);
    let retained = retained_set_tokens(&active, &skills, &aux);
    let budget = retained_set_budget_tokens(comfortable_window);
    assert!(
        retained < budget,
        "test setup: the retained set ({retained}) must sit inside this window's budget \
         ({budget}), or the case under test is not the case being exercised"
    );

    let enforcement = svc.shed_retained_set_detailed(sid_roomy, comfortable_window, &skills);

    assert!(
        enforcement.shed.is_empty(),
        "a set already inside the budget must be left alone"
    );
    assert_eq!(
        enforcement.measured_before, retained,
        "the receipt reports the measurement even when nothing was dropped"
    );
    assert_eq!(
        svc.active_skills_for_session(sid_roomy),
        active,
        "no entry may be dropped when the set is inside budget"
    );
    assert!(
        seen_skills::aux_seen_for_session(sid_roomy).contains_key("alpha"),
        "the auxiliary document must survive an in-budget check"
    );

    // A session holding nothing active has nothing to shed, whatever the
    // window — the empty case must not panic or invent a measurement.
    let sid_empty = Uuid::new_v4();
    let empty = svc.shed_retained_set_detailed(sid_empty, 1_000, &skills);
    assert!(empty.shed.is_empty(), "an empty set has nothing to shed");
    assert_eq!(empty.measured_before, 0, "an empty set measures zero");
    assert!(
        svc.active_skills_for_session(sid_empty).is_empty(),
        "the empty session must still be empty"
    );
}

/// A single skill larger than the whole budget stays ACTIVE.
///
/// `shed_order` never returns its last remaining entry: unregistering the
/// lane's only procedure is precisely the #1099 failure — the router stays and
/// the route is gone, and nothing looks wrong afterwards. The set is left over
/// budget, and the receipt says so by reporting a measurement above the budget
/// with nothing dropped.
#[tokio::test]
async fn a_lone_oversized_skill_stays_active() {
    let svc = make_service().await;
    let sid = Uuid::new_v4();
    let skills = vec![skill("huge", 5_000, &[])];
    svc.register_active_skill(sid, "huge");

    // A window so small that the single body alone blows the budget.
    let tiny_window = 100;
    let budget = retained_set_budget_tokens(tiny_window);
    let measured = retained_set_tokens(
        &svc.active_skills_for_session(sid),
        &skills,
        &HashMap::new(),
    );
    assert!(
        measured > budget,
        "test setup: the lone skill ({measured}) must exceed the budget ({budget})"
    );

    let enforcement = svc.shed_retained_set_detailed(sid, tiny_window, &skills);

    assert!(
        enforcement.shed.is_empty(),
        "the last remaining entry is never shed, got: {:?}",
        enforcement.shed
    );
    assert!(
        svc.active_skills_for_session(sid).contains("huge"),
        "the lane's only procedure must survive, over budget or not"
    );
}

// ─── #1106 · the frozen set ─────────────────────────────────────────────────

/// The render is a PURE FUNCTION of the ACTIVE set.
///
/// This is the property the whole design exists to buy: between compactions
/// the system prompt is byte-identical turn to turn, so the provider's prefix
/// cache holds. A mid-session `/slug` must therefore leave the render untouched
/// — it marks the skill SEEN (so the next compaction can promote it) and its
/// body arrives as a tool result, which is a message, not a prompt edit.
#[test]
fn a_mid_session_slash_leaves_the_render_byte_identical() {
    use crate::brain::skills::active_skill_injection;

    let sid = Uuid::new_v4();
    let skills = vec![skill("alpha", 20, &[]), skill("beta", 40, &[])];
    let active: HashSet<String> = ["alpha".to_string()].into_iter().collect();
    let aux: HashMap<String, Vec<String>> = HashMap::new();

    let first = active_skill_injection(&active, &skills, &aux, 200_000).section;

    // The agent invokes `/beta` mid-session: SEEN only, never ACTIVE.
    seen_skills::mark_seen(sid, "beta");

    // The ACTIVE set is unchanged, so the render must be byte-identical —
    // not merely equivalent, because a prefix cache compares bytes.
    let second = active_skill_injection(&active, &skills, &aux, 200_000).section;
    assert_eq!(
        first, second,
        "a mid-session SEEN mark must not move the system prompt: the ACTIVE set is \
         unchanged, so the render must be byte-identical or the prefix cache misses"
    );

    // And the SEEN mark really did land — otherwise the test proves nothing
    // about the path that is supposed to keep it out of the prompt.
    assert!(
        seen_skills::seen_for_session(sid)
            .iter()
            .any(|s| s == "beta"),
        "the slash must still record the skill as SEEN so the next compaction promotes it"
    );
    assert!(
        !active.contains("beta"),
        "SEEN is not ACTIVE: the set the render reads must be untouched"
    );
}

/// Two renders of the same frozen set are byte-identical — the cache property,
/// stated directly rather than inferred from the test above.
#[test]
fn two_renders_of_a_frozen_set_are_identical() {
    use crate::brain::skills::active_skill_injection;

    let skills = vec![
        skill("alpha", 20, &[("procedure.md", 30)]),
        skill("beta", 40, &[]),
    ];
    let active: HashSet<String> = ["alpha".to_string(), "beta".to_string()]
        .into_iter()
        .collect();
    let mut aux: HashMap<String, Vec<String>> = HashMap::new();
    aux.insert("alpha".to_string(), vec!["procedure.md".to_string()]);

    let a = active_skill_injection(&active, &skills, &aux, 200_000).section;
    let b = active_skill_injection(&active, &skills, &aux, 200_000).section;
    assert_eq!(
        a, b,
        "the render must not depend on call order or elapsed time"
    );
    assert!(!a.is_empty(), "test setup: the set must render something");
}
