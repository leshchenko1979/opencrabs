//! #1332 — menu membership is explicit (`user-invocable`).
//!
//! The Telegram command menu is a **payload budget**, not a listing: it is
//! published through `setMyCommands`, whose body Telegram caps at roughly
//! 7.8 KB, and the builder already trims descriptions and drops tail entries
//! when the budget is exceeded. Counting every loaded skill as a menu entry
//! therefore measured the catalog rather than the menu, and the resulting
//! `CommandCatalogOverflow` alert fired on a payload that published fine.
//!
//! The frontmatter key is **Claude Code's**, including its polarity
//! (`user-invocable: false` = loads and stays available to the model, not
//! offered to the user). OpenCrabs differs only in the default: absent means
//! **not** offered, because here a menu slot costs payload bytes.
//!
//! What membership must never change: a skill outside the menu is still
//! loaded, still resolvable as a slash, and still invoked by the agent from
//! its description. These tests pin both halves.

use crate::brain::skills::{Skill, SkillSource};

/// A minimal well-formed skill whose frontmatter is `extra` (lines inserted
/// after `description:`). Every test varies only the membership key, so a
/// failure points at that key and nothing else.
fn skill_with(extra: &str) -> Skill {
    let raw = format!(
        "---\nname: probe-skill\ndescription: A probe skill for #1332\n{extra}---\n\nBody.\n"
    );
    Skill::parse("probe-skill", &raw, SkillSource::User).expect("probe skill must parse")
}

// ── Parsing: the key, its polarity, its default ─────────────────────────────

#[test]
fn an_undeclared_skill_is_not_offered_in_the_menu() {
    let skill = skill_with("");
    assert!(
        !skill.user_invocable,
        "an undeclared skill must NOT occupy a menu slot — the menu is a payload \
         budget, so silence means 'no slot' (#1332)"
    );
}

#[test]
fn user_invocable_true_opts_the_skill_into_the_menu() {
    for spelling in ["true", "yes", "1", "on", "TRUE", "\"true\""] {
        let skill = skill_with(&format!("user-invocable: {spelling}\n"));
        assert!(
            skill.user_invocable,
            "`user-invocable: {spelling}` must opt the skill in"
        );
    }
}

#[test]
fn user_invocable_false_and_garbage_do_not_opt_in() {
    for spelling in ["false", "no", "0", "off", "FALSE", "\"false\"", "maybe"] {
        let skill = skill_with(&format!("user-invocable: {spelling}\n"));
        assert!(
            !skill.user_invocable,
            "`user-invocable: {spelling}` must not opt the skill in"
        );
    }
}

#[test]
fn the_underscore_spelling_is_accepted_too() {
    let skill = skill_with("user_invocable: true\n");
    assert!(
        skill.user_invocable,
        "frontmatter authors write both spellings; `user_invocable` must parse"
    );
}

#[test]
fn the_key_coexists_with_globs_and_review_gate() {
    let skill = skill_with("user-invocable: true\nglobs:\n  - \"**/src/**\"\nreview_gate: true\n");
    assert!(skill.user_invocable, "menu membership must parse");
    assert_eq!(skill.globs, vec!["**/src/**".to_string()]);
    assert!(skill.review_gate);
}

// ── Membership changes the menu only ───────────────────────────────────────

#[test]
fn a_skill_outside_the_menu_still_keeps_its_body_and_description() {
    let skill = skill_with("");
    assert_eq!(skill.description, "A probe skill for #1332");
    assert_eq!(skill.body, "Body.");
    assert!(
        skill.answers_to("probe-skill"),
        "an undeclared skill must stay resolvable as a slash — absence from the \
         menu is absence from the menu ONLY (#1332 acceptance)"
    );
}

// ── The catalog alert counts the menu, not the catalog ─────────────────────

/// The regression the issue asks for: a profile carrying more skills than the
/// menu limit, but few enough **menu members**, must produce no overflow
/// alert.
///
/// This drives `audit_config_problems` against a throwaway profile whose
/// `skills/` holds `MANY` skills, of which `OPTED_IN` carry
/// `user-invocable: true`. The chat-command and `commands.toml` counts are read
/// from the same sources the alert uses, so the assertion is about the skills
/// term alone.
#[cfg(feature = "telegram")]
#[tokio::test]
async fn a_profile_with_many_skills_but_few_menu_members_raises_no_alert() {
    use crate::channels::telegram::agent::builtin_commands;
    use crate::channels::telegram::config_alerts::{ConfigProblemKind, audit_config_problems};
    use crate::config::Config;
    use crate::config::profile::{home_for_profile, with_profile_home_async};

    const MANY: usize = 120;
    const OPTED_IN: usize = 3;

    let profile = format!("test-1332-menu-{}", uuid::Uuid::new_v4());

    let problems = with_profile_home_async(Some(&profile), async {
        let skills_dir = crate::brain::skills::user_skills_dir();
        for i in 0..MANY {
            let dir = skills_dir.join(format!("probe-{i:03}"));
            std::fs::create_dir_all(&dir).expect("create skill dir");
            let opt_in = if i < OPTED_IN {
                "user-invocable: true\n"
            } else {
                ""
            };
            let raw = format!(
                "---\nname: probe-{i:03}\ndescription: Probe skill {i}\n{opt_in}---\n\nBody {i}.\n"
            );
            std::fs::write(dir.join("SKILL.md"), raw).expect("write SKILL.md");
        }

        let mut config = Config::default();
        config.channels.telegram.enabled = true;

        // Sanity: the fixture must actually load, or the test proves nothing.
        let loaded = crate::brain::skills::load_all_skills()
            .into_iter()
            .filter(|s| s.name.starts_with("probe-"))
            .count();
        assert_eq!(
            loaded, MANY,
            "fixture must load all {MANY} probe skills — a smaller number would \
             make the overflow assertion vacuous"
        );

        let menu = crate::brain::skills::menu_skills()
            .into_iter()
            .filter(|s| s.name.starts_with("probe-"))
            .count();
        assert_eq!(
            menu, OPTED_IN,
            "only the {OPTED_IN} opted-in skills may reach the menu"
        );

        // The catalog count DOES exceed Telegram's 100-command limit — that is
        // the whole point: it is not the menu, so it must not alert.
        let total_catalog = builtin_commands().len() + MANY;
        assert!(
            total_catalog > 100,
            "fixture must exceed 100 loaded commands (got {total_catalog}) so the \
             'counts the catalog, not the menu' defect is actually exercised"
        );

        audit_config_problems(&config, "", None)
    })
    .await;

    let _ = std::fs::remove_dir_all(home_for_profile(Some(&profile)));

    let overflow: Vec<_> = problems
        .iter()
        .filter(|p| matches!(p.kind, ConfigProblemKind::CommandCatalogOverflow { .. }))
        .collect();
    assert!(
        overflow.is_empty(),
        "no CommandCatalogOverflow may fire when only {OPTED_IN} of {MANY} skills \
         opt into the menu, even though the catalog holds {MANY}+ loaded skills (#1332): {overflow:?}"
    );
}
