//! Configuration loader: `.remargin.yaml` walk-up resolution.

pub mod identity;
pub mod permissions;
pub mod registry;
pub mod system_prompt;

#[cfg(test)]
mod tests;

extern crate alloc;

#[cfg(feature = "session")]
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
#[cfg(feature = "session")]
use core::time::Duration;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use os_shim::System;
use serde::Deserialize;

use crate::config::permissions::Permissions;
use crate::config::permissions::resolve::resolve_trusted_roots_for_cwd;
use crate::config::registry::{
    Registry, RegistryFile, RegistryFileFault, RegistryOrigin, RegistryParticipantStatus,
    RegistrySource, RegistrySupplied,
};
use crate::parser::AuthorType;
use crate::path::expand_path;
use crate::permissions::op_guard::CallerInfo;
use crate::wait::Wait as _;

pub(crate) const CONFIG_FILENAME: &str = ".remargin.yaml";
const REGISTRY_FILENAME: &str = ".remargin-registry.yaml";

/// Parsed contents of a `.remargin.yaml` file.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct Config {
    #[serde(default = "default_assets_dir")]
    pub assets_dir: String,
    #[serde(rename = "type")]
    pub author_type: Option<String>,
    pub identity: Option<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    pub key: Option<String>,
    pub mode: Option<Mode>,
    /// Defaults to an empty [`Permissions`] when the file has no `permissions:` block.
    #[serde(default)]
    pub permissions: Permissions,
    /// Absent means the registry is the nearest `.remargin-registry.yaml`.
    #[serde(default)]
    pub registry: Option<RegistryOrigin>,
    /// Parsed only with the `session` feature; the key is ignored without it.
    #[cfg(feature = "session")]
    #[serde(default)]
    pub session: Option<SessionConfig>,
    /// Absent means downward discovery only.
    #[cfg(feature = "session")]
    #[serde(default)]
    pub sessions: Option<SessionsManifest>,
    #[serde(default)]
    pub system_prompt: Option<SystemPrompt>,
}

/// Folder-scoped system prompt declared on a `.remargin.yaml`.
///
/// Picked up by [`system_prompt::resolve_system_prompt`], which walks
/// the parent chain from a file and returns the nearest match. Identity
/// is not consulted: the prompt is a property of the directory tree,
/// not of the caller.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct SystemPrompt {
    /// When absent, callers derive a name from the owning folder.
    pub name: Option<String>,
    pub prompt: String,
    /// Single-line command the composed prompt is piped into on stdin; absent means the caller's
    /// default runner.
    #[serde(default)]
    pub runner: Option<String>,
}

/// Per-agent session parameters for `remargin session launch`.
///
/// Optional block; `goal` is required to *launch* (enforced in the
/// launch-spec builder), `loop` defaults to `5m` when unset, and
/// none of it is required to parse. Gated behind the `session` feature.
#[cfg(feature = "session")]
#[derive(Debug, Clone, Default, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct SessionConfig {
    #[serde(default)]
    pub budget: Option<Budget>,
    #[serde(default)]
    pub claude: Option<ClaudeParams>,
    /// `/goal` stop condition passed to the backend.
    pub goal: Option<String>,
    /// Raw duration string (`30s`, `5min`, `1h`), parsed by [`SessionConfig::loop_duration`].
    #[serde(rename = "loop")]
    pub loop_interval: Option<String>,
}

/// Claude backend parameters declared under `session.claude`.
#[cfg(feature = "session")]
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct ClaudeParams {
    pub effort: Option<String>,
    pub model: Option<String>,
}

/// Per-session resource caps declared under `session.budget`. An absent
/// field (or an absent `budget:` block) means "no cap". No token cap:
/// no backend can enforce one.
#[cfg(feature = "session")]
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub max_turns: Option<u32>,
}

/// The `sessions:` block: named session definitions plus a `default`
/// pointer.
///
/// `default` is a RESERVED key — its value is a string naming one of the
/// defined sessions, so a session cannot itself be named `default`. Parsed
/// by a hand-written [`Deserialize`] because the block mixes one
/// string-valued reserved key with map-valued session names.
#[cfg(feature = "session")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SessionsManifest {
    /// The session a bare `remargin session launch` uses; checked at parse time to name a defined
    /// one.
    pub default: Option<String>,
    pub sessions: BTreeMap<String, SessionDef>,
}

/// One named session: the roster of agent folders it launches.
#[cfg(feature = "session")]
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct SessionDef {
    /// Non-empty; emptiness is rejected in `SessionsManifest`'s deserialize.
    pub agents: Vec<AgentEntry>,
}

