//! Regression tests for #1254 — the auxiliary skill re-injection had no
//! per-file and no aggregate bound.
//!
//! **The defect.** `read_file` on any file inside a skill directory permanently
//! registers that file for full-body re-injection into the system prompt, on
//! every turn, forever. Measured on session `40427d4f`: the injected section
//! went 31,110 → 520,217 chars (16.72×) in ONE turn, and the section measured
//! 133,866 tokens — 66.93 % of a 200,000-token window, against a 30,000-token
//! retained-set budget. `skill_size_warning` appended a warning string; it
//! never shortened anything.
//!
//! **The contract these tests pin.** The RENDER is bounded, not the
//! registration (rendering is a pure function of the set, so a cap costs no
//! prefix-cache miss):
//!
//! 1. per file — an auxiliary body contributes at most [`AUX_BODY_MAX_TOKENS`]
//!    tokens, cut on a line boundary, with an explicit elision marker naming
//!    the file, the retained range and the total;
//! 2. aggregate — the whole auxiliary block spends only what the retained-set
//!    budget has left after the whole-skill bodies, and once that is gone the
//!    remaining files render as a one-line index entry rather than vanishing;
//! 3. order — the render depends on the SET, not on the `HashMap` iteration
//!    order or on the order `mark_aux_seen` recorded.
//!
//! **What is deliberately NOT bounded.** The measurement the shed order reads
//! (`retained_set_tokens`) still sees the registered set's true cost — a
//! measurement that applied the cap would report "inside budget" while the set
//! was still over it. `the_registered_set_measurement_stays_unbounded` is the
//! inversion guard for that.

use crate::brain::skills::{
    AUX_BODY_MAX_TOKENS, AuxiliaryFile, Skill, SkillSource, active_skill_injection_with_budget,
    retained_set_tokens,
};
use crate::brain::tokenizer::count_tokens;
use std::collections::{HashMap, HashSet};

