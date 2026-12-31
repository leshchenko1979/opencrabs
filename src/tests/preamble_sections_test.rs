//! Guard for the preamble's named-section split and its shrink (#1241, 9a + 9b).
//!
//! **9a** split one 37,505-byte literal into named sections with byte identity
//! promised and proven. **9b** then deliberately changed those bytes, removing
//! 6,697 B (17.9%) of duplication. So this file pins TWO states and the
//! TRANSITION between them, and a test that only re-derived today's bytes would
//! prove nothing:
//!
//! 1. `PRE_SHRINK_SECTION_SHA256` / `PRE_SHRINK_WHOLE_*` are literals captured
//!    from `bfaed18f2`, the commit BEFORE the shrink. They are never regenerated
//!    from the code they guard — a regenerated guard guards nothing.
//! 2. The shipped bytes are pinned by PARTS — a frozen row per untouched
//!    section, a `DECLARED_EDITS` row per deliberate change — so a later
//!    refactor cannot drift the preamble silently, and a deliberate one must
//!    say so. There is no aggregate literal to regenerate (#1246).
//! 3. `SHRUNK_SECTIONS` / `REMOVED_SECTIONS` name exactly what 9b was allowed to
//!    touch. Every other section must still hash to its pre-shrink value, every
//!    rewritten one must DIFFER from it, and every removed one must be gone.
//!    That last half is what makes this a measurement rather than a tautology:
//!    if a shrink silently reverted, the "must differ" assertion fires.
//!
//! When the next deliberate change lands, it moves these literals forward in the
//! same commit that moves the text.

use sha2::{Digest, Sha256};

use crate::brain::prompt_builder::{PreambleSection, brain_preamble, preamble_sections};

/// sha256 of the whole preamble at `bfaed18f2`, before the 9b shrink.
const PRE_SHRINK_WHOLE_SHA256: &str =
    "c91bd45f2c643341bd0b27a8bc96b0faa8c485f06926e4a1b15a0f92b0599d40";

/// Byte length of the whole preamble at `bfaed18f2`.
const PRE_SHRINK_WHOLE_BYTES: usize = 37_505;

/// Sections 9b rewrote in place. Each must hash DIFFERENTLY from its pre-shrink
/// value, which is how the test knows the shrink actually happened.
const SHRUNK_SECTIONS: &[&str] = &[
    "plan_mode_two_tracks",
    "track_selection_table",
    "when_to_use_plan_tool",
    "structured_output_is_a_file",
    "plan_operations",
];

/// Sections 9b deleted outright — absorbed into a survivor or relocated to
/// `PROMPT-PLAYBOOKS.md`. None may reappear.
const REMOVED_SECTIONS: &[&str] = &[
    "tool_catalog",
    "vision_fallback",
    "voice_audio",
    "finishing_a_turn",
    "motion_graphics",
    "rsi_tools",
    "rsi_tracking",
    "rsi_cadence",
];

/// Sections 9b ADDED — the one-line index that keeps the relocated playbooks
/// reachable from the always-loaded surface.
///
/// `narrow_trigger_playbooks` was added by 9b and removed by #1251, so it stays
/// here as the historical record of what 9b did while the "must be present"
/// loop skips it (see [`OWNER_REMOVED_SECTIONS`]).
const ADDED_SECTIONS: &[&str] = &["narrow_trigger_playbooks"];

/// Sections the owner ordered removed on 2026-12-14: the first batch (#1251)
/// and the second batch (#1256). They leave the live preamble, so the count
/// model subtracts them as well, and the pre-shrink sweep skips their frozen
/// rows — but `PRE_SHRINK_SECTION_SHA256` keeps every row, because it is a
/// record of what `bfaed18f2` contained, not a description of today.
const OWNER_REMOVED_SECTIONS: &[&str] = &[
    "proactive_tools",
    "finish_with_words",
    "explore_codebase",
    "make_changes",
    "browser_automation",
    "narrow_trigger_playbooks",
    "web_github_browser_routing",
    "deployments",
    "deployments_shared_instance",
    "editing_config",
    "tests_never_write_live_config",
    "runtime_commands_config",
    "updates",
    "owner_only_commands",
    // #1259: the rest of the plan-tool cluster. The track table and the
    // when-to-use trigger merged INTO `plan_mode_two_tracks`, and the
    // operation list was dropped because the plan tool's own `operation` enum
    // description already names all ten operations and their preconditions.
    "track_selection_table",
    "when_to_use_plan_tool",
    "plan_operations",
];