/// One agent folder in a roster. `path` is required; every other field,
/// when set, wins over the same-named field of the target folder's own
/// `session:` block.
#[cfg(feature = "session")]
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct AgentEntry {
    #[serde(default)]
    pub budget: Option<Budget>,
    #[serde(default)]
    pub claude: Option<ClaudeParams>,
    #[serde(default)]
    pub goal: Option<String>,
    /// Raw duration string (`30s`, `5min`, `1h`), parsed late.
    #[serde(rename = "loop", default)]
    pub loop_interval: Option<String>,
    pub path: String,
}

#[cfg(feature = "session")]
impl<'de> serde::Deserialize<'de> for SessionsManifest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let raw = BTreeMap::<String, serde_yaml::Value>::deserialize(deserializer)?;
        let mut default = None;
        let mut sessions = BTreeMap::new();
        for (name, value) in raw {
            if name == "default" {
                let Some(target) = value.as_str() else {
                    return Err(D::Error::custom(
                        "`sessions.default` is reserved: its value must be a string naming a defined session",
                    ));
                };
                default = Some(target.to_owned());
            } else {
                let def = SessionDef::deserialize(value).map_err(D::Error::custom)?;
                if def.agents.is_empty() {
                    return Err(D::Error::custom(format!(
                        "session {name:?} defines an empty `agents` list"
                    )));
                }
                sessions.insert(name, def);
            }
        }
        if sessions.is_empty() {
            return Err(D::Error::custom("`sessions:` defines no sessions"));
        }
        if let Some(target) = &default
            && !sessions.contains_key(target)
        {
            return Err(D::Error::custom(format!(
                "`sessions.default` names {target:?}, which is not a defined session"
            )));
        }
        Ok(Self { default, sessions })
    }

    fn deserialize_in_place<D>(deserializer: D, place: &mut Self) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        *place = Self::deserialize(deserializer)?;
        Ok(())
    }
}

#[cfg(feature = "session")]
impl SessionConfig {
    /// Parse `loop_interval` into a `Duration`. `Ok(None)` when unset.
    ///
    /// # Errors
    ///
    /// Returns an error naming the offending value when `loop_interval` is set but is not a valid
    /// duration string.
    pub fn loop_duration(&self) -> Result<Option<Duration>> {
        self.loop_interval
            .as_deref()
            .map(parse_loop_interval)
            .transpose()
    }
}

/// Enforcement mode for the participant registry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Mode {
    #[default]
    Open,
    Registered,
    Strict,
}

impl Mode {
    /// Canonical lowercase name for the mode, matching the YAML
    /// representation and the CLI's JSON output.
    #[must_use = "the return value is the only result of this call"]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Registered => "registered",
            Self::Strict => "strict",
        }
    }
}

/// Final resolved configuration.
///
/// Carries mode, identity, registry, assets dir, and ignore list, as
/// determined by one trip through the three-branch resolver
/// ([`identity::resolve_identity`]) plus a walk for mode and registry.
/// Identity fields are never inherited from one `.remargin.yaml` and
/// half-replaced by flags — the resolver picks one branch and the
/// identity comes whole from that branch.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolvedConfig {
    pub assets_dir: String,
    pub author_type: Option<AuthorType>,
    pub identity: Option<String>,
    pub ignore: Vec<String>,
    pub key_path: Option<PathBuf>,
    pub mode: Mode,
    pub registry: Option<Registry>,
    /// Where `registry` came from, asked again for each realm an operation reaches.
    pub registry_source: Arc<dyn RegistrySource>,
    /// The `.remargin.yaml` that declared the identity; `None` for a manual declaration or when no
    /// config exists.
    pub source_path: Option<PathBuf>,
    /// From `permissions.trusted_roots` in the parent walk; `[cwd]` when none is declared.
    pub trusted_roots: Vec<PathBuf>,
    /// Only settable via CLI when compiled with `--features unrestricted`.
    pub unrestricted: bool,
}

impl ResolvedConfig {
    /// Build the [`CallerInfo`] view of this config so the per-op
    /// guard can evaluate identity-scoped `deny_ops`. Pure
    /// projection — no I/O.
    #[must_use = "the return value is the only result of this call"]
    pub fn caller_info(&self) -> CallerInfo {
        CallerInfo {
            author_type: self.author_type.clone(),
            identity_id: self.identity.clone(),
            identity_name: self.identity.clone(),
            mode: self.mode.clone(),
        }
    }

