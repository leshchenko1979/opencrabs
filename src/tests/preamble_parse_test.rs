//! The brain preamble is a FILE (#1246): its marker format, its refusals, the
//! fail-open contract, and the frozen bytes the move had to preserve.
//!
//! The move from a `concat!` of raw strings to `prompts/brain.default.md` is
//! only worth anything if the bytes are provably unchanged, so every section's
//! sha256 below was captured from `c47fdfa0f` — the commit BEFORE the move —
//! and is never regenerated from the parser it guards. A regenerated guard
//! guards nothing. A section changed on purpose after the move is recorded as a
//! DECLARATION in `DECLARED_EDITS`, naming the step that made it; the bytes are
//! never re-frozen.
//!
//! The refusals matter as much as the happy path: each one is a shape that
//! would otherwise assemble a plausible prompt out of the wrong bytes, and
//! `load` must fall back to the compiled default rather than end the session.

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::brain::preamble::{
    Preamble, PreambleError, brain_preamble, compiled_default, load, parent_agent_preamble,
    preamble_sections,
};

/// Per-section sha256 of each of the 37 plain bodies, captured from
/// `c47fdfa0f` — the commit BEFORE the move — and **never edited**. Every
/// later change to a section is declared in [`DECLARED_EDITS`] instead.
///
/// Per-section rather than one aggregate on purpose: an aggregate can only
/// answer "did anything change", so every prose fix would have had to
/// regenerate it, and a regenerated guard guards nothing. With one frozen row
/// per section, a fix must ADD a declaration naming the step that made it, and
/// that declaration is the audit trail.
///
/// The rows are a record of what `c47fdfa0f` contained, NOT a description of
/// today: a section the owner later removes keeps its row here and is named in
/// [`OWNER_REMOVED_SECTIONS`] instead. Deleting a row would shrink the
/// historical record and make the surviving sum meaningless.
const PRE_MOVE_SECTION_SHA256: &[(&str, usize, &str)] = &[
    (
        "identity",
        105,
        "db546b96306527f702bf38a2549c2dbb4a6e2b972b906c95e91f29b5b6f92608",
    ),
    (
        "proactive_tools",
        99,
        "7022d194d5c7ab5cc82fa2aaa3bce129c53148ca5e04a1f2f7d4c8177a880792",
    ),
    (
        "tool_call_protocol",
        2856,
        "dae6483a8e16ae46f49d0e9de39da339f3dc603ecbb2342e81712f5e71cfe81e",
    ),
    (
        "finish_with_words",
        1641,
        "894c0aa7d326eb5df74c256c65f15d863a0df67db477d98dd3b39deb2b3302a7",
    ),
    (
        "explore_codebase",
        385,
        "8f880635da668d70af2cc94004c1c6f30fa6ec90161e58e18a119ecdcdf7ed2e",
    ),
    (
        "run_code_third_call",
        557,
        "0ee65b7f4c34701186ea8538d9376dbd85ce6978b36aebf7bde7780af790ca5a",
    ),
    (
        "make_changes",
        212,
        "1549fa3f7cd572fc2c845023bdd85955fe23fd797f05d4854595510a5dbc2e3a",
    ),
    (
        "same_repo_other_agents",
        577,
        "1695f2df660826e02e295b198e3bb282afe826984cdb690058664b7cf66ca13c",
    ),
    (
        "commits",
        479,
        "a1dbcb0732aedbb7fea948d04204f21a540f7d24104d6a849679eaf06e03352a",
    ),
    (
        "browser_automation",
        465,
        "ea7cf8de065a2779ea04504202f07d9da7960c71cf9d76e27b3d083104f34c85",
    ),
    (
        "plan_mode_two_tracks",
        695,
        "20bfed176f5854b441d35499035bca382155f6089bc1f43ee630029984e581e4",
    ),
    (
        "track_selection_table",
        742,
        "8ede6d97ecc49bde22ec9f2be324083dd99edfda70986b2f276b6c5589f84499",
    ),
    (
        "when_to_use_plan_tool",
        676,
        "ef17289a1be45291012328ff3e1b9f6336634c4b45eadb2dd27b13f601b62065",
    ),
    (
        "structured_output_is_a_file",
        494,
        "4b35d7a736f9baec7434f5df9b725b08034831cbff7fff8a063e85b4e714123b",
    ),
    (
        "plan_operations",
        207,
        "e83956d55ee2c1536ecef55138e98e51ded54d8acdc92b5f404ebcc567488d46",
    ),
    (
        "explore_first",
        94,
        "ef4c60695930135a398d2a60f9de817ea61d71ac0f329949c1bf9ffba186c90c",
    ),
    (
        "self_awareness",
        2486,
        "4be50adb21896a914e5225b118b5db84db00870d01a626217b44e9f41363197a",
    ),
    (
        "narrow_trigger_playbooks",
        363,
        "82ab9c52d6203f15fc687bce220e2bc48fbaedd61ee3d2f90da470aa587029ad",
    ),
    (
        "channel_attachments",
        1254,
        "3b6a237d5ce8530230cb1e9e346e6f231b214972d013ed9f790141dc86564ff9",
    ),
    (
        "provider_fallback",
        862,
        "7cac4221eff68b1ae09768cdc901f1db10cc23c81543c3f00027602a907b5658",
    ),
    (
        "runtime_commands_config",
        659,
        "a21a1f9c6c5d44c28398f9d2b2a5777a3231a19bad5878d99efa1dd1855a646e",
    ),
    (
        "clarify_before_build",
        873,
        "92bb51291b07af491f1abd66bcb4e1626bd7e046bbb9b4f07ec38f4e4ae6b05f",
    ),
    (
        "followup_suggestions",
        1426,
        "691a9411110247ce3d34acd275616ad72ee8c04744511b1c46df8e20ea44e4e8",
    ),
    (
        "web_github_browser_routing",
        2681,
        "a8d0ad738d6757a29ae7b3f25e9053ce680ded18f1298b9b8b61946a92388558",
    ),
    (
        "project_directives",
        995,
        "b3838153d0658a9d48667f191b16ce3391d6ff9ee6abd7c1d84c8b15cb670ea4",
    ),
    (
        "brain_file_ownership",
        1477,
        "1df8805ea77b9f46d84f65dd67f462db1f39b3f3d74c803de87bb196b47dfa5e",
    ),
    (
        "editing_config",
        712,
        "dd50cd376b485a5ce93dcaca936d0674a0cb556975815d4f325888d88b38e9c5",
    ),
    (
        "tests_never_write_live_config",
        863,
        "75c49be1b3a83cdda3bdaa8c139c3cb50b6bbe31f13d33f11ece6d35095ef09a",
    ),
    (
        "response_formatting",
        1394,
        "43ed6b9fde44c7ab86a13a42232140879fe6b306bcd3b82bc1e26de22dc684fe",
    ),
    (
        "long_tasks_background",
        850,
        "f4fe2c3bb3c50b6a2757c0e1846baf4922f6486a80069ca74e83fded926555f2",
    ),
    (
        "large_files",
        1330,
        "3cd0f7a4e9f11ee48a3f70eef25f9dcbcda794820408bfebf318fde47eecdf1a",
    ),
    (
        "updates",
        240,
        "7e7eb429640e04357a309d83dd8deb9ede04082e2998446eb5a275f052e9e604",
    ),
    (
        "owner_only_commands",
        399,
        "e11d57772a1c665bbfecc4182365a01f66b771cc140ae524fb9d0cb38da31465",
    ),
    (
        "owner_refusal",
        224,
        "c142d25d5d0c7e12b27bba9f7d85f5b5a3808cba6d033852e1fe4632a650932f",
    ),
    (
        "bot_owner_identity",
        133,
        "35becde584742c3147a00c19a034f97b4df29f4992b7bd995a713f49c47bbbe4",
    ),
    (
        "deployments",
        384,
        "16129c88ea970ba8e49ff523a9b8111dc637ee9e2c47b931f3db408bcfcf1f5d",
    ),
    (
        "deployments_shared_instance",
        201,
        "223a7322c77964d2796a7f66d96b475e967268dfb1e2cae48610a7fc29aac429",
    ),
];