/// Sections changed AFTER the shrink, by a later fix. Each carries the hash it
/// was moved to, and is excluded from the "untouched since pre-shrink" sweep —
/// without this, a deliberate fix reads as drift and the sweep has to be
/// weakened globally instead of scoped to the one section that moved.
const POST_FIX_SECTION_SHA256: &[(&str, &str)] = &[
    // #1241: the "don't fake execution" bullets merged (four statements of one
    // rule → one), keeping every load-bearing phrase.
    (
        "tool_call_protocol",
        "ea27a6fbc1cea0bdb5090ff05cc8c929d3de2c17382a70ef3f0ea27d2dd08d91",
    ),
    // #1243: five literal `\n` replaced with real newlines, then #1241 merged
    // the two "tool_search before you start" items into one. #1297: the
    // SELF-AWARENESS bullet no longer cites the removed Built-in features line.
    // The TOOL LIFECYCLE skill clause (step 2) is gone: the commands/skills
    // index header states the same directive next to the descriptions it
    // governs, so the preamble no longer restates it.
    (
        "self_awareness",
        "58f7e70a12faa27f8ea469fde5011a58bd36819b3fe6aba91af50a35ae3c3db8",
    ),
    (
        "project_directives",
        "be8b1b64afa7545df0fa3bf6bccd5531ac6feeefb5c31a6991309d4254dcd3ad",
    ),
    (
        "brain_file_ownership",
        "cfc309d15420e99da134d1aade34a79b371be46d436a3f2788b2550f29092ee8",
    ),
    // step 10 (#1: checklist track also waits for Approve; #6: signal not keyword; #8: questions scoped): declared in `DECLARED_EDITS` (preamble_parse_test.rs) and
    // pinned here so the pre-shrink sweep excludes them while they stay guarded.
    (
        "clarify_before_build",
        "87a78a849f1e22bd10853f2eece366370607cfaa25cb5ab5229cfa959ae4a410",
    ),
    // #1256 dedupe: the single home for the shared background/no-polling rails
    // (incl. sub-agents). Declared in `DECLARED_EDITS` (preamble_parse_test.rs)
    // with the same hash and pinned here so the pre-shrink sweep excludes it
    // while it stays guarded.
    (
        "long_tasks_background",
        "6a10b65f944e8a70f3414347bc57b589023d3dcb9cdd8288dd1b2fb0be5aa8ac",
    ),
    // #1259: the round-trip mechanics are `run_code`'s own description, so the
    // preamble keeps only the third-call threshold. Declared in `DECLARED_EDITS`
    // (preamble_parse_test.rs) with the same hash.
    (
        "run_code_third_call",
        "a7c56bc11f72a9fe8b51b3c662677044d6ecbd55bafd1564c7864effb2f0d8da",
    ),
    // #1265: the button-mechanics sentence ("call the tool to make them tappable…")
    // is `suggest_options`' own description; the preamble keeps the behavioural
    // half. Declared in `DECLARED_EDITS` with the same hash.
    (
        "followup_suggestions",
        "dad4d6db759ee1ae5ffbc95cc4e4d9a5b81d1b281ec24bff4c3ec3909111f8ec",
    ),
    // #1289: pre-init read-only exploration and design Editing boundaries
    // no longer conflict. Declared in `DECLARED_EDITS` with the same hash.
    (
        "plan_mode_two_tracks",
        "cfcc103e0fcb1b0046e2a0e6dc4ab76ff4453017381561f9b7f2e035bde384b5",
    ),
];