    /// Check if a recipient is allowed to receive comments in the current
    /// mode (registered/strict: must be an active participant; open: always ok).
    ///
    /// Mirrors [`Self::can_post`] on the recipient side. Empty `to:` lists
    /// (broadcast) are never passed here — callers iterate and call per-id.
    ///
    /// # Errors
    ///
    /// Returns an error when the mode is `Registered` or `Strict` and the
    /// recipient is not an active registry participant (absent or revoked).
    pub(crate) fn can_address(&self, recipient: &str) -> Result<()> {
        match self.mode {
            Mode::Open => Ok(()),
            Mode::Registered | Mode::Strict => {
                let Some(reg) = &self.registry else {
                    bail!("mode is {:?} but no registry found", self.mode);
                };
                if !reg.is_active(recipient) {
                    bail!(
                        "recipient {recipient:?} is not an active registry participant (mode: {:?})",
                        self.mode
                    );
                }
                Ok(())
            }
        }
    }

    /// Check if a participant is allowed to post (mode + registry enforcement).
    ///
    /// [`Self::resolve`] runs it as a final gate, and every write runs it again against the realm
    /// it changes.
    ///
    /// # Errors
    ///
    /// Returns an error if the participant is not allowed to post in the current
    /// mode (e.g. unregistered in registered/strict mode, or revoked).
    pub(crate) fn can_post(&self, author: &str) -> Result<()> {
        match self.mode {
            Mode::Open => Ok(()),
            Mode::Registered | Mode::Strict => {
                let Some(reg) = &self.registry else {
                    bail!("mode is {:?} but no registry found", self.mode);
                };
                let Some(participant) = reg.participants.get(author) else {
                    bail!(
                        "author {author:?} is not registered (mode: {:?})",
                        self.mode
                    );
                };
                if participant.status == RegistryParticipantStatus::Revoked {
                    bail!("author {author:?} has been revoked");
                }
                Ok(())
            }
        }
    }

    /// Refuse a caller the registry does not hold as an active participant of the type it
    /// declares. A config with no identity passes.
    fn check_admitted(&self) -> Result<()> {
        let Some(identity) = self.identity.as_deref() else {
            return Ok(());
        };
        self.can_post(identity)?;
        self.check_declared_type(identity)
    }

    /// Refuse a caller whose type is not the one the registry gives `identity`. A caller that
    /// declares none counts as human, the type its comments would carry.
    fn check_declared_type(&self, identity: &str) -> Result<()> {
        if self.mode == Mode::Open {
            return Ok(());
        }
        let Some(participant) = self
            .registry
            .as_ref()
            .and_then(|reg| reg.participants.get(identity))
        else {
            return Ok(());
        };
        let declared = self.author_type.as_ref().unwrap_or(&AuthorType::Human);
        if participant.author_type != declared.as_str() {
            bail!(
                "{identity:?} is registered as type {:?}, but the caller's type is {:?} (mode: {:?})",
                participant.author_type,
                declared.as_str(),
                self.mode
            );
        }
        Ok(())
    }

    /// [`Self::ensure_can_write`] for the realm that governs `folder`.
    fn ensure_admitted_in(&self, system: &dyn System, folder: &Path) -> Result<()> {
        let ResolvedMode { mode, source: _ } = resolve_mode(system, folder)?;
        let registry = match self.registry_source.registry(system, folder) {
            // An open realm consults no registry, so a broken file there refuses nobody.
            Err(err) if mode == Mode::Open && err.is::<RegistryFileFault>() => return Ok(()),
            answer => answer?,
        };
        let realm_cfg = Self {
            mode,
            registry,
            ..self.clone()
        };
        realm_cfg.check_admitted()
    }

    /// Refuse a read of `target` when its realm is strict and the caller
    /// is not an active participant of that realm's registry.
    ///
    /// The realm of the target decides, never the caller's cwd — the same
    /// rule writes follow through [`Self::escalate_for_doc`]. An absent
    /// identity is outside every registry, so strict realms refuse it.
    ///
    /// # Errors
    ///
    /// Returns an error naming the caller and the strict `.remargin.yaml`
    /// when the read is refused, or when mode / registry resolution fails.
    pub fn ensure_can_read(&self, system: &dyn System, target: &Path) -> Result<()> {
        if let Some(denial) = self.read_denial(system, read_anchor(system, target))? {
            return Err(denial);
        }
        Ok(())
    }

    /// Refuse a change to `target` when the registry of its realm, as it is now, does not admit
    /// the caller. A directory answers for its own realm and for every realm inside it.
    ///
    /// # Errors
    ///
    /// Returns an error when the caller is not an active participant or declares another type,
    /// when a realm's mode or registry cannot be resolved, or when a directory cannot be walked.
    pub(crate) fn ensure_can_write(&self, system: &dyn System, target: &Path) -> Result<()> {
        self.ensure_admitted_in(system, target.parent().unwrap_or(target))?;
        if !system.is_dir(target).wait().unwrap_or(false) {
            return Ok(());
        }
        self.ensure_admitted_in(system, target)?;
        let entries = system
            .walk_dir(target, false, true)
            .wait()
            .with_context(|| format!("walking directory {}", target.display()))?;
        for entry in entries {
            if entry.is_file
                && entry.path.ends_with(CONFIG_FILENAME)
                && let Some(realm) = entry.path.parent()
            {
                self.ensure_admitted_in(system, realm)?;
            }
        }
        Ok(())
    }