/// Sections deliberately changed after the move: `(section, new sha256, step)`.
///
/// Adding a row here is the ONLY way to change a section's bytes. The test
/// refuses a body matching neither its pre-move hash nor a declaration, and
/// refuses a declaration whose section still hashes to the pre-move value —
/// so a stale or speculative row cannot survive.
const DECLARED_EDITS: &[(&str, &str, &str)] = &[
    (
        "self_awareness",
        "58f7e70a12faa27f8ea469fde5011a58bd36819b3fe6aba91af50a35ae3c3db8",
        "#1297 (SELF-AWARENESS no longer cites the removed Built-in features line); the TOOL LIFECYCLE skill clause is gone — the commands/skills index header tells the model to follow a matching skill, directly above the descriptions it governs, and only when a skill exists",
    ),
    (
        "structured_output_is_a_file",
        "f9434c6f1905daafc39e19fcdbdff59d18bc9bba622ae11c50a6a61d30c36112",
        "#1259 (the plan-mode clause is the plan schema's own)",
    ),
    (
        "run_code_third_call",
        "a7c56bc11f72a9fe8b51b3c662677044d6ecbd55bafd1564c7864effb2f0d8da",
        "#1259 (the round-trip mechanics are run_code's own description)",
    ),
    (
        "followup_suggestions",
        "dad4d6db759ee1ae5ffbc95cc4e4d9a5b81d1b281ec24bff4c3ec3909111f8ec",
        "#1265 (the tappable/dead-text mechanics are the suggest_options description's own)",
    ),
    (
        "brain_file_ownership",
        "cfc309d15420e99da134d1aade34a79b371be46d436a3f2788b2550f29092ee8",
        "#1314 (the SKILLS layout convention joins the ownership map; step 14 adds the tier order, the forward-only ruling naming the 12 non-conforming skills, and the exempt opencrabs-dev tree)",
    ),
    (
        "project_directives",
        "be8b1b64afa7545df0fa3bf6bccd5531ac6feeefb5c31a6991309d4254dcd3ad",
        "step 8 (#7: the profile home, not a hardcoded root)",
    ),
    (
        "tool_call_protocol",
        "ea27a6fbc1cea0bdb5090ff05cc8c929d3de2c17382a70ef3f0ea27d2dd08d91",
        "step 12 (remove incident narrative)",
    ),
    (
        "clarify_before_build",
        "87a78a849f1e22bd10853f2eece366370607cfaa25cb5ab5229cfa959ae4a410",
        "step 10 (#1: checklist track also waits for Approve; #6: signal not keyword; #8: questions scoped)",
    ),
    (
        "plan_mode_two_tracks",
        "cfcc103e0fcb1b0046e2a0e6dc4ab76ff4453017381561f9b7f2e035bde384b5",
        "#1289 (pre-init read-only exploration and design Editing boundaries no longer conflict)",
    ),
    (
        "long_tasks_background",
        "6a10b65f944e8a70f3414347bc57b589023d3dcb9cdd8288dd1b2fb0be5aa8ac",
        "#1259 (the detach mechanics are the bash tool's own description)",
    ),
];