/// Per-section sha256 in preamble order, captured from `bfaed18f2`.
const PRE_SHRINK_SECTION_SHA256: &[(&str, &str)] = &[
    (
        "identity",
        "db546b96306527f702bf38a2549c2dbb4a6e2b972b906c95e91f29b5b6f92608",
    ),
    (
        "proactive_tools",
        "7022d194d5c7ab5cc82fa2aaa3bce129c53148ca5e04a1f2f7d4c8177a880792",
    ),
    (
        "tool_call_protocol",
        "9b364cff65a92548a843e1814ab558d666bd72d2b187fa1b56d498522a0a6fa4",
    ),
    (
        "finish_with_words",
        "c7f304b18720a6479d62f670a0d08046abfa86a599fcbc341fa6b3892effa258",
    ),
    (
        "explore_codebase",
        "8f880635da668d70af2cc94004c1c6f30fa6ec90161e58e18a119ecdcdf7ed2e",
    ),
    (
        "run_code_third_call",
        "0ee65b7f4c34701186ea8538d9376dbd85ce6978b36aebf7bde7780af790ca5a",
    ),
    (
        "make_changes",
        "1549fa3f7cd572fc2c845023bdd85955fe23fd797f05d4854595510a5dbc2e3a",
    ),
    (
        "same_repo_other_agents",
        "1695f2df660826e02e295b198e3bb282afe826984cdb690058664b7cf66ca13c",
    ),
    (
        "commits",
        "a1dbcb0732aedbb7fea948d04204f21a540f7d24104d6a849679eaf06e03352a",
    ),
    (
        "browser_automation",
        "ea7cf8de065a2779ea04504202f07d9da7960c71cf9d76e27b3d083104f34c85",
    ),
    (
        "tool_catalog",
        "5a85c9a6b22fd9af945d8ec8d7ed8ec95f54e7a1c4c86c662bdbeb6a198a2b12",
    ),
    (
        "plan_mode_two_tracks",
        "33063b4bfeea208c5c776fc9c6df4b132285111670a3d6cef5ada27e96f86b5c",
    ),
    (
        "track_selection_table",
        "554a225dbffa5970d9b66f8c4ce76245783ac891826c11c74380d66baa78d0e9",
    ),
    (
        "when_to_use_plan_tool",
        "85700cf384e30c178bc2bf560c62e6f2fd05e5d192d4dd31c39a5be1e69b589f",
    ),
    (
        "structured_output_is_a_file",
        "7ba58f1949648fe2186a0882f52d51562add05c30fd851228554081e0c7db199",
    ),
    (
        "plan_operations",
        "4fd8863d0b7afff25cc90a4ebcdf53004ad25dbf712cabac62767b0efb619676",
    ),
    (
        "explore_first",
        "ef4c60695930135a398d2a60f9de817ea61d71ac0f329949c1bf9ffba186c90c",
    ),
    (
        "self_awareness",
        "e5e518a6c25cef7a5175d1155c996824f0a57329df33235407e8be61f6c62a57",
    ),
    (
        "vision_fallback",
        "5d6d77fca78be83dd3ddd9cd8dfdbce921bc8eb1c62e8a8f87d1b504ad7e8d24",
    ),
    (
        "voice_audio",
        "3ee5de8d16b449394ec57591482e818db22b3b39347bf39824333885f17fdb65",
    ),
    (
        "channel_attachments",
        "3b6a237d5ce8530230cb1e9e346e6f231b214972d013ed9f790141dc86564ff9",
    ),
    (
        "provider_fallback",
        "7cac4221eff68b1ae09768cdc901f1db10cc23c81543c3f00027602a907b5658",
    ),
    (
        "runtime_commands_config",
        "a21a1f9c6c5d44c28398f9d2b2a5777a3231a19bad5878d99efa1dd1855a646e",
    ),
    (
        "clarify_before_build",
        "92bb51291b07af491f1abd66bcb4e1626bd7e046bbb9b4f07ec38f4e4ae6b05f",
    ),
    (
        "followup_suggestions",
        "691a9411110247ce3d34acd275616ad72ee8c04744511b1c46df8e20ea44e4e8",
    ),
    (
        "web_github_browser_routing",
        "a8d0ad738d6757a29ae7b3f25e9053ce680ded18f1298b9b8b61946a92388558",
    ),
    (
        "project_directives",
        "b3838153d0658a9d48667f191b16ce3391d6ff9ee6abd7c1d84c8b15cb670ea4",
    ),
    (
        "brain_file_ownership",
        "1df8805ea77b9f46d84f65dd67f462db1f39b3f3d74c803de87bb196b47dfa5e",
    ),
    (
        "finishing_a_turn",
        "b207b9e710061d0586cda8f769c82f5a0ec1ad30821ae884530a220ca05ecc61",
    ),
    (
        "editing_config",
        "dd50cd376b485a5ce93dcaca936d0674a0cb556975815d4f325888d88b38e9c5",
    ),
    (
        "tests_never_write_live_config",
        "75c49be1b3a83cdda3bdaa8c139c3cb50b6bbe31f13d33f11ece6d35095ef09a",
    ),
    (
        "motion_graphics",
        "95707a6d3445f964d68e1a5a7a60baf8c48b4120d8ed52842eda2dedc86b8b25",
    ),
    (
        "response_formatting",
        "43ed6b9fde44c7ab86a13a42232140879fe6b306bcd3b82bc1e26de22dc684fe",
    ),
    (
        "rsi_tools",
        "be191b3c031b742b379f7973c5e31e7a4188c61e95aa951c378b8731674face4",
    ),
    (
        "rsi_tracking",
        "515bc537c927971c3dcd4c3e3ee5a016849c2d2a12e2306f43865e63281fb04d",
    ),
    (
        "rsi_cadence",
        "6b2073306fe0eecd9589200f2b54a6da4918312b9d6d9a425580f66b39edc4cd",
    ),
    (
        "long_tasks_background",
        "f4fe2c3bb3c50b6a2757c0e1846baf4922f6486a80069ca74e83fded926555f2",
    ),
    (
        "large_files",
        "3cd0f7a4e9f11ee48a3f70eef25f9dcbcda794820408bfebf318fde47eecdf1a",
    ),
    (
        "updates",
        "7e7eb429640e04357a309d83dd8deb9ede04082e2998446eb5a275f052e9e604",
    ),
    (
        "owner_only_commands",
        "e11d57772a1c665bbfecc4182365a01f66b771cc140ae524fb9d0cb38da31465",
    ),
    (
        "owner_refusal",
        "c142d25d5d0c7e12b27bba9f7d85f5b5a3808cba6d033852e1fe4632a650932f",
    ),
    (
        "bot_owner_identity",
        "35becde584742c3147a00c19a034f97b4df29f4992b7bd995a713f49c47bbbe4",
    ),
    (
        "deployments",
        "16129c88ea970ba8e49ff523a9b8111dc637ee9e2c47b931f3db408bcfcf1f5d",
    ),
    (
        "deployments_shared_instance",
        "223a7322c77964d2796a7f66d96b475e967268dfb1e2cae48610a7fc29aac429",
    ),
];

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The assembly is smaller than the pre-shrink literal, and is not it.
///
/// This test used to pin the whole-blob sha256 and byte count as literals. They
/// were retired in #1246: Phase 2 changes the prose in five more steps, and an
/// aggregate literal would have had to be regenerated from the code it guards
/// at every one of them — and a regenerated guard guards nothing.
///
/// No byte stops being pinned. Each body is either in
/// `PRE_SHRINK_SECTION_SHA256` (frozen, never regenerated) or named in
/// `DECLARED_EDITS`, and
/// `sections_join_with_exactly_one_blank_line_and_no_trailing_newline` proves
/// the join, so the assembly is fully determined by parts that are each guarded
/// on their own terms. What is left here is the relationship those parts cannot
/// express: the whole shrank, and it is not a reversion to the old literal.
#[test]
fn the_assembly_shrank_and_is_not_the_pre_shrink_literal() {
    assert!(
        brain_preamble().len() < PRE_SHRINK_WHOLE_BYTES,
        "the shrink did not shrink: {} bytes now, {} before",
        brain_preamble().len(),
        PRE_SHRINK_WHOLE_BYTES
    );

    // The whole-blob transition, not just the length: if the bytes had merely
    // been reordered to hit a smaller size, this would still pass, but a
    // reversion to the pre-shrink literal cannot.
    assert_ne!(
        sha256_hex(brain_preamble().as_bytes()),
        PRE_SHRINK_WHOLE_SHA256,
        "the preamble is byte-identical to the pre-shrink literal — the shrink did not land"
    );
}

