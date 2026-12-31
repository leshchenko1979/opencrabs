//! Trust gate for repo-tier skills (#1314 step 6).
//!
//! A repository may check in its own skills at
//! `<repo>/.agents/skills/<name>/SKILL.md`, and #1314 step 4 made the cwd-aware
//! loader ([`crate::brain::skills::load_all_skills_for_cwd`]) read them. That is
//! a prompt-injection surface: cloning a repository and pointing a session at it
//! must not be enough to put a checked-in `SKILL.md` into the system prompt.
//! Nothing in the loader carried a trust notion before this module, so the gate
//! lives here and models opencode's per-skill `allow` / `ask` / `deny`.
//!
//! **Trust is per repository, not per skill name.** `Skill::origin` (step 5)
//! is the skill's own directory on disk, so the repository that offered it is
//! three parents up. The shared tier (`~/.agents/skills/`, the 59 consolidated
//! links) and the profile overlays are trusted **by definition** — the operator
//! put them there — and never consult the store, which is what keeps them
//! loading untouched with no store on disk at all. (There is no compiled-in
//! tier since #1336; the non-repo arm keeps its meaning for the two tiers that
//! remain.)
//!
//! ## The store
//!
//! `<profile>/skills-trust.json`, i.e. `opencrabs_home().join("skills-trust.json")`
//! ([`trust_store_path`]). A profile-level decision: every session in the
//! profile shares it, and no other profile inherits a grant it did not make.
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "entries": {
//!     "/abs/canonical/repo\u0000docx": {
//!       "verdict": "allow",
//!       "digest": "9f2c…",
//!       "granted_unix": 1798000000
//!     }
//!   }
//! }
//! ```
//!
//! The key is `<canonical repository root>` + NUL + `dir_name` ([`trust_key`]).
//! NUL because no path component can contain one, so the key cannot be forged
//! by a repository name that itself holds a `/`. The root is CANONICALIZED so a
//! symlinked checkout cannot mint a second grant, and the directory name —
//! rather than the frontmatter slug — is used because that is the path the
//! loader walked (four real skills on this box declare a different `name` than
//! their directory).
//!
//! `digest` is the SHA-256 of the `SKILL.md` BYTES ([`skill_digest`]) — content
//! pinning, so a grant written for one file cannot silently cover a rewritten
//! one. Editing a granted repo skill re-gates it; that is the intended cost.
//!
//! ## The three verdicts
//!
//! - [`SkillTrustVerdict::Allow`] — the skill loads. A recorded `Allow` whose
//!   digest no longer matches the file on disk **degrades to `Ask`**.
//! - [`SkillTrustVerdict::Ask`] — the default for anything unrecorded. The
//!   skill is WITHHELD: [`filter_by_trust`] drops it from the catalog, so
//!   neither the auto-injection leg nor the retained-budget leg can see it, and
//!   [`load_trusted_skills_for_cwd`] logs which repository offered it.
//! - [`SkillTrustVerdict::Deny`] — withheld as well, and recorded so the store
//!   says the refusal was deliberate.
//!
//! ## Write path
//!
//! [`SkillTrustStore::grant`] records an `Allow` for one [`Skill`];
//! [`grant_repo_skill`] is the same against the profile's store on disk
//! (load → grant → atomic save). That is the ONLY writer today: grants are
//! API-only as of step 6 — no slash command and no dialog calls it yet.
//! [`SkillTrustStore::deny`] / [`deny_repo_skill`] and
//! [`SkillTrustStore::revoke`] / [`revoke_repo_skill`] are their counterparts.
//!
//! ## Purity
//!
//! [`filter_by_trust`] and [`trusted_skills_for_cwd`] take the store as a
//! parameter and read no store file, so tests drive the gate against tempdir
//! fixtures; [`load_trusted_skills_for_cwd`] is the thin production wrapper that
//! loads the profile's store and is what the cwd-aware call sites use.
//! `load_all_skills_for_cwd` stays the pure, store-free loader.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::skills::{Skill, SkillSource, load_all_skills_for_cwd};

/// Schema version written into the store file. A file carrying any other
/// version reads as an EMPTY store ([`SkillTrustStore::load`] returns `None`),
/// which withholds every repo skill rather than trusting a format this code
/// cannot parse.
pub const TRUST_SCHEMA_VERSION: u32 = 1;

/// The store's file name inside the profile home.
pub const TRUST_STORE_FILE: &str = "skills-trust.json";

/// The three verdicts a repo-tier skill can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillTrustVerdict {
    /// The skill loads.
    Allow,
    /// Withheld. Also the reading of every unrecorded repo skill and of a
    /// recorded `Allow` whose content digest drifted.
    Ask,
    /// Withheld, and the store says the refusal was deliberate.
    Deny,
}