    /// Return a config whose mode is the mode declared by the realm
    /// containing `doc_path`. The file's realm is the sole source of
    /// truth; caller context never participates. Re-validates the
    /// caller against the realm's mode and its registry as they are now,
    /// so a missing key or an identity that is unregistered or revoked
    /// surfaces here, before any write.
    ///
    /// # Errors
    ///
    /// Returns an error when `resolve_mode` fails on the doc's realm
    /// (e.g. unreadable `.remargin.yaml`), or when the realm's mode
    /// fails [`Self::validate_identity`] — for example, the caller's
    /// declared identity is not in the registry the doc's realm sees,
    /// or the strict-mode key resolution falls through.
    pub fn escalate_for_doc(&self, system: &dyn System, doc_path: &Path) -> Result<Self> {
        let realm_cfg = self.escalate_mode_for_doc(system, doc_path)?;
        if realm_cfg.mode == self.mode {
            // The key was checked for this mode when the config was resolved.
            realm_cfg.check_admitted()?;
        } else {
            realm_cfg.validate_identity().with_context(|| {
                format!(
                    "doc {:?} is in a realm whose mode differs from the \
                     caller's mode; identity does not satisfy the realm's gate",
                    doc_path.display(),
                )
            })?;
        }
        Ok(realm_cfg)
    }

    /// Replace `self.mode` with the mode declared by the realm
    /// containing `doc_path`. The file's realm is the sole source of
    /// truth — caller context (cwd walk, --config target) does not
    /// participate. Use from read-only paths (verify, lint,
    /// comments-list) where the caller does not need to be able to
    /// write into the realm but does need the realm's mode to drive
    /// integrity checks.
    ///
    /// # Errors
    ///
    /// Returns an error when [`resolve_mode`] fails on the doc's realm
    /// (e.g. unreadable `.remargin.yaml`).
    pub fn escalate_mode_for_doc(&self, system: &dyn System, doc_path: &Path) -> Result<Self> {
        let realm_anchor = doc_path.parent().unwrap_or(doc_path);
        let ResolvedMode {
            mode: realm_mode,
            source: _,
        } = resolve_mode(system, realm_anchor)?;
        let realm_registry = self.registry_source.registry(system, realm_anchor)?;

        Ok(Self {
            assets_dir: self.assets_dir.clone(),
            author_type: self.author_type.clone(),
            identity: self.identity.clone(),
            ignore: self.ignore.clone(),
            key_path: self.key_path.clone(),
            mode: realm_mode,
            registry: realm_registry,
            registry_source: Arc::clone(&self.registry_source),
            source_path: self.source_path.clone(),
            trusted_roots: self.trusted_roots.clone(),
            unrestricted: self.unrestricted,
        })
    }

    /// The refusal [`Self::ensure_can_read`] would raise for a read
    /// anchored at `anchor`, or `None` when the read is allowed.
    fn read_denial(&self, system: &dyn System, anchor: &Path) -> Result<Option<anyhow::Error>> {
        let ResolvedMode { mode, source } = resolve_mode(system, anchor)?;
        if mode != Mode::Strict {
            return Ok(None);
        }

        let registry = self.registry_source.registry(system, anchor)?;
        let admitted = self
            .identity
            .as_deref()
            .zip(registry.as_ref())
            .is_some_and(|(id, reg)| reg.is_active(id));
        if admitted {
            return Ok(None);
        }

        let caller = self.identity.as_deref().unwrap_or("<anonymous>");
        let realm = source.as_deref().unwrap_or(anchor).display().to_string();
        Ok(Some(anyhow::anyhow!(
            "read denied: caller {caller:?} is not an active registry \
             participant of the strict realm declared in {realm}"
        )))
    }