/// Every section 9b was NOT allowed to touch still hashes to its pre-shrink
/// value, in its original relative order.
#[test]
fn untouched_sections_still_match_their_pre_shrink_sha256() {
    let pre: Vec<(&str, &str)> = PRE_SHRINK_SECTION_SHA256
        .iter()
        .copied()
        .filter(|(name, _)| !SHRUNK_SECTIONS.contains(name) && !REMOVED_SECTIONS.contains(name))
        .filter(|(name, _)| !OWNER_REMOVED_SECTIONS.contains(name))
        .filter(|(name, _)| !POST_FIX_SECTION_SHA256.iter().any(|(n, _)| n == name))
        .collect();

    let live: Vec<&PreambleSection> = preamble_sections()
        .iter()
        .filter(|s| pre.iter().any(|(name, _)| *name == s.name))
        .collect();

    assert_eq!(
        live.len(),
        pre.len(),
        "{} untouched sections captured, {} present — one was dropped or renamed",
        pre.len(),
        live.len()
    );

    for i in 0..pre.len() {
        let (want_name, want_hash) = pre[i];
        let section = live[i];

        assert_eq!(
            section.name, want_name,
            "section order changed at #{i}: found {:?}, expected {want_name:?}",
            section.name
        );

        let got = sha256_hex(section.body.as_bytes());
        assert_eq!(
            got, want_hash,
            "untouched section {:?} drifted: sha256 {got}, expected {want_hash}",
            section.name
        );
    }
}