/// The assembled body at `c47fdfa0f`: 37 bodies + 36 `\n\n` separators.
///
/// Kept as a static sum over the per-section rows, so it stays true forever
/// without being regenerated: a prose edit moves a row's DECLARED_EDITS entry,
/// never these bytes. It is what keeps the Phase-1 claim ("the move changed
/// nothing") alive after Phase 2 starts changing things on purpose.
const PRE_MOVE_ASSEMBLED_BYTES: usize = 30_162;

/// Sections the owner ordered removed on 2026-12-14: the first batch (#1251)
/// and the second batch (#1256). They leave the live preamble, so the
/// per-section sweep skips their frozen rows — but the rows themselves stay,
/// because the pre-move table is a record of what `c47fdfa0f` contained, not a
/// description of today.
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
    // #1259: the rest of the plan-tool cluster — the track table and the
    // when-to-use trigger were merged INTO `plan_mode_two_tracks`, and the
    // operation list was dropped because the plan tool's own `operation` enum
    // description names all ten operations.
    "track_selection_table",
    "when_to_use_plan_tool",
    "plan_operations",
];

/// The capability-gated body after the incident narrative was removed and the
/// #1256 dedupe trimmed it to parent-only material.
///
/// It was 1_686 B / `d67f3e74…` at `c47fdfa0f`; the narrative sweep took nine
/// bytes out of it ("any more") → 1_677 B / `1c1bf625…`; then #1256 removed
/// its restatement of the background/no-polling rails (those now live once, in
/// the plain `long_tasks_background`), leaving 1_543 B. The literal moves with
/// the text, in the same commit.
const FROZEN_PARENT_AGENT_BYTES: usize = 1_543;
const FROZEN_PARENT_AGENT_SHA256: &str =
    "47867b019752913c207842e31b56ee07dfcd645be9828d3669280b3456aec04e";

