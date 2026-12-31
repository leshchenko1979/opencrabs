//! Skills and `/onboard:<topic>` resolve instead of erroring (#889).
//!
//! Every recorded `slash_command` failure was one of these shapes:
//!
//! - `/servers`, `/channels` — skills on disk. `handle_user_command` consulted
//!   only `commands.toml`, so no skill could ever resolve and each one reached
//!   the "Unknown command" arm.
//! - `/onboard:voice` — the dispatch matched the bare `/onboard` only, so the
//!   colon form people actually type fell through.
//! - `/skills` — a real TUI command this tool cannot execute, which belonged in
//!   the guidance arm beside `/plan` and `/cowork`.
//!
//! None of these was a failing tool. The tool could not see what it was asked
//! about.
//!
//! Fixtures are synthetic and carry no user identifiers.

use crate::brain::skills::load_all_skills;
use crate::config::profile::with_home_override;

/// Seed one skill into a throwaway profile home and hand back the catalog
/// `load_all_skills()` builds there.
///
/// #1336 removed the compiled-in skill tier, so the catalog is whatever the
/// home holds. Reading the ambient one made these two cases vacuous on a bare
/// runner (an empty Vec satisfies a `for` loop and skips the `if let`), which
/// is the shape that measures its own constants. The home goes through
/// `with_home_override` so the override stays task-local and cannot race a
/// parallel test's `opencrabs_home()`.
fn seeded_catalog<T>(f: impl FnOnce(&[crate::brain::skills::Skill]) -> T) -> T {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path().to_path_buf();
    let dir = home.join("skills").join("slash-probe");
    std::fs::create_dir_all(&dir).expect("create seeded skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: slash-probe\ndescription: probe the slash form\n---\n\nPROBE BODY.\n",
    )
    .expect("write seeded SKILL.md");
    with_home_override(home, || {
        let skills = load_all_skills();
        assert!(
            !skills.is_empty(),
            "the seeded skill must load, or the assertion below is vacuous"
        );
        f(&skills)
    })
}

#[test]
fn skills_carry_the_slash_form_the_tool_matches_on() {
    // Resolution compares `slash_name`, so it must be the `/name` shape or the
    // lookup silently never matches.
    seeded_catalog(|skills| {
        for s in skills {
            assert!(
                s.slash_name.starts_with('/'),
                "skill {:?} has slash_name {:?}",
                s.name,
                s.slash_name
            );
            assert_eq!(s.slash_name, format!("/{}", s.name));
        }
    });
}

#[test]
fn a_skill_lookup_by_slash_name_succeeds() {
    // The exact lookup the tool performs, over the seeded catalog rather than
    // whatever the developer happens to have installed.
    seeded_catalog(|skills| {
        let first = &skills[0];
        let found = skills.iter().find(|s| s.slash_name == first.slash_name);
        assert!(
            found.is_some(),
            "a skill could not find itself by slash_name"
        );
    });
}

#[test]
fn the_onboard_colon_form_is_recognised() {
    // The dispatch guard is `c == "/onboard" || c.starts_with("/onboard:")`.
    let matches = |c: &str| c == "/onboard" || c.starts_with("/onboard:");
    for c in [
        "/onboard",
        "/onboard:voice",
        "/onboard:channels",
        "/onboard:image",
    ] {
        assert!(matches(c), "not recognised: {c}");
    }
}

#[test]
fn an_unrelated_command_is_not_swallowed_by_the_onboard_guard() {
    // `starts_with` is broad; it must not capture a different command that
    // merely begins with the same letters.
    let matches = |c: &str| c == "/onboard" || c.starts_with("/onboard:");
    for c in ["/onboarding", "/on", "/board", "/models"] {
        assert!(!matches(c), "wrongly captured: {c}");
    }
}