    /// Open a [`ReadGate`] over this caller for one walk.
    #[must_use = "the return value is the only result of this call"]
    pub fn read_gate(&self) -> ReadGate<'_> {
        ReadGate {
            config: self,
            verdicts: HashMap::new(),
        }
    }

    /// Check if a comment must be signed (strict mode + registered participant).
    #[must_use = "the return value is the only result of this call"]
    pub fn requires_signature(&self, author: &str) -> bool {
        if self.mode != Mode::Strict {
            return false;
        }
        let Some(reg) = &self.registry else {
            return false;
        };
        reg.participants
            .get(author)
            .is_some_and(|participant| participant.status == RegistryParticipantStatus::Active)
    }

    /// Build the effective configuration for `cwd` from a set of CLI
    /// identity flags plus an optional `--assets-dir` value.
    ///
    /// This is the single entry point used by the CLI, MCP, and every
    /// other adapter. Identity resolution goes through
    /// [`identity::resolve_identity`], which picks exactly one branch
    /// (declared via `--config`, declared manually via
    /// `--identity`/`--type`/`--key`, or walk-up with strict-equality
    /// filters) and never mixes fields from different files.
    ///
    /// Registry lookup anchors on the directory that declared the
    /// identity when a `--config` path was supplied (so cross-realm
    /// declarations find the right `.remargin-registry.yaml`); otherwise
    /// it walks from `cwd`. Mode is a property of the directory tree
    /// rooted at `cwd` (see [`resolve_mode`]) and is not caller-chosen.
    ///
    /// When `flags.is_empty()`, a missing or identity-less config file is
    /// tolerated — the resulting `ResolvedConfig` carries `identity:
    /// None`, and op handlers that require one surface their own error.
    ///
    /// # Errors
    ///
    /// Returns an error when identity resolution fails, the assets dir value is malformed, or the
    /// resolved identity fails the strict-mode or registry gate.
    pub fn resolve(
        system: &dyn System,
        cwd: &Path,
        flags: &identity::IdentityFlags,
        assets_dir_flag: Option<&str>,
    ) -> Result<Self> {
        Self::resolve_with_registry(system, cwd, flags, assets_dir_flag, Arc::new(RegistryFile))
    }

    /// [`Self::resolve`] once the registry is loaded.
    pub(crate) fn resolve_loaded(
        system: &dyn System,
        cwd: &Path,
        flags: &identity::IdentityFlags,
        assets_dir_flag: Option<&str>,
        registry: Option<Registry>,
        registry_source: Arc<dyn RegistrySource>,
    ) -> Result<Self> {
        let ResolvedMode { mode, source: _ } = resolve_mode(system, cwd)?;

        let fields = if flags.is_empty() {
            resolve_fields_from_walk(system, cwd)?
        } else {
            let resolved =
                identity::resolve_identity(system, cwd, &mode, flags, registry.as_ref())?;
            let source_path = match &resolved.source {
                identity::IdentitySource::ConfigFlag(p) | identity::IdentitySource::Walk(p) => {
                    Some(p.clone())
                }
                identity::IdentitySource::Manual => None,
            };
            WalkedIdentityFields {
                author_type: Some(resolved.author_type),
                identity: Some(resolved.identity),
                key_path: resolved.key_path,
                source_config: resolved.source_config,
                source_path,
            }
        };

        let assets_dir = assets_dir_flag
            .map(String::from)
            .or_else(|| fields.source_config.as_ref().map(|c| c.assets_dir.clone()))
            .unwrap_or_else(default_assets_dir);

        let ignore = fields
            .source_config
            .as_ref()
            .map(|c| c.ignore.clone())
            .unwrap_or_default();

        let trusted_roots = resolve_trusted_roots_for_cwd(system, cwd)?;

        let resolved = Self {
            assets_dir,
            author_type: fields.author_type,
            identity: fields.identity,
            ignore,
            key_path: fields.key_path,
            mode,
            registry,
            registry_source,
            source_path: fields.source_path,
            trusted_roots,
            unrestricted: false,
        };

        resolved.validate_identity()?;

        Ok(resolved)
    }

    /// Return the signing key for `author` when the active mode requires
    /// signing, otherwise `None`.
    ///
    /// [`Self::validate_identity`] has already verified that the key path is present when strict
    /// mode requires one. An unregistered author in strict mode gets `None`.
    #[must_use = "the return value is the only result of this call"]
    pub fn resolve_signing_key(&self, author: &str) -> Option<&Path> {
        if !self.requires_signature(author) {
            return None;
        }
        self.key_path.as_deref()
    }

    /// [`Self::resolve`] with the participants taken from `registry_source`, here and in every
    /// operation that receives the config. No `.remargin-registry.yaml` is read.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::resolve`], and any error of `registry_source`.
    pub fn resolve_with_registry(
        system: &dyn System,
        cwd: &Path,
        flags: &identity::IdentityFlags,
        assets_dir_flag: Option<&str>,
        registry_source: Arc<dyn RegistrySource>,
    ) -> Result<Self> {
        let registry = registry_source.registry(system, registry_anchor(cwd, flags))?;
        Self::resolve_loaded(
            system,
            cwd,
            flags,
            assets_dir_flag,
            registry,
            registry_source,
        )
    }

    /// Enforce mode-level invariants on the current identity: registry
    /// membership and the registry's own `type:` (registered / strict),
    /// and a resolvable signing key (strict).
    ///
    /// Invoked automatically by [`Self::resolve`] so every surface that
    /// produces a [`ResolvedConfig`] runs the same gate.
    /// Absent identity is not an error here — some read-only commands
    /// intentionally resolve without one; op handlers check for the
    /// identity they need separately.
    ///
    /// # Errors
    ///
    /// Returns an error when the active mode is registered/strict and
    /// the declared identity is not an active registry participant or
    /// declares another type than the registry gives it, or when strict
    /// mode is active but no signing key is resolvable for the registered
    /// identity.
    fn validate_identity(&self) -> Result<()> {
        let Some(identity) = self.identity.as_deref() else {
            return Ok(());
        };

        self.check_admitted()?;

        // `requires_signature` keeps unregistered authors, already rejected above, out of this branch.
        if self.mode == Mode::Strict && self.requires_signature(identity) && self.key_path.is_none()
        {
            bail!(
                "strict mode: no signing key resolved for {identity:?} \
                 (checked: --key flag, config `.remargin.yaml` key field). \
                 Fix your config or pass --key explicitly."
            );
        }

        Ok(())
    }
}