/// The accepted-override cache is process-global and holds ONE entry, so the
/// tests that write it are serialized against each other here. Without this,
/// two tests running in parallel evict each other's entry and the caching
/// assertion fails on a difference neither test caused (#932 is the same bug
/// class in the learned-model cache). Only a SUCCESSFUL override parse writes
/// the cache, so the fail-open tests — which all resolve to a missing or
/// rejected file — need no lock, and neither does any other test in the tree
/// (every one of them points `load` at a directory with no override).
static OVERRIDE_CACHE_LOCK: Mutex<()> = Mutex::new(());

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A profile home carrying `prompts/brain.md` with `body`, stamped at `secs`
/// past the epoch.
///
/// The mtime is SET rather than left to the filesystem: `load` caches on
/// (path, mtime), so an edit that landed inside the same second as the
/// previous write would be invisible on a coarse-granularity filesystem and
/// the reload test would fail for a reason it is not testing.
fn profile_with(body: &str, secs: u64) -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write_override(dir.path(), body, secs);
    dir
}

fn write_override(home: &Path, body: &str, secs: u64) {
    let prompts = home.join("prompts");
    std::fs::create_dir_all(&prompts).expect("mkdir prompts");
    let path = prompts.join("brain.md");
    let mut file = std::fs::File::create(&path).expect("create override");
    file.write_all(body.as_bytes()).expect("write override");
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("stamp mtime");
}

// ── Frozen bytes: the move was byte-identical ───────────────────────────────

