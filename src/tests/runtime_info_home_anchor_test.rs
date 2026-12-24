//! Regression tests for the home-anchor + tilde-expansion rule in the system
//! brain — and, since step 5 of the prompt-surface refactor, for the ABSENCE of
//! the live working directory from that same block.
//!
//! The anchors used to render under a `Working directory: <path>` line. That
//! line is gone: it interpolated a value that moves on every `/cd` into text the
//! provider caches, so every move bought a cache break. What remains here is
//! static (the mechanism, the home anchor, the expansion rule); the live path
//! rides the message tail and the bash result header instead.
//!
//! Background: 2026-04-26 we collapsed `$HOME → ~` in the runtime info
//! (commit 8801ce0) for privacy / cache / token reasons. That removed
//! the literal username from the prompt entirely, and the model
//! started inventing one (`/Users/adolfo/...`, the user's first name
//! from git) whenever it needed an absolute path. The Telegram channel
//! was the loudest example — every `bash` call to a sister project
//! failed with the wrong username.
//!
//! The one assembler must emit the anchor lines so the regression cannot
//! return through any surface.

use crate::brain::prompt_builder::{BrainLoader, RuntimeInfo};
use tempfile::TempDir;

fn loader() -> (TempDir, BrainLoader) {
    let dir = TempDir::new().expect("tempdir");
    let loader = BrainLoader::new(dir.path().to_path_buf());
    (dir, loader)
}

fn runtime_info_with_collapsed_wd() -> RuntimeInfo {
    RuntimeInfo {
        model: Some("test-model".to_string()),
        provider: Some("test-provider".to_string()),
        // Pre-collapsed form — that's what the CLI sites pass after
        // running `collapse_home` on the absolute working directory.
        working_directory: Some("~/srv/rs/opencrabs".to_string()),
    }
}

#[test]
fn the_assembler_renders_the_home_anchor() {
    let (_dir, loader) = loader();
    let info = runtime_info_with_collapsed_wd();
    let prompt = loader.build_core_brain(Some(&info), true);

    // The live cwd is NOT rendered (step 5): it moves on every `/cd`, and this
    // block is inside the provider's cached prefix, so interpolating it bought a
    // cache break per move. Positive control for the absence below: the same
    // block must still carry the MECHANISM line, so "no wd" cannot pass by the
    // whole block having vanished.
    assert!(
        prompt.contains("Working directory is per-session and mutable"),
        "the mutability mechanism line must render"
    );
    assert!(
        !prompt.contains("~/srv/rs/opencrabs"),
        "the live working directory must not be interpolated into the system prompt"
    );
    // Home anchor is emitted right under it so the model has ground
    // truth instead of guessing the username.
    let home = dirs::home_dir().expect("home dir");
    assert!(
        prompt.contains(&format!("Home: {}", home.display())),
        "home anchor missing — prompt should include `Home: {}`",
        home.display()
    );
    assert!(
        prompt.contains("the '~' in paths above expands to this"),
        "home-anchor explainer missing"
    );
}

#[test]
fn the_assembler_renders_the_path_expansion_rule() {
    let (_dir, loader) = loader();
    let info = runtime_info_with_collapsed_wd();
    let prompt = loader.build_core_brain(Some(&info), true);

    // The actual rule the model needs to follow.
    assert!(
        prompt.contains("Path expansion:"),
        "missing 'Path expansion:' header"
    );
    assert!(
        prompt.contains("the shell expands `~` for you"),
        "missing the 'shell expands ~ for you' guidance"
    );
    assert!(
        prompt.contains("Do NOT substitute `/Users/<name>/...` yourself"),
        "missing the explicit 'do not substitute' rule that addresses the \
         /Users/adolfo regression"
    );
}

#[test]
fn anchors_render_without_a_working_directory() {
    // The anchors used to be gated on `working_directory.is_some()`, because
    // they were emitted directly under the rendered cwd line. That line is gone
    // (step 5): the home anchor and the expansion rule are machine-constant
    // facts about the shell, not properties of the session's directory, so they
    // render whenever Runtime Info does — and the mechanism line that tells the
    // model where the live cwd lives must render with them.
    let (_dir, loader) = loader();
    let info = RuntimeInfo {
        model: Some("test-model".to_string()),
        provider: None,
        working_directory: None,
    };
    let prompt = loader.build_core_brain(Some(&info), true);

    assert!(
        prompt.contains("Working directory is per-session and mutable"),
        "the mechanism line must render regardless of the session's directory"
    );
    assert!(
        prompt.contains("Path expansion:"),
        "the expansion rule is machine-constant and must still render"
    );
}

#[test]
fn no_anchor_when_runtime_info_absent() {
    // When the caller passes None for runtime_info we shouldn't render
    // the section at all (let alone the anchor).
    let (_dir, loader) = loader();
    let prompt = loader.build_core_brain(None, true);

    assert!(!prompt.contains("--- Runtime Info ---"));
    assert!(!prompt.contains("Home: "));
    assert!(!prompt.contains("Path expansion:"));
}

/// Issue #183: the agent hallucinated its version because the system prompt
/// carried no ground truth. The assembler must surface the compile-time
/// `CARGO_PKG_VERSION` so a direct "what version are you?" is answerable
/// without the /doctor workaround.
#[test]
fn the_assembler_surfaces_the_binary_version() {
    let (_dir, loader) = loader();
    let info = runtime_info_with_collapsed_wd();
    let version = env!("CARGO_PKG_VERSION");

    let prompt = loader.build_core_brain(Some(&info), true);
    assert!(
        prompt.contains(&format!("OpenCrabs version: v{version}")),
        "the assembler must surface the running binary's version (#183)"
    );
}

/// The headless CLI path used to omit a runtime fact that the interactive path
/// rendered, so headless agents saw a different picture of their host than chat
/// agents did. One assembler, one `push_runtime_info` (#671) — asserted on the
/// host-tools line, which is the runtime fact that survived the compiled-feature
/// enumeration's removal.
#[test]
fn the_assembler_surfaces_host_tools() {
    use crate::brain::prompt_builder::host_tools;
    if host_tools().is_empty() {
        return; // a PATH with none of the optional tools — nothing to assert
    }
    let (_dir, loader) = loader();
    let info = runtime_info_with_collapsed_wd();
    let brain = loader.build_core_brain(Some(&info), true);
    assert!(
        brain.contains("Host tools: "),
        "the assembler must surface the probed host tools (#671)"
    );
    for tool in host_tools() {
        assert!(
            brain.contains(tool),
            "`{tool}` was probed as present but is missing from the runtime block"
        );
    }
}