/// Per-op read gate for directory walks.
///
/// Caches one verdict per anchor directory so a vault-wide walk resolves
/// each realm's mode and registry once instead of per file. Build one per
/// op via [`ResolvedConfig::read_gate`] — a cached verdict never outlives
/// the walk that produced it.
pub struct ReadGate<'cfg> {
    config: &'cfg ResolvedConfig,
    verdicts: HashMap<PathBuf, bool>,
}

impl ReadGate<'_> {
    /// `Ok(false)` when `file` sits in a strict realm that does not admit
    /// the caller.
    ///
    /// # Errors
    ///
    /// Returns an error when the realm's mode or registry cannot be
    /// resolved.
    pub fn admits(&mut self, system: &dyn System, file: &Path) -> Result<bool> {
        let anchor = read_anchor(system, file);
        if let Some(&cached) = self.verdicts.get(anchor) {
            return Ok(cached);
        }
        let verdict = self.config.read_denial(system, anchor)?.is_none();
        self.verdicts.insert(anchor.to_path_buf(), verdict);
        Ok(verdict)
    }
}

/// Resolved mode with provenance, produced by [`resolve_mode`].
///
/// Unlike the identity walk-up, this resolution ignores the `type:` field:
/// it returns whichever `.remargin.yaml` appears first on the walk (closest
/// to `start_dir`). `mode` is a directory-tree property, not an identity
/// property, so it must not be filtered by author type.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolvedMode {
    /// [`Mode::Open`] when no config on the walk declares a mode.
    pub mode: Mode,
    /// `None` when the resolution fell back to the default.
    pub source: Option<PathBuf>,
}

/// Fields extracted from a walked `.remargin.yaml` when no identity
/// flags were supplied. Populated by [`resolve_fields_from_walk`] and
/// consumed by [`ResolvedConfig::resolve`].
#[derive(Default)]
struct WalkedIdentityFields {
    author_type: Option<AuthorType>,
    identity: Option<String>,
    key_path: Option<PathBuf>,
    source_config: Option<Config>,
    source_path: Option<PathBuf>,
}

/// The only key [`load_registry`] reads from a `.remargin.yaml`.
#[derive(Deserialize)]
struct RegistryOnly {
    #[serde(default)]
    registry: Option<RegistryOrigin>,
}

/// The folder a caller's registry is looked up from: the one that declares the identity when
/// `--config` names it, else `cwd`.
pub(crate) fn registry_anchor<'path>(
    cwd: &'path Path,
    flags: &'path identity::IdentityFlags,
) -> &'path Path {
    flags
        .config_path
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or(cwd)
}

/// The directory whose `.remargin.yaml` governs a read of `target`: a
/// directory anchors at itself, a file at its parent, so a nested realm
/// inside a listed directory is honored.
fn read_anchor<'target>(system: &dyn System, target: &'target Path) -> &'target Path {
    if system.is_dir(target).wait().unwrap_or(false) {
        target
    } else {
        target.parent().unwrap_or(target)
    }
}

fn default_assets_dir() -> String {
    String::from("assets")
}

/// Parse a `loop:` duration string (`30s`, `5min`, `1h`, `500ms`) via
/// `humantime`. The error names the bad value.
#[cfg(feature = "session")]
fn parse_loop_interval(s: &str) -> Result<Duration> {
    humantime::parse_duration(s).with_context(|| format!("invalid loop interval {s:?}"))
}