#[test]
fn every_section_matches_its_pre_move_bytes_or_a_declared_edit() {
    let sections = preamble_sections();
    let live: Vec<_> = sections
        .iter()
        .filter(|s| !OWNER_REMOVED_SECTIONS.contains(&s.name))
        .collect();

    // 37 frozen rows minus the 17 the owner removed (#1251 + #1256 + #1259).
    assert_eq!(
        live.len(),
        PRE_MOVE_SECTION_SHA256.len() - OWNER_REMOVED_SECTIONS.len(),
        "the preamble has {} live sections, the pre-move table has {} rows minus {} \
         owner-removed",
        live.len(),
        PRE_MOVE_SECTION_SHA256.len(),
        OWNER_REMOVED_SECTIONS.len()
    );

    // Order is part of the contract, so compare the live names against the
    // non-removed pre-move names positionally.
    let expected_order: Vec<&str> = PRE_MOVE_SECTION_SHA256
        .iter()
        .map(|row| row.0)
        .filter(|name| !OWNER_REMOVED_SECTIONS.contains(name))
        .collect();

    let mut problems: Vec<String> = Vec::new();

    for (i, section) in live.iter().enumerate() {
        let name = section.name;
        let Some(row) = PRE_MOVE_SECTION_SHA256.iter().find(|row| row.0 == name) else {
            problems.push(format!(
                "section `{name}` has no pre-move row and is not in OWNER_REMOVED_SECTIONS"
            ));
            continue;
        };
        let (row_name, pre_bytes, pre_sha) = *row;
        if expected_order[i] != row_name {
            problems.push(format!(
                "section order drifted at index {i}: expected `{}`, found `{row_name}`",
                expected_order[i]
            ));
            continue;
        }
        let got = sha256_hex(section.body.as_bytes());
        let declared = DECLARED_EDITS.iter().find(|row| row.0 == row_name);
        match declared {
            Some(entry) => {
                let declared_sha = entry.1;
                if got != declared_sha {
                    problems.push(format!(
                        "`{row_name}` hashes to {got}, but {} declares {declared_sha}",
                        entry.2
                    ));
                }
            }
            None => {
                if got != pre_sha {
                    problems.push(format!(
                        "`{row_name}` changed to {got} with NO declaration (pre-move {pre_sha})"
                    ));
                } else if section.body.len() != pre_bytes {
                    problems.push(format!(
                        "`{row_name}` is {} B, pre-move was {pre_bytes} B",
                        section.body.len()
                    ));
                }
            }
        }
    }

    // A name in the removal list that is still live would silently skip its
    // guard, so every entry must really be gone.
    for name in OWNER_REMOVED_SECTIONS {
        if sections.iter().any(|s| s.name == *name) {
            problems.push(format!(
                "`{name}` is listed in OWNER_REMOVED_SECTIONS but is still in the preamble"
            ));
        }
    }

    // A declaration for a section that did not actually change is a stale row,
    // and a declaration naming a section that does not exist is a typo.
    for entry in DECLARED_EDITS.iter() {
        let name = entry.0;
        let step = entry.2;
        let Some(section) = sections.iter().find(|s| s.name == name) else {
            problems.push(format!("{step} declares unknown section `{name}`"));
            continue;
        };
        let pre_sha = PRE_MOVE_SECTION_SHA256
            .iter()
            .find(|row| row.0 == name)
            .map(|row| row.2);
        if let Some(pre_sha) = pre_sha
            && sha256_hex(section.body.as_bytes()) == pre_sha
        {
            problems.push(format!(
                "{step} declares `{name}` changed, but it still hashes to the pre-move bytes"
            ));
        }
    }

    assert!(
        problems.is_empty(),
        "preamble guard:\n{}",
        problems.join("\n")
    );
}

/// The per-section rows must still sum to the assembled size the move
/// preserved — a row added, dropped or mistyped changes this sum.
#[test]
fn the_pre_move_rows_sum_to_the_pre_move_assembled_size() {
    let bodies: usize = PRE_MOVE_SECTION_SHA256.iter().map(|row| row.1).sum();
    let separators = (PRE_MOVE_SECTION_SHA256.len() - 1) * 2;
    assert_eq!(
        bodies + separators,
        PRE_MOVE_ASSEMBLED_BYTES,
        "{} section bodies + {} separator bytes = {}, pre-move assembled was {}",
        bodies,
        separators,
        bodies + separators,
        PRE_MOVE_ASSEMBLED_BYTES
    );
}