impl SkillTrustVerdict {
    /// The lowercase word used in the store file and in log lines.
    pub fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// One recorded decision about one repo-tier skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustRecord {
    /// The recorded verdict.
    pub verdict: SkillTrustVerdict,
    /// Lowercase-hex SHA-256 of the `SKILL.md` bytes at grant time. Empty only
    /// for a `Deny` recorded over a file that could not be read — and an empty
    /// digest never matches, so it reads as `Ask`, never as `Allow`.
    #[serde(default)]
    pub digest: String,
    /// Unix seconds the record was written. Bookkeeping only; never a verdict.
    #[serde(default)]
    pub granted_unix: u64,
}

/// The profile's trust store: one record per `(repository, skill directory)`.
///
/// `entries` is a `BTreeMap` so the serialized file is deterministic and
/// diff-stable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillTrustStore {
    pub schema_version: u32,
    #[serde(default)]
    pub entries: BTreeMap<String, TrustRecord>,
}

impl Default for SkillTrustStore {
    fn default() -> Self {
        Self {
            schema_version: TRUST_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

/// Where the active profile keeps its trust store:
/// `<profile>/skills-trust.json`.
pub fn trust_store_path() -> PathBuf {
    crate::config::opencrabs_home().join(TRUST_STORE_FILE)
}

/// Unix seconds now. Bookkeeping only — it never decides a verdict.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Lowercase-hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// The canonical repository root a repo-tier skill came from, or `None` for a
/// skill that is not repo-tier (and for a `Skill` parsed without a path, whose
/// origin is empty — #1336 removed the compiled-in tier that used to be the
/// standing example).
///
/// `Skill::origin` is `<repo>/.agents/skills/<dir_name>`, so the repository is
/// three parents up. The path is canonicalized so a checkout reached through a
/// symlink keys the same as the real one; an uncanonicalizable path (the
/// directory is gone) is used as-is rather than dropped.
pub fn repo_root_of(skill: &Skill) -> Option<PathBuf> {
    if skill.source != SkillSource::Repo {
        return None;
    }
    let repo = skill.origin.parent()?.parent()?.parent()?;
    Some(std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf()))
}

/// The store key for one `(repository root, skill directory)` pair.
///
/// NUL-separated because no path component can contain one, so a repository
/// whose name holds a `/` or a `:` cannot collide with another entry.
pub fn trust_key(repo_root: &Path, dir_name: &str) -> String {
    format!("{}\u{0}{dir_name}", repo_root.display())
}

/// The store key for `skill`, or `None` when it is not repo-tier.
pub fn trust_key_for(skill: &Skill) -> Option<String> {
    let root = repo_root_of(skill)?;
    Some(trust_key(&root, &skill.dir_name))
}

/// The content digest pinned for a skill: SHA-256 of the `SKILL.md` bytes at
/// its origin directory, lowercase hex. Empty when the file cannot be read —
/// and an empty digest matches no record, so an unreadable file reads as `Ask`.
pub fn skill_digest(skill: &Skill) -> String {
    if skill.origin.as_os_str().is_empty() {
        return String::new();
    }
    match std::fs::read(skill.origin.join("SKILL.md")) {
        Ok(bytes) => sha256_hex(&bytes),
        Err(_) => String::new(),
    }
}

/// The verdict rule, pure: source in, recorded entry in, current digest in, one
/// verdict out. No filesystem, so every arm is directly testable — including
/// the one that matters most, content pinning degrading a stale grant to `Ask`.
pub fn evaluate_verdict(
    source: SkillSource,
    entry: Option<&TrustRecord>,
    digest: &str,
) -> SkillTrustVerdict {
    // The operator's own material: the shared cross-client tier and the
    // profile overlays. Trusted by definition — never a store lookup, so a
    // machine with no store file keeps loading all of them.
    if source != SkillSource::Repo {
        return SkillTrustVerdict::Allow;
    }
    match entry {
        // Unrecorded: nothing was granted and nothing was refused.
        None => SkillTrustVerdict::Ask,
        Some(record) => match record.verdict {
            SkillTrustVerdict::Deny => SkillTrustVerdict::Deny,
            SkillTrustVerdict::Ask => SkillTrustVerdict::Ask,
            // Content pinning: the grant covers the bytes it was granted for
            // and nothing else. An empty digest on either side is a mismatch,
            // never a wildcard.
            SkillTrustVerdict::Allow => {
                if !record.digest.is_empty() && record.digest == digest {
                    SkillTrustVerdict::Allow
                } else {
                    SkillTrustVerdict::Ask
                }
            }
        },
    }
}

impl SkillTrustStore {
    /// Read the store from `path`. `None` when the file is missing, corrupt, or
    /// written under another schema version — callers then get [`Default`],
    /// which withholds every repo skill.
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let store: SkillTrustStore = serde_json::from_str(&raw).ok()?;
        (store.schema_version == TRUST_SCHEMA_VERSION).then_some(store)
    }

    /// [`Self::load`], degrading to an empty store. "No usable store" must mean
    /// "nothing is trusted", never an error and never a panic.
    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    /// Persist atomically (temp file + rename, via
    /// [`crate::config::types::io::atomic_write`], which also keeps the file
    /// owner-only and refuses a test build writing the live default home).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        crate::config::types::io::atomic_write(path, &json)
    }