/// Walk-based fallback used by [`ResolvedConfig::resolve`] when no
/// identity flags were supplied. The three-branch resolver requires an
/// `identity:` field in every file it considers — it is a signing-oriented
/// function. Some read-only CLI invocations run with an empty flag set in
/// directories whose `.remargin.yaml` legitimately lacks identity (pure
/// mode declarations, for example), and we tolerate that: the resulting
/// [`ResolvedConfig`] simply carries `identity: None`, and the final
/// [`ResolvedConfig::validate_identity`] early-returns `Ok(())`.
fn resolve_fields_from_walk(system: &dyn System, cwd: &Path) -> Result<WalkedIdentityFields> {
    let Some((path, config)) = load_config_filtered_with_path(system, cwd, None)? else {
        return Ok(WalkedIdentityFields::default());
    };

    let identity = config.identity.clone();
    let author_type = match config.author_type.as_deref() {
        Some(raw) => Some(parse_author_type(raw)?),
        None => None,
    };
    let key_path = match config.key.as_deref() {
        Some(raw) => {
            let expanded = resolve_key_path(system, raw)?;
            Some(identity::anchor_key_path_to_config_dir(expanded, &path))
        }
        None => None,
    };

    Ok(WalkedIdentityFields {
        author_type,
        identity,
        key_path,
        source_config: Some(config),
        source_path: Some(path),
    })
}

/// Walk up from `start_dir` looking for a file with the given name.
/// Returns the path to the first found file, or `None`.
///
/// # Errors
///
/// Returns an error if checking file existence fails.
fn find_file_upward(
    system: &dyn System,
    start_dir: &Path,
    filename: &str,
) -> Result<Option<PathBuf>> {
    let mut current = start_dir.to_path_buf();
    loop {
        let candidate = current.join(filename);
        if system
            .exists(&candidate)
            .wait()
            .with_context(|| format!("checking existence of {}", candidate.display()))?
        {
            return Ok(Some(candidate));
        }
        if !current.pop() {
            return Ok(None);
        }
    }
}

/// Resolve the effective mode for a directory by walking up from `start_dir`
/// looking for the first `.remargin.yaml` — without any `type:` filtering.
///
/// Mode is a directory-tree property, independent of whose identity lives in
/// the config. This function is the clean way to ask "what mode applies
/// here?" without going through the identity machinery (which filters by
/// author type and can fall through to a different config).
///
/// Falls back silently to [`Mode::Open`] when no config is found, matching
/// the CLI's existing open-by-default posture.
///
/// # Errors
///
/// Returns an error if a `.remargin.yaml` exists on the walk but cannot be
/// read or parsed.
pub fn resolve_mode(system: &dyn System, start_dir: &Path) -> Result<ResolvedMode> {
    let mut current = start_dir.to_path_buf();
    loop {
        let candidate = current.join(CONFIG_FILENAME);
        if system
            .exists(&candidate)
            .wait()
            .with_context(|| format!("checking existence of {}", candidate.display()))?
        {
            let content = system
                .read_to_string(&candidate)
                .wait()
                .with_context(|| format!("reading {}", candidate.display()))?;
            let cfg: Config = serde_yaml::from_str(&content)
                .with_context(|| format!("parsing {}", candidate.display()))?;
            if let Some(mode) = cfg.mode {
                return Ok(ResolvedMode {
                    mode,
                    source: Some(candidate),
                });
            }
        }
        if !current.pop() {
            return Ok(ResolvedMode {
                mode: Mode::Open,
                source: None,
            });
        }
    }
}

/// Load config by walking up from `start_dir`.
///
/// Returns `None` if no `.remargin.yaml` was found (defaults to open mode).
///
/// # Errors
///
/// Returns an error if the file exists but cannot be read or parsed.
pub fn load_config(system: &dyn System, start_dir: &Path) -> Result<Option<Config>> {
    load_config_filtered(system, start_dir, None)
}

/// Load config by walking up from `start_dir`, optionally filtering by type.
///
/// If `type_filter` is `Some("human")`, only `.remargin.yaml` files with
/// `type: human` are considered. Files with a different type (or no type
/// field) are skipped and the walk continues upward.
///
/// If `type_filter` is `None`, the first `.remargin.yaml` found wins
/// (existing behavior).
///
/// Returns `None` if no matching config was found in the entire walk.
///
/// # Errors
///
/// Returns an error if a config file exists but cannot be read or parsed.
pub fn load_config_filtered(
    system: &dyn System,
    start_dir: &Path,
    type_filter: Option<&str>,
) -> Result<Option<Config>> {
    Ok(load_config_filtered_with_path(system, start_dir, type_filter)?.map(|(_, cfg)| cfg))
}