/// The capability-gated tail is pinned by its own literal rather than a
/// per-section frozen row, so it is deliberately moved with the text: #1256
/// trimmed it to parent-only material (the shared rails live once, in the plain
/// `long_tasks_background`) and the pin moved in that same commit.
#[test]
fn parent_agent_preamble_matches_the_frozen_literal() {
    let tail = parent_agent_preamble();
    assert_eq!(
        tail.len(),
        FROZEN_PARENT_AGENT_BYTES,
        "the capability-gated section is {} bytes, the frozen literal is {}",
        tail.len(),
        FROZEN_PARENT_AGENT_BYTES
    );
    let got = sha256_hex(tail.as_bytes());
    assert_eq!(
        got, FROZEN_PARENT_AGENT_SHA256,
        "the capability-gated section drifted from the frozen literal"
    );
}

/// The gate is a real exclusion, not a copy: the tail must not also ride in the
/// universal body, or a child would receive a law about a tool it cannot hold.
#[test]
fn the_gated_section_is_excluded_from_the_assembled_body() {
    assert!(
        !brain_preamble().contains("Sub-agents ride the same rails"),
        "the capability-gated body leaked into the universal preamble"
    );
    assert!(
        parent_agent_preamble().contains("Sub-agents ride the same rails"),
        "the capability-gated body is missing from its own accessor"
    );
}

// ── Parse → assemble round trip ────────────────────────────────────────────

#[test]
fn parse_then_assemble_round_trips() {
    let text = "<!-- section: one -->\nALPHA\n<!-- /section -->\n\n\
                <!-- section: two -->\nBETA\nline two\n<!-- /section -->";
    let preamble = Preamble::parse(text).expect("valid text");
    assert_eq!(preamble.assembled(), "ALPHA\n\nBETA\nline two");
    assert_eq!(preamble.sections.len(), 2);
    assert_eq!(preamble.sections[0].name, "one");
    assert_eq!(preamble.sections[1].name, "two");
    assert!(preamble.parent_agent().is_none());
}

/// A header comment above the first section is ignored, and the body is taken
/// verbatim — exactly one boundary newline stripped at each end, nothing else.
#[test]
fn prose_outside_the_markers_is_ignored_and_bodies_stay_verbatim() {
    let text = "<!-- provenance: this line is not a section -->\n\
                <!-- section: body -->\n  indented\n\nblank line above\n<!-- /section -->\n";
    let preamble = Preamble::parse(text).expect("valid text");
    assert_eq!(preamble.assembled(), "  indented\n\nblank line above");
}

#[test]
fn a_gated_section_is_served_separately_from_the_assembly() {
    let text = "<!-- section: plain -->\nPLAIN\n<!-- /section -->\n\
                <!-- section: tail capability-gated -->\nTAIL\n<!-- /section -->";
    let preamble = Preamble::parse(text).expect("valid text");
    assert_eq!(preamble.assembled(), "PLAIN");
    assert_eq!(preamble.parent_agent(), Some("TAIL"));
    assert_eq!(
        preamble.sections.len(),
        1,
        "the gated section is not in the table"
    );
}

// ── Refusals ───────────────────────────────────────────────────────────────

#[test]
fn refuses_a_text_with_no_sections() {
    assert_eq!(
        Preamble::parse("just prose, no markers").err(),
        Some(PreambleError::NoSections)
    );
    assert_eq!(Preamble::parse("").err(), Some(PreambleError::NoSections));
}

#[test]
fn refuses_a_duplicate_section_name() {
    let text = "<!-- section: dup -->\nA\n<!-- /section -->\n\
                <!-- section: dup -->\nB\n<!-- /section -->";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::DuplicateSection {
            name: "dup".to_string()
        })
    );
}

#[test]
fn refuses_an_unclosed_marker() {
    let text = "<!-- section: open -->\nA\n\nno close follows";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::UnclosedSection {
            name: "open".to_string()
        })
    );
}

#[test]
fn refuses_two_capability_gated_sections() {
    let text = "<!-- section: a capability-gated -->\nA\n<!-- /section -->\n\
                <!-- section: b capability-gated -->\nB\n<!-- /section -->";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::MultipleGated {
            name: "b".to_string()
        })
    );
}