/// The transition itself: every rewritten section must differ from its
/// pre-shrink bytes, and every removed section must be gone. A shrink that
/// silently reverted would fail the first half.
#[test]
fn the_shrink_actually_changed_what_it_claims_to_have_changed() {
    let live: Vec<&str> = preamble_sections().iter().map(|s| s.name).collect();

    for name in SHRUNK_SECTIONS {
        // A section 9b rewrote and the owner later removed (#1251 / #1256 /
        // #1259) keeps its row here as the record of what 9b touched, but it is
        // no longer expected to be live — the removal list asserts its absence.
        if OWNER_REMOVED_SECTIONS.contains(name) {
            continue;
        }
        let (_, pre_hash) = PRE_SHRINK_SECTION_SHA256
            .iter()
            .copied()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("{name:?} is not in the pre-shrink table"));

        let section = preamble_sections()
            .iter()
            .find(|s| s.name == *name)
            .unwrap_or_else(|| panic!("rewritten section {name:?} is missing from the preamble"));

        let got = sha256_hex(section.body.as_bytes());
        assert_ne!(
            got, pre_hash,
            "section {name:?} was listed as rewritten but is byte-identical to its \
             pre-shrink body — the cut did not land"
        );
    }

    for name in REMOVED_SECTIONS {
        assert!(
            !live.contains(name),
            "section {name:?} was removed by the shrink but is back in the preamble"
        );
    }

    // The owner-removed sections are asserted absent too, not merely skipped by
    // the count model: a re-added section must fail loudly.
    for name in OWNER_REMOVED_SECTIONS {
        assert!(
            !live.contains(name),
            "section {name:?} was removed on owner order (#1251 / #1256) but is back in the preamble"
        );
    }

    for name in ADDED_SECTIONS {
        // `narrow_trigger_playbooks` was added by 9b and removed by #1251, so it
        // is still listed as an addition but is no longer expected to be live.
        if OWNER_REMOVED_SECTIONS.contains(name) {
            continue;
        }
        assert!(
            live.contains(name),
            "section {name:?} was added by the shrink but is missing from the preamble"
        );
    }

    let expected = PRE_SHRINK_SECTION_SHA256.len() - REMOVED_SECTIONS.len() + ADDED_SECTIONS.len()
        - OWNER_REMOVED_SECTIONS.len();
    assert_eq!(
        live.len(),
        expected,
        "expected {expected} sections ({} pre-shrink, {} removed, {} added, {} owner-removed), \
         found {}",
        PRE_SHRINK_SECTION_SHA256.len(),
        REMOVED_SECTIONS.len(),
        ADDED_SECTIONS.len(),
        OWNER_REMOVED_SECTIONS.len(),
        live.len()
    );
}

