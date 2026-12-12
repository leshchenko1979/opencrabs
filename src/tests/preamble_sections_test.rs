//! Guard for the preamble's named-section split (#1241, step 9a).
//!
//! `BRAIN_PREAMBLE` used to be one 37,505-byte literal. Step 9a restructured it
//! into 44 named sections assembled by `preamble_sections!`, on the promise that
//! the assembled bytes are IDENTICAL — a pure structural change with no content
//! movement. This test is that promise's proof, and it has two halves:
//!
//! 1. Each section's body is hashed and compared against a sha256 captured from
//!    the pre-split literal, so a section's text cannot drift, and no section can
//!    be silently swapped for another.
//! 2. The joined sections are hashed and compared against the whole-blob sha256
//!    from the same pre-split literal.
//!
//! The literals below were generated from `765f9fb05:src/brain/prompt_builder.rs`
//! — the commit BEFORE the split — not from the post-split source. A hash table
//! regenerated from the code it guards would assert only that the code agrees
//! with itself.
//!
//! Step 9b deliberately changes these bytes. When it does, it regenerates the
//! table from the pre-9b source in the same commit that moves the text, so the
//! guard keeps measuring a real transition instead of being relaxed.

use sha2::{Digest, Sha256};

use crate::brain::prompt_builder::{BRAIN_PREAMBLE, PREAMBLE_SECTIONS};

/// sha256 of the whole preamble literal at `765f9fb05`, before the split.
const PRE_SPLIT_WHOLE_SHA256: &str =
    "c91bd45f2c643341bd0b27a8bc96b0faa8c485f06926e4a1b15a0f92b0599d40";

/// sha256 of the whole preamble literal at `765f9fb05`, in bytes.
const PRE_SPLIT_WHOLE_BYTES: usize = 37_505;

/// Per-section sha256, in preamble order, captured from the same pre-split source.
const PRE_SPLIT_SECTION_SHA256: &[(&str, &str)] = &[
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

/// The split is a partition, not a rewrite: the joined sections are the same
/// bytes, in the same order, as the single literal they replaced.
#[test]
fn assembled_preamble_is_byte_identical_to_the_pre_split_literal() {
    assert_eq!(
        BRAIN_PREAMBLE.len(),
        PRE_SPLIT_WHOLE_BYTES,
        "assembled preamble is {} bytes, the pre-split literal was {}",
        BRAIN_PREAMBLE.len(),
        PRE_SPLIT_WHOLE_BYTES
    );

    let got = sha256_hex(BRAIN_PREAMBLE.as_bytes());
    assert_eq!(
        got, PRE_SPLIT_WHOLE_SHA256,
        "assembled preamble sha256 {got} does not match the pre-split literal"
    );
}

/// Each section's body still hashes to what it hashed before the split, and the
/// section table is exactly the 44 sections in the captured order. This is what
/// catches a section's text changing while the total happens to stay equal.
#[test]
fn every_section_body_matches_its_pre_split_sha256() {
    assert_eq!(
        PREAMBLE_SECTIONS.len(),
        PRE_SPLIT_SECTION_SHA256.len(),
        "section count changed: {} sections now, {} captured",
        PREAMBLE_SECTIONS.len(),
        PRE_SPLIT_SECTION_SHA256.len()
    );

    for (i, (section, (want_name, want_hash))) in PREAMBLE_SECTIONS
        .iter()
        .zip(PRE_SPLIT_SECTION_SHA256.iter())
        .enumerate()
    {
        assert_eq!(
            section.name, *want_name,
            "section #{i} is named {:?}, expected {:?} — sections were reordered",
            section.name, want_name
        );

        let got = sha256_hex(section.body.as_bytes());
        assert_eq!(
            got, *want_hash,
            "section {:?} body changed: sha256 {got}, expected {want_hash}",
            section.name
        );
    }
}

/// The join separator is load-bearing: `concat!` inserts exactly `\n\n` between
/// bodies and nothing at the end. A section carrying its own trailing newline,
/// or a changed separator, would still produce a plausible-looking prompt while
/// silently moving bytes — this pins the shape directly.
#[test]
fn sections_join_with_exactly_one_blank_line_and_no_trailing_newline() {
    let joined = PREAMBLE_SECTIONS
        .iter()
        .map(|s| s.body)
        .collect::<Vec<_>>()
        .join("\n\n");

    assert_eq!(
        joined, BRAIN_PREAMBLE,
        "BRAIN_PREAMBLE is not its sections joined by exactly one blank line"
    );

    assert!(
        !BRAIN_PREAMBLE.ends_with('\n'),
        "assembled preamble ends with a newline; the pre-split literal did not"
    );

    for section in PREAMBLE_SECTIONS {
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