    /// The record for `skill`, if this store holds one. Non-repo skills have no
    /// key and therefore never have a record.
    pub fn entry_for(&self, skill: &Skill) -> Option<&TrustRecord> {
        if skill.source != SkillSource::Repo {
            return None;
        }
        let key = trust_key_for(skill)?;
        self.entries.get(&key)
    }

    /// The verdict for `skill` under this store.
    pub fn verdict_for(&self, skill: &Skill) -> SkillTrustVerdict {
        evaluate_verdict(skill.source, self.entry_for(skill), &skill_digest(skill))
    }

    /// Record an `Allow` for a repo-tier skill, pinning the `SKILL.md` digest.
    /// Returns the store key written.
    ///
    /// Refused for a non-repo skill (shared and profile skills are trusted by
    /// definition and must not need a store entry), and refused when
    /// no digest can be read: a grant that pins nothing would be a grant for
    /// whatever the file becomes next.
    pub fn grant(&mut self, skill: &Skill, granted_unix: u64) -> Result<String, String> {
        let key = trust_key_for(skill).ok_or_else(|| {
            format!(
                "skill '{}' (source {:?}) is not repo-tier: shared and profile skills \
                 are trusted by definition and need no store entry",
                skill.name, skill.source
            )
        })?;
        let digest = skill_digest(skill);
        if digest.is_empty() {
            return Err(format!(
                "skill '{}': no readable SKILL.md at {} — refusing to record a grant that \
                 pins no content",
                skill.name,
                skill.origin.display()
            ));
        }
        self.entries.insert(
            key.clone(),
            TrustRecord {
                verdict: SkillTrustVerdict::Allow,
                digest,
                granted_unix,
            },
        );
        Ok(key)
    }

    /// Record a `Deny` for a repo-tier skill. Needs no readable `SKILL.md`:
    /// refusing a skill is safe even when its file is missing or unreadable.
    pub fn deny(&mut self, skill: &Skill, recorded_unix: u64) -> Result<String, String> {
        let key = trust_key_for(skill).ok_or_else(|| {
            format!(
                "skill '{}' (source {:?}) is not repo-tier: there is nothing to refuse",
                skill.name, skill.source
            )
        })?;
        self.entries.insert(
            key.clone(),
            TrustRecord {
                verdict: SkillTrustVerdict::Deny,
                digest: skill_digest(skill),
                granted_unix: recorded_unix,
            },
        );
        Ok(key)
    }

    /// Drop the record for a repo-tier skill. `Some(record)` when one was
    /// removed — the skill is then unrecorded again, i.e. withheld (`Ask`).
    pub fn revoke(&mut self, skill: &Skill) -> Option<TrustRecord> {
        let key = trust_key_for(skill)?;
        self.entries.remove(&key)
    }
}

/// One repo-tier skill the gate withheld, with the context to say why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldSkill {
    /// The slug the skill would have been injected under.
    pub slug: String,
    /// The directory the loader walked.
    pub dir_name: String,
    /// The canonical repository root that offered it.
    pub repo_root: PathBuf,
    /// `Ask` (unrecorded, or a grant whose content drifted) or `Deny`.
    pub verdict: SkillTrustVerdict,
}