/// Sections fixed after the shrink still hash to the literal recorded for them.
/// Without this, excluding them from the untouched sweep would leave them
/// guarded by nothing at all.
#[test]
fn post_fix_sections_match_their_recorded_sha256() {
    for (name, want_hash) in POST_FIX_SECTION_SHA256 {
        let section = preamble_sections()
            .iter()
            .find(|s| s.name == *name)
            .unwrap_or_else(|| panic!("post-fix section {name:?} is missing from the preamble"));

        let got = sha256_hex(section.body.as_bytes());
        assert_eq!(
            got, *want_hash,
            "post-fix section {name:?} drifted: sha256 {got}, expected {want_hash}"
        );
    }
}

/// No section body may carry a literal two-character `\n`. The bodies are raw
/// strings joined by `concat!`, so a `\n` typed in the source ships as
/// backslash + `n` and the model reads it as run-on prose (#1243).
///
/// One section is exempt BY NAME and BY COUNT: `tool_call_protocol` shows a
/// `WRONG:` example whose whole point is the bad fenced block, so its two
/// sequences must stay. Pinning the count is what stops the exemption from
/// quietly covering a new one.
#[test]
fn no_section_body_carries_a_literal_backslash_n() {
    // Positive control: the instrument must be able to see the sequence at all.
    assert!(
        "a\\nb".contains("\\n"),
        "the literal-backslash-n detector cannot detect the sequence it guards"
    );

    let mut total = 0usize;
    let mut unexpected: Vec<(&str, usize)> = Vec::new();

    for section in preamble_sections() {
        let count = section.body.matches("\\n").count();
        if count == 0 {
            continue;
        }
        total += count;
        if section.name != "tool_call_protocol" {
            unexpected.push((section.name, count));
        }
    }

    assert!(
        unexpected.is_empty(),
        "sections carry literal backslash-n instead of a newline: {unexpected:?}"
    );

    assert_eq!(
        total, 2,
        "the exempted WRONG-example in `tool_call_protocol` should carry exactly 2 \
         literal sequences, found {total} — the exemption now covers more than it was \
         written for"
    );
}

/// The join separator is load-bearing: bodies join with exactly `\n\n` and the
/// last one carries no trailing newline. A section that grew its own newline
/// would still produce a plausible prompt while moving bytes.
#[test]
fn sections_join_with_exactly_one_blank_line_and_no_trailing_newline() {
    let joined = preamble_sections()
        .iter()
        .map(|s| s.body)
        .collect::<Vec<_>>()
        .join("\n\n");

    assert_eq!(
        joined,
        brain_preamble(),
        "brain_preamble() is not its sections joined by exactly one blank line"
    );

    assert!(
        !brain_preamble().ends_with('\n'),
        "assembled preamble ends with a newline"
    );

    for section in preamble_sections() {
        assert!(
            !section.body.is_empty(),
            "section {:?} is empty — an empty body adds stray separators",
            section.name
        );
        assert!(
            !section.body.ends_with('\n'),
            "section {:?} ends with a newline, which would double the join separator",
            section.name
        );
    }
}