/// A body of `n` lines, each carrying its own index so an assertion can name
/// the exact line it expects to survive (or to be cut).
fn lines_of(n: usize) -> String {
    (1..=n)
        .map(|i| format!("aux line {i}: lorem ipsum dolor sit amet consectetur"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn skill(name: &str, aux: &[(&str, &str)]) -> Skill {
    let raw = format!(
        "---\nname: {name}\ndescription: bound test skill {name}\n---\n\nSKILL-BODY-{name}\n"
    );
    let mut parsed =
        Skill::parse(name, &raw, SkillSource::Builtin).expect("synthetic skill parses");
    parsed.auxiliary_files = aux
        .iter()
        .map(|(file, body)| AuxiliaryFile {
            name: (*file).to_string(),
            body: (*body).to_string(),
        })
        .collect();
    parsed
}

fn active(name: &str) -> HashSet<String> {
    [name.to_string()].into_iter().collect()
}

fn seen(name: &str, files: &[&str]) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    map.insert(
        name.to_string(),
        files.iter().map(|f| (*f).to_string()).collect(),
    );
    map
}

/// The tokens of the section with NO auxiliary file rendered — the share the
/// whole-skill bodies take out of the envelope, measured rather than guessed.
fn skill_only_tokens(skills: &[Skill], name: &str) -> usize {
    let empty = HashMap::new();
    let injection = active_skill_injection_with_budget(&active(name), skills, &empty, usize::MAX);
    count_tokens(&injection.section)
}

/// **The per-file cap.** A body far larger than [`AUX_BODY_MAX_TOKENS`] is cut
/// on a line boundary and says so; the tail is absent.
#[test]
fn an_oversized_auxiliary_body_is_cut_at_the_per_file_cap() {
    let body = lines_of(4_000); // far past the 4 000-token cap
    let skills = vec![skill("alpha", &[("big.md", &body)])];
    // An EXPLICIT budget, so the assertion measures the cap and not whatever
    // `[agent] injection_budget_ratio` this host happens to carry.
    let injection = active_skill_injection_with_budget(
        &active("alpha"),
        &skills,
        &seen("alpha", &["big.md"]),
        200_000,
    );
    let section = injection.section;

    assert!(
        section.contains("--- Active Auxiliary: big.md ---"),
        "the file must still be named, got: {section:?}"
    );
    assert!(
        section.contains("auxiliary elided: big.md"),
        "a truncated body must carry an explicit elision marker, got: {section:?}"
    );
    assert!(
        section.contains("retained lines 1-"),
        "the marker must name the retained range, got: {section:?}"
    );
    assert!(
        !section.contains("aux line 4000:"),
        "the tail past the cap must not be rendered"
    );
    assert!(
        section.contains("aux line 1:"),
        "the head of the body must be kept — the cap truncates, it does not drop"
    );

    // The cap is a MEASURED bound: the auxiliary body's contribution, header
    // and marker included, stays inside the per-file ceiling plus the fixed
    // entry furniture (header, elision marker, size warning).
    let aux_only = section
        .split("--- Active Auxiliary: big.md ---")
        .nth(1)
        .expect("the auxiliary entry is in the section");
    let body_tokens = count_tokens(aux_only);
    assert!(
        body_tokens <= AUX_BODY_MAX_TOKENS + 1_000,
        "the per-file cap must actually bound the entry: {body_tokens} tokens against a \
         {AUX_BODY_MAX_TOKENS}-token cap"
    );
}

/// A body that fits is rendered whole — the cap must not touch the normal case.
#[test]
fn a_body_within_the_cap_is_rendered_whole() {
    let body = lines_of(20);
    let skills = vec![skill("alpha", &[("small.md", &body)])];
    let section = active_skill_injection_with_budget(
        &active("alpha"),
        &skills,
        &seen("alpha", &["small.md"]),
        200_000,
    )
    .section;

    assert!(
        !section.contains("auxiliary elided"),
        "a body inside the cap must not be marked as truncated, got: {section:?}"
    );
    assert!(
        section.contains("aux line 20:"),
        "every line of an in-cap body must be present, got: {section:?}"
    );
}

/// **The aggregate cap.** Several in-cap files can still overrun the envelope:
/// the whole auxiliary block spends only what the retained-set budget has left.
#[test]
fn the_aggregate_auxiliary_block_stays_inside_the_retained_set_budget() {
    let big = lines_of(1_500);
    let skills = vec![skill(
        "alpha",
        &[("a.md", &big), ("b.md", &big), ("c.md", &big)],
    )];
    let base = skill_only_tokens(&skills, "alpha");
    // Room for roughly two capped files, not three.
    let budget = base + AUX_BODY_MAX_TOKENS * 2;
    let section = active_skill_injection_with_budget(
        &active("alpha"),
        &skills,
        &seen("alpha", &["a.md", "b.md", "c.md"]),
        budget,
    )
    .section;

    let rendered = count_tokens(&section);
    assert!(
        rendered <= budget,
        "the rendered section ({rendered} tokens) must stay inside the budget it was \
         rendered against ({budget} tokens)"
    );

    // Never silence: a file that could not be paid for is NAMED.
    for file in ["a.md", "b.md", "c.md"] {
        assert!(
            section.contains(&format!("Active Auxiliary: {file}"))
                || section.contains(&format!("Active Auxiliary (elided): {file}")),
            "{file} must appear in the section either as a body or as an index entry"
        );
    }
    assert!(
        section.contains("auxiliary elided"),
        "at least one file must be truncated or elided rather than rendered whole — the \
         budget must bind: {section:?}"
    );
}

/// An exhausted budget indexes EVERY file: the section is the skill body plus
/// one line per auxiliary file, and no auxiliary body text at all.
#[test]
fn an_exhausted_budget_names_every_file_instead_of_vanishing() {
    let big = lines_of(1_500);
    let skills = vec![skill("alpha", &[("a.md", &big), ("b.md", &big)])];
    // Exactly the skill-body share: nothing is left for the auxiliary block.
    let budget = skill_only_tokens(&skills, "alpha");
    let section = active_skill_injection_with_budget(
        &active("alpha"),
        &skills,
        &seen("alpha", &["a.md", "b.md"]),
        budget,
    )
    .section;

    assert!(
        section.contains("SKILL-BODY-alpha"),
        "the whole-skill body is charged first and must survive"
    );
    for file in ["a.md", "b.md"] {
        assert!(
            section.contains(&format!("Active Auxiliary (elided): {file}")),
            "{file} must be indexed when the budget is spent, got: {section:?}"
        );
    }
    assert!(
        !section.contains("aux line 1:"),
        "no auxiliary body text may be rendered once the budget is spent"
    );
}

/// **Order independence.** The outcome is a function of the SET: reversing the
/// recorded auxiliary list must not change a single byte, or the last token in
/// the budget would be handed out by `HashMap` iteration order.
#[test]
fn the_render_does_not_depend_on_the_recorded_order() {
    let big = lines_of(1_500);
    let skills = vec![skill(
        "alpha",
        &[("a.md", &big), ("b.md", &big), ("c.md", &big)],
    )];
    let budget = skill_only_tokens(&skills, "alpha") + AUX_BODY_MAX_TOKENS * 2;

    let forward = active_skill_injection_with_budget(
        &active("alpha"),
        &skills,
        &seen("alpha", &["a.md", "b.md", "c.md"]),
        budget,
    )
    .section;
    let reversed = active_skill_injection_with_budget(
        &active("alpha"),
        &skills,
        &seen("alpha", &["c.md", "b.md", "a.md"]),
        budget,
    )
    .section;

    assert_eq!(
        forward, reversed,
        "the render must be a pure function of the set, not of the order it was recorded in"
    );
}

/// **The inversion guard.** The measurement the shed order reads must see the
/// registered set's TRUE cost: a measurement that applied the render cap would
/// report "inside budget" while the set was still over it, and the shed would
/// stop while the section kept growing.
#[test]
fn the_registered_set_measurement_stays_unbounded() {
    let big = lines_of(4_000);
    let skills = vec![skill("alpha", &[("big.md", &big)])];
    let aux = seen("alpha", &["big.md"]);

    let with_aux = retained_set_tokens(&active("alpha"), &skills, &aux);
    let without_aux = retained_set_tokens(&active("alpha"), &skills, &HashMap::new());

    assert!(
        with_aux > without_aux,
        "an auxiliary file must still cost something to the measurement"
    );

    // And it is strictly larger than the capped render it accompanies — the
    // two numbers answer two different questions, and a measurement that had
    // picked up the cap would have to equal it.
    let capped = count_tokens(
        &active_skill_injection_with_budget(&active("alpha"), &skills, &aux, 200_000).section,
    );
    assert!(
        with_aux > capped,
        "the registered-set measurement ({with_aux}) must exceed the capped render \
         ({capped}) or the cap would hide the set from the shed order"
    );

    // The gap is the whole point: the measurement charges the registered body
    // (4 000 lines here), the render only the capped prefix of it.
    let body_tokens = count_tokens(&big);
    assert!(
        body_tokens > AUX_BODY_MAX_TOKENS * 2,
        "test setup: the fixture body ({body_tokens} tokens) must be far past the per-file \
         cap ({AUX_BODY_MAX_TOKENS}) or the two numbers cannot be told apart"
    );
    assert!(
        with_aux > AUX_BODY_MAX_TOKENS,
        "the measurement must charge more than one capped body: {with_aux} tokens"
    );
}
