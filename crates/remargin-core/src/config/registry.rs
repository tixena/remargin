//! Registry loader: `.remargin-registry.yaml` handling.
//!
//! Example registry file:
//!
//! ```yaml
//! participants:
//!   alice:
//!     display_name: "Alice Example"
//!     type: human
//!     status: active
//!     pubkeys:
//!       - "ssh-ed25519 AAAA..."
//!   ci-bot:
//!     type: agent
//!     status: active
//! ```
//!
//! `display_name` is optional. When absent, downstream consumers
//! (e.g. `remargin registry show --json`) substitute the participant
//! id so clients never have to handle a null display name.

extern crate alloc;

use alloc::collections::BTreeMap;
use core::fmt::Debug;
use std::path::Path;

use anyhow::{Error, Result};
use os_shim::System;
use serde::{Deserialize, Serialize};
use thiserror::Error as ThisError;
use tixschema::model_schema;

use crate::config::load_registry;
use crate::parser::AuthorType;

/// Where the registry of a realm comes from.
///
/// An operation asks again for each realm it reaches, so a participant revoked in the source is
/// refused by the next operation.
pub trait RegistrySource: Debug + Send + Sync {
    /// The registry that governs `start_dir`, or `None` when it has none.
    ///
    /// # Errors
    ///
    /// Returns an error when the registry cannot be read.
    fn registry(&self, system: &dyn System, start_dir: &Path) -> Result<Option<Registry>>;
}

/// JSON projection of a registry participant for `registry show --json`.
#[model_schema]
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct ParticipantView {
    #[serde(rename = "type")]
    pub author_type: String,
    pub display_name: String,
    pub name: String,
    pub pubkeys: usize,
    pub status: ParticipantStatus,
}

/// Parsed contents of a `.remargin-registry.yaml` file.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct Registry {
    pub participants: BTreeMap<String, RegistryParticipant>,
}

/// A single participant entry in the registry.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct RegistryParticipant {
    pub added: Option<String>,
    #[serde(rename = "type")]
    pub author_type: String,
    /// `None` makes consumers fall back to the participant id.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Supports key rotation: multiple pubkeys can be listed simultaneously.
    #[serde(default)]
    pub pubkeys: Vec<String>,
    #[serde(default = "default_status")]
    pub status: RegistryParticipantStatus,
}

/// The registry as the nearest `.remargin-registry.yaml` at or above the folder asked for.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct RegistryFile;

/// A fault of [`RegistryFile`], told apart from the failure of any other source. It reads as the
/// error it carries.
#[derive(Debug, ThisError)]
#[error(transparent)]
pub(crate) struct RegistryFileFault(Error);

/// The refusal of a realm whose `.remargin.yaml` says `registry: supplied`.
#[derive(Debug, Clone, Copy, ThisError)]
#[error("the registry of this realm is supplied by a program, and this command cannot read it")]
#[non_exhaustive]
pub struct RegistrySupplied;

/// The value of the `registry:` key of a `.remargin.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RegistryOrigin {
    /// A program answers the registry through its own [`RegistrySource`]; no file does.
    Supplied,
}

/// Status of a participant as rendered in `registry show --json`.
#[model_schema]
#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ParticipantStatus {
    Active,
    Revoked,
}

/// Status of a registered participant.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RegistryParticipantStatus {
    Active,
    Revoked,
}

impl ParticipantView {
    #[must_use = "the return value is the only result of this call"]
    pub fn from_registry(name: &str, participant: &RegistryParticipant) -> Self {
        let status = match participant.status {
            RegistryParticipantStatus::Active => ParticipantStatus::Active,
            RegistryParticipantStatus::Revoked => ParticipantStatus::Revoked,
        };
        ParticipantViewDraft {
            author_type: participant.author_type.clone(),
            display_name: participant
                .display_name
                .clone()
                .unwrap_or_else(|| name.to_owned()),
            name: name.to_owned(),
            pubkeys: participant.pubkeys.len(),
            status,
        }
        .into()
    }
}

impl RegistrySource for RegistryFile {
    fn registry(&self, system: &dyn System, start_dir: &Path) -> Result<Option<Registry>> {
        load_registry(system, start_dir).map_err(|err| {
            if err.is::<RegistrySupplied>() {
                err
            } else {
                RegistryFileFault(err).into()
            }
        })
    }
}

impl RegistryParticipant {
    /// An active participant with no display name.
    #[must_use = "the return value is the only result of this call"]
    pub fn active(author_type: &AuthorType, pubkeys: Vec<String>) -> Self {
        Self {
            added: None,
            author_type: author_type.as_str().to_owned(),
            display_name: None,
            pubkeys,
            status: RegistryParticipantStatus::Active,
        }
    }
}

impl Registry {
    /// Return `true` iff `id` is present in the registry **and** active.
    ///
    /// Unknown ids and revoked ids both return `false`, matching the
    /// author gate in [`crate::config::ResolvedConfig::can_post`].
    #[must_use = "the return value is the only result of this call"]
    pub fn is_active(&self, id: &str) -> bool {
        self.participants
            .get(id)
            .is_some_and(|p| p.status == RegistryParticipantStatus::Active)
    }

    /// A registry of `participants`, each under its id.
    #[must_use = "the return value is the only result of this call"]
    pub const fn new(participants: BTreeMap<String, RegistryParticipant>) -> Self {
        Self { participants }
    }
}

const fn default_status() -> RegistryParticipantStatus {
    RegistryParticipantStatus::Active
}

/// Render a single [`RegistryParticipant`] as a one-line human-readable
/// string.
///
/// When a display name is set the prefix is `"Display Name" (id)`;
/// otherwise it is the bare id. Example output:
/// `"Alice Example" (alice) (human) [active] 2 key(s)`.
#[must_use = "the return value is the only result of this call"]
pub fn render_registry_participant(name: &str, participant: &RegistryParticipant) -> String {
    let status = match participant.status {
        RegistryParticipantStatus::Active => "active",
        RegistryParticipantStatus::Revoked => "revoked",
    };
    let prefix = participant.display_name.as_ref().map_or_else(
        || String::from(name),
        |display| format!("\"{display}\" ({name})"),
    );
    format!(
        "{prefix} ({}) [{status}] {} key(s)",
        participant.author_type,
        participant.pubkeys.len(),
    )
}