/// Like [`load_config_filtered`] but also returns the path to the matching
/// config file. Useful for tooling that needs to report *where* the config
/// was resolved from.
///
/// # Errors
///
/// Returns an error if a config file exists but cannot be read or parsed.
pub fn load_config_filtered_with_path(
    system: &dyn System,
    start_dir: &Path,
    type_filter: Option<&str>,
) -> Result<Option<(PathBuf, Config)>> {
    let mut current = start_dir.to_path_buf();
    loop {
        let candidate = current.join(CONFIG_FILENAME);
        if system
            .exists(&candidate)
            .wait()
            .with_context(|| format!("checking existence of {}", candidate.display()))?
        {
            let content = system
                .read_to_string(&candidate)
                .wait()
                .with_context(|| format!("reading {}", candidate.display()))?;
            let config: Config = serde_yaml::from_str(&content)
                .with_context(|| format!("parsing {}", candidate.display()))?;

            match type_filter {
                None => return Ok(Some((candidate, config))),
                Some(filter) => {
                    if config.author_type.as_deref() == Some(filter) {
                        return Ok(Some((candidate, config)));
                    }
                }
            }
        }
        if !current.pop() {
            return Ok(None);
        }
    }
}

/// Load registry by walking up from `start_dir` (independent from config).
///
/// Returns `None` if no `.remargin-registry.yaml` was found.
///
/// # Errors
///
/// Returns [`RegistrySupplied`] when a `.remargin.yaml` at or above `start_dir` says
/// `registry: supplied`, wherever a registry file is, and an error if a file on the walk exists
/// but cannot be read or parsed.
pub fn load_registry(system: &dyn System, start_dir: &Path) -> Result<Option<Registry>> {
    refuse_supplied_registry(system, start_dir)?;
    let path = find_file_upward(system, start_dir, REGISTRY_FILENAME)?;
    match path {
        Some(found) => {
            let content = system
                .read_to_string(&found)
                .wait()
                .with_context(|| format!("reading {}", found.display()))?;
            let reg: Registry = serde_yaml::from_str(&content)
                .with_context(|| format!("parsing {}", found.display()))?;
            Ok(Some(reg))
        }
        None => Ok(None),
    }
}

/// Refuse a folder that a `.remargin.yaml` at or above it puts under a supplied registry.
fn refuse_supplied_registry(system: &dyn System, start_dir: &Path) -> Result<()> {
    for folder in start_dir.ancestors() {
        let candidate = folder.join(CONFIG_FILENAME);
        if !system
            .exists(&candidate)
            .wait()
            .with_context(|| format!("checking existence of {}", candidate.display()))?
        {
            continue;
        }
        let content = system
            .read_to_string(&candidate)
            .wait()
            .with_context(|| format!("reading {}", candidate.display()))?;
        let declared: Option<RegistryOnly> = serde_yaml::from_str(&content)
            .with_context(|| format!("parsing {}", candidate.display()))?;
        if declared.and_then(|only| only.registry) == Some(RegistryOrigin::Supplied) {
            return Err(RegistrySupplied.into());
        }
    }
    Ok(())
}

/// Parse the canonical lowercase name of an [`AuthorType`] (`"human"` or `"agent"`).
///
/// Public so per-call adapters accept the same strings the config loader does and reject
/// unknown values identically.
///
/// # Errors
///
/// Returns an error when `type_str` is not one of the canonical lowercase
/// names.
pub fn parse_author_type(type_str: &str) -> Result<AuthorType> {
    match type_str {
        "human" => Ok(AuthorType::Human),
        "agent" => Ok(AuthorType::Agent),
        other => bail!("unknown author type: {other:?}"),
    }
}

/// Resolve the key path shorthand:
/// - Plain name (no `/` or `~` or `$`) maps to `~/.ssh/<name>`.
/// - Anything else is treated as a literal path and run through
///   [`expand_path`] so `~`, `$VAR`, and `${VAR}` resolve
///   identically to every other path surface.
///
/// # Errors
///
/// Returns an error if the `HOME` environment variable is not set (when
/// resolving a plain name) or if [`expand_path`] rejects the literal
/// form.
pub fn resolve_key_path(system: &dyn System, key: &str) -> Result<PathBuf> {
    if key.contains('/') || key.starts_with('~') || key.contains('$') {
        Ok(expand_path(system, key)?)
    } else {
        let home = system
            .env_var("HOME")
            .context("HOME environment variable not set")?;
        Ok(PathBuf::from(home).join(".ssh").join(key))
    }
}