#[test]
fn refuses_an_unknown_marker_attribute() {
    let text = "<!-- section: a sometimes -->\nA\n<!-- /section -->";
    assert_eq!(
        Preamble::parse(text).err(),
        Some(PreambleError::UnknownAttribute {
            attribute: "sometimes".to_string()
        })
    );
}

/// A close with no open above it is a refusal, not a silent skip: the body it
/// would have ended belongs to whatever marker came before, and guessing is how
/// a marker-stripping loader eats content.
#[test]
fn refuses_a_close_with_no_open() {
    assert_eq!(
        Preamble::parse("<!-- /section -->").err(),
        Some(PreambleError::StrayClose)
    );
}

// ── Fail open: a broken override must never end a session ──────────────────

#[test]
fn load_falls_open_when_the_override_is_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "a missing override must serve the compiled default itself"
    );
}

#[test]
fn load_falls_open_when_the_override_is_malformed() {
    let dir = profile_with("<!-- section: broken -->\nno close", 1_000_000_000);
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an unparsable override must serve the compiled default"
    );
}

#[test]
fn load_falls_open_when_the_override_is_empty() {
    let dir = profile_with("", 1_000_000_000);
    let loaded = load(dir.path());
    assert!(
        std::ptr::eq(loaded, compiled_default()),
        "an override with no sections must serve the compiled default"
    );
}

/// The positive control for the three legs above: a VALID override is accepted,
/// so their `compiled_default()` result is a fallback and not the only outcome
/// this function can produce.
#[test]
fn load_accepts_a_valid_override() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: only -->\nOVERRIDE_BODY\n<!-- /section -->",
        1_000_000_000,
    );
    let loaded = load(dir.path());
    assert_eq!(loaded.assembled(), "OVERRIDE_BODY");
    assert!(!std::ptr::eq(loaded, compiled_default()));
}

// ── mtime reload ───────────────────────────────────────────────────────────

/// An edit to the override must be observed on the NEXT call, without a
/// restart — the same contract `AGENTS.md` has had since #213.
#[test]
fn an_edited_override_is_reloaded_on_the_next_call() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: only -->\nFIRST_BYTES\n<!-- /section -->",
        1_000_000_000,
    );
    assert_eq!(load(dir.path()).assembled(), "FIRST_BYTES");

    write_override(
        dir.path(),
        "<!-- section: only -->\nSECOND_BYTES\n<!-- /section -->",
        1_000_000_100,
    );
    assert_eq!(
        load(dir.path()).assembled(),
        "SECOND_BYTES",
        "the edited override was not reloaded — the cache is keyed on (path, mtime)"
    );
}

/// And an unchanged override is served from the cache: same pointer, no second
/// parse. This is what keeps the warm path to one `stat`.
#[test]
fn an_unchanged_override_is_cached() {
    let _guard = OVERRIDE_CACHE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let dir = profile_with(
        "<!-- section: only -->\nCACHED_BODY\n<!-- /section -->",
        1_000_000_000,
    );
    let first = load(dir.path());
    let second = load(dir.path());
    assert!(
        std::ptr::eq(first, second),
        "an unchanged override was re-parsed instead of served from the cache"
    );
}

// ── The compiled default's own shape ──────────────────────────────────────

#[test]
fn the_compiled_default_has_20_plain_sections_and_one_gated_tail() {
    assert_eq!(
        preamble_sections().len(),
        20,
        "the plain section table must hold the 20 sections the assembly joins"
    );
    assert!(
        !preamble_sections().iter().any(|s| s.name == "parent_agent"),
        "the capability-gated section must not be in the plain table"
    );
    let joined = preamble_sections()
        .iter()
        .map(|s| s.body)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(
        joined,
        brain_preamble(),
        "the section table no longer assembles into the preamble"
    );
}