/// What [`filter_by_trust_detailed`] decided: the catalog that survives, and the
/// repo-tier skills that were withheld.
#[derive(Debug, Clone)]
pub struct TrustFilterOutcome {
    pub skills: Vec<Skill>,
    pub withheld: Vec<WithheldSkill>,
}

/// Apply the gate to a catalog: keep every non-repo skill, keep the repo-tier
/// skills the store ALLOWS, and report the rest.
///
/// Pure: the only disk read is the `SKILL.md` behind each repo skill, for its
/// content digest. The store is a parameter, never read from disk here.
pub fn filter_by_trust_detailed(skills: Vec<Skill>, store: &SkillTrustStore) -> TrustFilterOutcome {
    let mut kept: Vec<Skill> = Vec::with_capacity(skills.len());
    let mut withheld: Vec<WithheldSkill> = Vec::new();
    for skill in skills {
        if skill.source != SkillSource::Repo {
            kept.push(skill);
            continue;
        }
        let verdict = store.verdict_for(&skill);
        if verdict == SkillTrustVerdict::Allow {
            kept.push(skill);
        } else {
            withheld.push(WithheldSkill {
                slug: skill.name.clone(),
                dir_name: skill.dir_name.clone(),
                repo_root: repo_root_of(&skill).unwrap_or_default(),
                verdict,
            });
        }
    }
    TrustFilterOutcome {
        skills: kept,
        withheld,
    }
}

/// [`filter_by_trust_detailed`] without the withheld report.
pub fn filter_by_trust(skills: Vec<Skill>, store: &SkillTrustStore) -> Vec<Skill> {
    filter_by_trust_detailed(skills, store).skills
}

/// The catalog for `cwd` with the trust gate applied against an explicit store.
/// This is the pure form: the store is a parameter, so a test can drive the
/// withheld case without touching the profile's store file.
pub fn trusted_skills_for_cwd(cwd: &Path, store: &SkillTrustStore) -> Vec<Skill> {
    filter_by_trust(load_all_skills_for_cwd(cwd), store)
}

/// The catalog the production call sites read: [`load_all_skills_for_cwd`] with
/// the profile's trust store applied.
///
/// One `tracing::info` line per call names every withheld repo skill, its
/// repository and its verdict — so "why is this skill not in my prompt" is read
/// from the log rather than inferred. Silent when nothing was withheld, which is
/// the common case on a machine with no repo skills.
pub fn load_trusted_skills_for_cwd(cwd: &Path) -> Vec<Skill> {
    let store_path = trust_store_path();
    let store = SkillTrustStore::load_or_default(&store_path);
    let outcome = filter_by_trust_detailed(load_all_skills_for_cwd(cwd), &store);
    if !outcome.withheld.is_empty() {
        let named: Vec<String> = outcome
            .withheld
            .iter()
            .map(|w| {
                format!(
                    "{}/{} ({})",
                    w.repo_root.display(),
                    w.slug,
                    w.verdict.label()
                )
            })
            .collect();
        tracing::info!(
            target: "brain::skill_trust",
            session_cwd = %cwd.display(),
            store = %store_path.display(),
            withheld = ?named,
            "repo-tier skill(s) withheld by the trust gate"
        );
    }
    outcome.skills
}

/// Record an `Allow` grant for a repo-tier skill in the profile's trust store
/// ([`trust_store_path`]): load → grant (pins the current `SKILL.md` digest) →
/// save. This is THE write path for a grant. Returns the store key written.
///
/// Grants are API-only as of step 6: no slash command or dialog calls this yet.
pub fn grant_repo_skill(skill: &Skill) -> Result<String, String> {
    let path = trust_store_path();
    let mut store = SkillTrustStore::load_or_default(&path);
    let key = store.grant(skill, now_unix())?;
    store
        .save(&path)
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(key)
}

/// Record a `Deny` for a repo-tier skill in the profile's trust store.
pub fn deny_repo_skill(skill: &Skill) -> Result<String, String> {
    let path = trust_store_path();
    let mut store = SkillTrustStore::load_or_default(&path);
    let key = store.deny(skill, now_unix())?;
    store
        .save(&path)
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(key)
}

/// Drop a repo-tier skill's record from the profile's trust store. `true` when a
/// record was removed — the skill is withheld again.
pub fn revoke_repo_skill(skill: &Skill) -> Result<bool, String> {
    let path = trust_store_path();
    let mut store = SkillTrustStore::load_or_default(&path);
    let removed = store.revoke(skill).is_some();
    if removed {
        store
            .save(&path)
            .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    }
    Ok(removed)
}
