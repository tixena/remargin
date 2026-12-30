//! Tests for the config and registry loader.

extern crate alloc;

use alloc::sync::Arc;
#[cfg(feature = "session")]
use core::time::Duration;
use std::path::Path;

use os_shim::System as _;
use os_shim::bucket::Condition;
use os_shim::mock::MemorySystem;

use crate::parser::AuthorType;
use crate::wait::Wait as _;

#[cfg(feature = "session")]
use super::Config;
use super::identity::IdentityFlags;
use super::registry::{RegistryFile, RegistryParticipantStatus};
use super::{
    Mode, ResolvedConfig, load_config, load_config_filtered, load_registry, resolve_key_path,
    resolve_mode,
};

#[cfg(feature = "session")]
const FULL_SESSION_YAML: &str = "\
identity: finance_agent
key: ~/.remargin/keys/finance
mode: strict
system_prompt:
  name: Finance
  prompt: \"You are the finance agent. Process your pending sandbox work.\"
session:
  loop: 30s
  goal: \"process pending work; stop when the sandbox is empty\"
  claude: { model: claude-opus-4-8, effort: high }
  budget: { max_turns: 20 }
";

#[cfg(feature = "session")]
const SESSIONS_MANIFEST_YAML: &str = "\
identity: eval_workspace
sessions:
  default: evaluation
  evaluation:
    agents:
      - path: ./product
        goal: \"evaluate the feature brief; stop when eduardo-burgos declares the evaluation closed\"
        loop: 2m
      - path: ~/src/tixena/prodoctivity/notes/agents/researcher
        goal: \"research prior art for the feature; stop when the evaluation closes\"
  implementation:
    agents:
      - path: ~/src/tixena/prodoctivity/repo
        goal: \"process the staged work orders; stop when the sandbox is empty\"
        loop: 10m
        claude: { model: claude-opus-4-8, effort: high }
        budget: { max_turns: 20 }
";

fn minimal_config_yaml(identity: &str) -> String {
    format!("identity: {identity}\n")
}

fn full_config_yaml() -> &'static str {
    "\
identity: eduardo
type: human
mode: strict
key: id_ed25519
assets_dir: .assets
ignore:
  - node_modules
  - target
"
}

fn registry_yaml() -> &'static str {
    "\
participants:
  eduardo:
    type: human
    status: active
    pubkeys:
      - ssh-ed25519 AAAAC3NzaC1...
      - ssh-ed25519 AAAAC3NzaC2...
    added: '2026-01-01'
  claude:
    type: agent
    status: active
    pubkeys: []
  revoked_user:
    type: human
    status: revoked
    pubkeys: []
"
}

#[test]
fn walk_up_finds_config() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/project/src/deep"))
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            minimal_config_yaml("eduardo").as_bytes(),
        )
        .unwrap();

    let config = load_config(&system, Path::new("/project/src/deep"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("eduardo"));
}

#[test]
fn walk_up_finds_nothing() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/empty/path"))
        .unwrap();

    let config = load_config(&system, Path::new("/empty/path")).unwrap();
    assert!(config.is_none());
}

#[test]
fn config_and_registry_at_different_levels() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/project/src"))
        .unwrap()
        .with_file(
            Path::new("/project/src/.remargin.yaml"),
            minimal_config_yaml("eduardo").as_bytes(),
        )
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let config = load_config(&system, Path::new("/project/src"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("eduardo"));

    let registry = load_registry(&system, Path::new("/project/src"))
        .unwrap()
        .unwrap();
    assert!(registry.participants.contains_key("eduardo"));
}

#[test]
fn full_config_parse() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            full_config_yaml().as_bytes(),
        )
        .unwrap();

    let config = load_config(&system, Path::new("/project"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("eduardo"));
    assert_eq!(config.author_type.as_deref(), Some("human"));
    assert_eq!(config.mode, Some(Mode::Strict));
    assert_eq!(config.key.as_deref(), Some("id_ed25519"));
    assert_eq!(config.assets_dir, ".assets");
    assert_eq!(config.ignore, vec!["node_modules", "target"]);
}

#[test]
fn minimal_config_defaults() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            minimal_config_yaml("bob").as_bytes(),
        )
        .unwrap();

    let config = load_config(&system, Path::new("/project"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("bob"));
    assert_eq!(config.mode, None);
    assert_eq!(config.assets_dir, "assets");
    assert_eq!(config.ignore, [] as [String; 0]);
    assert!(config.key.is_none());
    assert!(config.author_type.is_none());
}

#[test]
fn registry_revoked_participant() {
    let system = MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: registered\n")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    resolved.can_post("eduardo").unwrap();

    let err = resolved.can_post("revoked_user").unwrap_err();
    assert!(
        format!("{err}").contains("revoked"),
        "expected revoked error, got: {err}"
    );
}

#[test]
fn key_rotation_multiple_pubkeys() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let registry = load_registry(&system, Path::new("/project"))
        .unwrap()
        .unwrap();
    let eduardo = &registry.participants["eduardo"];
    assert_eq!(eduardo.pubkeys.len(), 2);
}

#[test]
fn key_shorthand_plain_name() {
    let system = MemorySystem::new().with_env("HOME", "/home/user").unwrap();

    let path = resolve_key_path(&system, "id_ed25519").unwrap();
    assert_eq!(path, Path::new("/home/user/.ssh/id_ed25519"));
}

#[test]
fn key_path_literal_tilde() {
    let system = MemorySystem::new().with_env("HOME", "/home/user").unwrap();

    let path = resolve_key_path(&system, "~/.remargin/keys/foo.key").unwrap();
    assert_eq!(path, Path::new("/home/user/.remargin/keys/foo.key"));
}

#[test]
fn key_path_literal_absolute() {
    let system = MemorySystem::new();

    let path = resolve_key_path(&system, "/etc/keys/foo.key").unwrap();
    assert_eq!(path, Path::new("/etc/keys/foo.key"));
}

#[test]
fn manual_identity_declaration_supersedes_walked_config() {
    let system = MemorySystem::new()
        .with_env("HOME", "/home/user")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            b"identity: config_user\ntype: human\nmode: open\nkey: id_ed25519\n",
        )
        .unwrap();

    let flags = IdentityFlags {
        author_type: Some(AuthorType::Agent),
        identity: Some(String::from("cli_user")),
        key: Some(String::from("~/.remargin/mykey")),
        ..IdentityFlags::default()
    };

    let resolved =
        ResolvedConfig::resolve(&system, Path::new("/project"), &flags, Some("my_assets")).unwrap();

    assert_eq!(resolved.identity.as_deref(), Some("cli_user"));
    assert_eq!(resolved.author_type, Some(AuthorType::Agent));
    assert_eq!(resolved.mode, Mode::Open);
    assert_eq!(
        resolved.key_path,
        Some(Path::new("/home/user/.remargin/mykey").to_path_buf())
    );
    assert_eq!(resolved.assets_dir, "my_assets");
}

#[test]
fn open_mode_any_author() {
    let system = MemorySystem::new();
    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/empty"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    resolved.can_post("unknown_user").unwrap();
}

#[test]
fn strict_mode_unregistered() {
    let system = MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: strict\n")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    let err = resolved.can_post("stranger").unwrap_err();
    assert!(
        format!("{err}").contains("not registered"),
        "expected 'not registered' error, got: {err}"
    );
}

#[test]
fn strict_mode_requires_signature() {
    let system = MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: strict\n")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    resolved.can_post("eduardo").unwrap();

    assert!(resolved.requires_signature("eduardo"));

    assert!(!resolved.requires_signature("stranger"));
}

#[test]
fn registered_mode_no_registry() {
    let system = MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: registered\n")
        .unwrap();
    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    let err = resolved.can_post("anyone").unwrap_err();
    assert!(
        format!("{err}").contains("no registry found"),
        "expected 'no registry found' error, got: {err}"
    );
}

#[test]
fn registry_status_default_active() {
    let yaml = "\
participants:
  nostatus:
    type: human
";
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            yaml.as_bytes(),
        )
        .unwrap();

    let registry = load_registry(&system, Path::new("/project"))
        .unwrap()
        .unwrap();
    assert_eq!(
        registry.participants["nostatus"].status,
        RegistryParticipantStatus::Active
    );
}

fn typed_config_yaml(identity: &str, author_type: &str) -> String {
    format!("identity: {identity}\ntype: {author_type}\n")
}

#[test]
fn type_filter_matches_first_config() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            typed_config_yaml("eduardo", "human").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/project"), Some("human"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("eduardo"));
    assert_eq!(config.author_type.as_deref(), Some("human"));
}

#[test]
fn type_filter_skips_non_matching_finds_higher() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/home/project/src"))
        .unwrap()
        .with_file(
            Path::new("/home/project/src/.remargin.yaml"),
            typed_config_yaml("agent_bot", "agent").as_bytes(),
        )
        .unwrap()
        .with_file(
            Path::new("/home/.remargin.yaml"),
            typed_config_yaml("eduardo", "human").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/home/project/src"), Some("human"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("eduardo"));
    assert_eq!(config.author_type.as_deref(), Some("human"));
}

#[test]
fn type_filter_no_match() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/project/src"))
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            typed_config_yaml("agent_bot", "agent").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/project/src"), Some("human")).unwrap();
    assert!(config.is_none());
}

#[test]
fn no_filter_backward_compat() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            typed_config_yaml("agent_bot", "agent").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/project"), None)
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("agent_bot"));
    assert_eq!(config.author_type.as_deref(), Some("agent"));
}

#[test]
fn no_filter_no_type_field() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            minimal_config_yaml("bob").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/project"), None)
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("bob"));
    assert!(config.author_type.is_none());
}

#[test]
fn type_filter_skips_config_without_type() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/project/sub"))
        .unwrap()
        .with_file(
            Path::new("/project/sub/.remargin.yaml"),
            minimal_config_yaml("bob").as_bytes(),
        )
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            typed_config_yaml("eduardo", "human").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/project/sub"), Some("human"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("eduardo"));
    assert_eq!(config.author_type.as_deref(), Some("human"));
}

#[test]
fn type_filter_multiple_configs_selects_correct() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/a/b"))
        .unwrap()
        .with_file(
            Path::new("/a/b/.remargin.yaml"),
            typed_config_yaml("human_user", "human").as_bytes(),
        )
        .unwrap()
        .with_file(
            Path::new("/a/.remargin.yaml"),
            typed_config_yaml("agent_bot", "agent").as_bytes(),
        )
        .unwrap();

    let config = load_config_filtered(&system, Path::new("/a/b"), Some("agent"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("agent_bot"));
    assert_eq!(config.author_type.as_deref(), Some("agent"));
}

#[test]
fn load_config_wrapper_still_works() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/project/src"))
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            typed_config_yaml("agent_bot", "agent").as_bytes(),
        )
        .unwrap();

    let config = load_config(&system, Path::new("/project/src"))
        .unwrap()
        .unwrap();
    assert_eq!(config.identity.as_deref(), Some("agent_bot"));
}

#[test]
fn resolve_mode_finds_vault_root_mode() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            b"mode: strict\ntype: human\nidentity: eduardo\n",
        )
        .unwrap();

    let resolved = resolve_mode(&system, Path::new("/project")).unwrap();
    assert_eq!(resolved.mode, Mode::Strict);
    assert_eq!(
        resolved.source.as_deref(),
        Some(Path::new("/project/.remargin.yaml"))
    );
}

#[test]
fn resolve_mode_walks_up() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/project/src/deep"))
        .unwrap()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: registered\n")
        .unwrap();

    let resolved = resolve_mode(&system, Path::new("/project/src/deep")).unwrap();
    assert_eq!(resolved.mode, Mode::Registered);
    assert_eq!(
        resolved.source.as_deref(),
        Some(Path::new("/project/.remargin.yaml"))
    );
}

#[test]
fn resolve_mode_defaults_to_open_when_no_config() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/empty/path"))
        .unwrap();

    let resolved = resolve_mode(&system, Path::new("/empty/path")).unwrap();
    assert_eq!(resolved.mode, Mode::Open);
    assert!(resolved.source.is_none());
}

#[test]
fn resolve_mode_ignores_type_filter() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/home/vault/sub"))
        .unwrap()
        .with_file(
            Path::new("/home/vault/.remargin.yaml"),
            b"type: agent\nmode: strict\n",
        )
        .unwrap()
        .with_file(
            Path::new("/home/.remargin.yaml"),
            b"type: human\nidentity: eduardo\nmode: open\n",
        )
        .unwrap();

    let resolved = resolve_mode(&system, Path::new("/home/vault/sub")).unwrap();
    assert_eq!(resolved.mode, Mode::Strict);
    assert_eq!(
        resolved.source.as_deref(),
        Some(Path::new("/home/vault/.remargin.yaml"))
    );
}

#[test]
fn resolve_mode_walks_past_configs_without_an_explicit_mode_field() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            minimal_config_yaml("bob").as_bytes(),
        )
        .unwrap();

    let resolved = resolve_mode(&system, Path::new("/project")).unwrap();
    assert_eq!(resolved.mode, Mode::Open);
    assert!(
        resolved.source.is_none(),
        "a yaml without `mode:` must not show up as the mode source"
    );
}

#[test]
fn resolve_mode_skips_inner_yaml_without_mode_and_uses_outer_strict() {
    let system = MemorySystem::new()
        .with_file(Path::new("/vault/.remargin.yaml"), b"mode: strict\n")
        .unwrap()
        .with_file(
            Path::new("/vault/sub/.remargin.yaml"),
            b"system_prompt:\n  name: x\n  prompt: y\n",
        )
        .unwrap();

    let resolved = resolve_mode(&system, Path::new("/vault/sub")).unwrap();
    assert_eq!(resolved.mode, Mode::Strict);
    assert_eq!(
        resolved.source.as_deref(),
        Some(Path::new("/vault/.remargin.yaml"))
    );
}

#[test]
fn mode_as_str_roundtrip() {
    assert_eq!(Mode::Open.as_str(), "open");
    assert_eq!(Mode::Registered.as_str(), "registered");
    assert_eq!(Mode::Strict.as_str(), "strict");
}

#[test]
fn agent_type_filter_does_not_inherit_human_identity() {
    let system = MemorySystem::new()
        .with_dir(Path::new("/home/user/project/src"))
        .unwrap()
        .with_file(
            Path::new("/home/user/.remargin.yaml"),
            typed_config_yaml("eduardo", "human").as_bytes(),
        )
        .unwrap();

    let config = load_config(&system, Path::new("/home/user/project/src"))
        .unwrap()
        .unwrap();
    assert_eq!(config.author_type.as_deref(), Some("human"));
    assert_eq!(config.identity.as_deref(), Some("eduardo"));

    let flags = IdentityFlags {
        author_type: Some(AuthorType::Agent),
        ..IdentityFlags::default()
    };

    let result =
        ResolvedConfig::resolve(&system, Path::new("/home/user/project/src"), &flags, None);
    assert!(
        result.is_err(),
        "expected walk-exhaust error when --type agent cannot match the human config, \
         but got identity={:?} author_type={:?}",
        result.as_ref().ok().and_then(|r| r.identity.clone()),
        result.as_ref().ok().map(|r| r.author_type.clone()),
    );
    let msg = format!("{}", result.unwrap_err());
    assert!(
        msg.contains("no identity resolved") || msg.contains("no .remargin.yaml matched"),
        "expected walk-exhaust error message, got: {msg}"
    );
}

#[test]
fn registry_participant_display_name_mixed() {
    let yaml = "\
participants:
  alice:
    display_name: \"Alice Doe\"
    type: human
    status: active
    pubkeys: []
  bob:
    type: agent
    status: active
    pubkeys: []
";
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            yaml.as_bytes(),
        )
        .unwrap();

    let registry = load_registry(&system, Path::new("/project"))
        .unwrap()
        .unwrap();

    let alice = &registry.participants["alice"];
    assert_eq!(alice.display_name.as_deref(), Some("Alice Doe"));
    assert_eq!(alice.status, RegistryParticipantStatus::Active);

    let bob = &registry.participants["bob"];
    assert!(
        bob.display_name.is_none(),
        "bob has no display_name, expected None; got {:?}",
        bob.display_name,
    );
}

#[test]
fn resolve_signing_key_returns_none_in_open_mode() {
    let system = MemorySystem::new();
    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/empty"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    assert!(resolved.resolve_signing_key("eduardo").is_none());
}

#[test]
fn resolve_signing_key_returns_none_for_unregistered_in_strict() {
    let system = MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: strict\n")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    assert!(resolved.resolve_signing_key("stranger").is_none());
}

#[test]
fn resolve_signing_key_returns_key_when_present() {
    let system = MemorySystem::new()
        .with_env("HOME", "/home/eduardo")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            b"identity: eduardo\ntype: human\nmode: strict\nkey: id_ed25519\n",
        )
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let resolved = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();

    let key = resolved.resolve_signing_key("eduardo").unwrap();
    assert!(
        key.ends_with("id_ed25519"),
        "key must resolve through ~/.ssh; got {}",
        key.display(),
    );
}

#[test]
fn resolve_bails_when_strict_identity_has_no_key() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            b"identity: eduardo\nmode: strict\n",
        )
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let err = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("eduardo"),
        "error must name the identity, got: {msg}"
    );
    assert!(
        msg.contains("no signing key"),
        "error must say a signing key is missing, got: {msg}"
    );
    assert!(
        msg.contains("--key"),
        "error must point at --key flag, got: {msg}"
    );
    assert!(
        msg.contains(".remargin.yaml"),
        "error must point at config file key field, got: {msg}"
    );
}

#[test]
fn resolve_bails_when_revoked_identity_in_strict_mode() {
    let system = MemorySystem::new()
        .with_env("HOME", "/home/eduardo")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin.yaml"),
            b"identity: revoked_user\nmode: strict\nkey: id_ed25519\n",
        )
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap();

    let err = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("revoked_user"),
        "error must name the identity, got: {msg}"
    );
    assert!(
        msg.contains("revoked"),
        "error must surface the revocation, got: {msg}"
    );
}

fn realm_with_config(config_yaml: &str) -> MemorySystem {
    MemorySystem::new()
        .with_env("HOME", "/home/eduardo")
        .unwrap()
        .with_file(Path::new("/project/.remargin.yaml"), config_yaml.as_bytes())
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap()
}

fn resolve_with_config(config_yaml: &str, flags: &IdentityFlags) -> anyhow::Result<ResolvedConfig> {
    let system = realm_with_config(config_yaml);
    ResolvedConfig::resolve(&system, Path::new("/project"), flags, None)
}

#[test]
fn resolve_refuses_a_type_the_registry_does_not_give_the_identity() {
    for mode in ["registered", "strict"] {
        let yaml = format!("identity: claude\ntype: human\nmode: {mode}\nkey: id_ed25519\n");
        let err = resolve_with_config(&yaml, &IdentityFlags::default()).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains(
                "\"claude\" is registered as type \"agent\", but the caller's type is \"human\""
            ),
            "{mode}: {msg}"
        );
    }
}

#[test]
fn resolve_refuses_a_manual_type_the_registry_does_not_give_the_identity() {
    let flags = IdentityFlags {
        author_type: Some(AuthorType::Agent),
        identity: Some(String::from("eduardo")),
        ..IdentityFlags::default()
    };
    let err = resolve_with_config("mode: registered\n", &flags).unwrap_err();
    assert!(
        format!("{err}").contains("registered as type \"human\""),
        "{err}"
    );
}

/// With no type its comments would say human.
#[test]
fn resolve_refuses_a_registered_agent_that_declares_no_type() {
    let yaml = "identity: claude\nmode: registered\n";
    let err = resolve_with_config(yaml, &IdentityFlags::default()).unwrap_err();
    assert!(
        format!("{err}").contains("registered as type \"agent\""),
        "{err}"
    );
}

#[test]
fn resolve_accepts_the_registered_type_and_any_type_in_open_mode() {
    for yaml in [
        "identity: claude\ntype: agent\nmode: registered\n",
        "identity: eduardo\nmode: registered\n",
        "identity: claude\ntype: human\nmode: open\n",
    ] {
        resolve_with_config(yaml, &IdentityFlags::default()).unwrap();
    }
}

/// A file's realm decides the mode; the caller's own context takes no part.
#[test]
fn doc_realm_open_replaces_caller_strict_mode() {
    let system = MemorySystem::new()
        .with_file(
            Path::new("/realm/.remargin.yaml"),
            b"mode: open\nidentity: alice\ntype: human\n",
        )
        .unwrap()
        .with_file(Path::new("/realm/file.md"), b"# doc\n")
        .unwrap();

    let caller = ResolvedConfig {
        assets_dir: String::from("assets"),
        author_type: Some(AuthorType::Human),
        identity: Some(String::from("alice")),
        ignore: Vec::new(),
        key_path: None,
        mode: Mode::Strict,
        registry: None,
        registry_source: Arc::new(RegistryFile),
        source_path: None,
        trusted_roots: Vec::new(),
        unrestricted: false,
    };

    let resolved = caller
        .escalate_mode_for_doc(&system, Path::new("/realm/file.md"))
        .unwrap();

    assert_eq!(
        resolved.mode,
        Mode::Open,
        "the file's realm declares open; the caller's stricter context \
         must not replace the realm's mode - realm is the source of truth"
    );
}

#[cfg(feature = "session")]
#[test]
fn session_full_block_parses() {
    let cfg: Config = serde_yaml::from_str(FULL_SESSION_YAML).unwrap();
    let s = cfg.session.as_ref().unwrap();
    assert_eq!(s.loop_duration().unwrap(), Some(Duration::from_secs(30)));
    assert_eq!(
        s.goal.as_deref(),
        Some("process pending work; stop when the sandbox is empty")
    );
    let claude = s.claude.as_ref().unwrap();
    assert_eq!(claude.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(claude.effort.as_deref(), Some("high"));
    let budget = s.budget.as_ref().unwrap();
    assert_eq!(budget.max_turns, Some(20));
}

#[cfg(feature = "session")]
#[test]
fn session_minimal_block_defaults_claude_and_budget_to_none() {
    let cfg: Config = serde_yaml::from_str("session:\n  loop: 5min\n  goal: x\n").unwrap();
    let s = cfg.session.as_ref().unwrap();
    assert_eq!(s.loop_duration().unwrap(), Some(Duration::from_mins(5)));
    assert_eq!(s.goal.as_deref(), Some("x"));
    assert!(s.claude.is_none());
    assert!(s.budget.is_none());
}

#[cfg(feature = "session")]
#[test]
fn session_absent_parses_to_none() {
    let cfg: Config = serde_yaml::from_str("identity: bob\n").unwrap();
    assert!(cfg.session.is_none());
}

#[cfg(feature = "session")]
#[test]
fn session_malformed_loop_is_attributable_error_not_panic() {
    let cfg: Config = serde_yaml::from_str("session:\n  loop: banana\n  goal: x\n").unwrap();
    let err = cfg.session.as_ref().unwrap().loop_duration().unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("banana"),
        "error must name the bad value, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn session_budget_tokens_is_rejected_not_ignored() {
    let err = serde_yaml::from_str::<Config>(
        "session:\n  loop: 30s\n  goal: x\n  budget: { max_turns: 20, tokens: 200000 }\n",
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("tokens"),
        "error must name the rejected field, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn session_budget_omitted_is_none_and_partial_claude_allowed() {
    let cfg: Config =
        serde_yaml::from_str("session:\n  loop: 1h\n  goal: x\n  claude: { effort: high }\n")
            .unwrap();
    let s = cfg.session.as_ref().unwrap();
    assert!(s.budget.is_none());
    assert_eq!(s.loop_duration().unwrap(), Some(Duration::from_hours(1)));
    let claude = s.claude.as_ref().unwrap();
    assert!(claude.model.is_none());
    assert_eq!(claude.effort.as_deref(), Some("high"));
}

#[cfg(feature = "session")]
#[test]
fn sessions_full_manifest_parses() {
    let cfg: Config = serde_yaml::from_str(SESSIONS_MANIFEST_YAML).unwrap();
    let manifest = cfg.sessions.as_ref().unwrap();
    assert_eq!(manifest.default.as_deref(), Some("evaluation"));
    assert_eq!(manifest.sessions.len(), 2);

    let evaluation = &manifest.sessions["evaluation"];
    assert_eq!(evaluation.agents.len(), 2);
    assert_eq!(evaluation.agents[0].path, "./product");
    assert_eq!(evaluation.agents[0].loop_interval.as_deref(), Some("2m"));
    assert!(evaluation.agents[0].goal.is_some());
    assert!(evaluation.agents[1].loop_interval.is_none());
    assert!(evaluation.agents[1].claude.is_none());

    let implementation = &manifest.sessions["implementation"];
    assert_eq!(implementation.agents.len(), 1);
    let entry = &implementation.agents[0];
    assert_eq!(entry.loop_interval.as_deref(), Some("10m"));
    let claude = entry.claude.as_ref().unwrap();
    assert_eq!(claude.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(claude.effort.as_deref(), Some("high"));
    assert_eq!(entry.budget.as_ref().unwrap().max_turns, Some(20));
}

#[cfg(feature = "session")]
#[test]
fn sessions_default_names_undefined_session_fails() {
    let err = serde_yaml::from_str::<Config>(
        "sessions:\n  default: nope\n  a:\n    agents:\n      - path: ./x\n",
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("nope"),
        "error must name the bad default target, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn sessions_session_named_default_is_reserved() {
    let err =
        serde_yaml::from_str::<Config>("sessions:\n  default:\n    agents:\n      - path: ./x\n")
            .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("reserved"),
        "error must flag the reserved `default` key, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn sessions_unknown_key_in_agent_entry_fails() {
    let err = serde_yaml::from_str::<Config>(
        "sessions:\n  a:\n    agents:\n      - path: ./x\n        gaol: typo\n",
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("gaol"),
        "error must name the unknown field, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn sessions_unknown_key_in_session_def_fails() {
    let err = serde_yaml::from_str::<Config>(
        "sessions:\n  a:\n    agents:\n      - path: ./x\n    extra: nope\n",
    )
    .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("extra"),
        "error must name the unknown field, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn session_unknown_key_in_session_block_fails() {
    let err = serde_yaml::from_str::<Config>("session:\n  goal: x\n  lop: 5m\n").unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("lop"),
        "error must name the unknown field, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn session_unknown_key_in_claude_fails() {
    let err =
        serde_yaml::from_str::<Config>("session:\n  goal: x\n  loop: 5m\n  claude: { modle: m }\n")
            .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("modle"),
        "error must name the unknown field, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn sessions_empty_map_fails() {
    let err = serde_yaml::from_str::<Config>("sessions: {}\n").unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("no sessions"),
        "error must flag the empty manifest, got: {msg}"
    );
}

#[cfg(feature = "session")]
#[test]
fn sessions_empty_agents_list_fails() {
    let err = serde_yaml::from_str::<Config>("sessions:\n  a:\n    agents: []\n").unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("empty") && msg.contains("agents"),
        "error must flag the empty agents list, got: {msg}"
    );
}

/// Strict realm whose registry holds one active participant and one revoked one.
fn strict_realm_system() -> MemorySystem {
    MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: strict\n")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap()
        .with_file(Path::new("/project/doc.md"), b"# Doc\n")
        .unwrap()
}

/// A caller whose own context is open mode with no registry, so only the
/// realm of the read target can decide the verdict.
fn read_caller(identity: Option<&str>) -> ResolvedConfig {
    ResolvedConfig {
        assets_dir: String::from("assets"),
        author_type: Some(AuthorType::Human),
        identity: identity.map(String::from),
        ignore: Vec::new(),
        key_path: None,
        mode: Mode::Open,
        registry: None,
        registry_source: Arc::new(RegistryFile),
        source_path: None,
        trusted_roots: Vec::new(),
        unrestricted: false,
    }
}

#[test]
fn read_gate_refuses_anonymous_caller_in_strict_realm() {
    let system = strict_realm_system();
    let anonymous = ResolvedConfig::resolve(
        &system,
        Path::new("/project"),
        &IdentityFlags::default(),
        None,
    )
    .unwrap();
    assert!(
        anonymous.identity.is_none(),
        "the fixture config declares no identity"
    );

    let err = anonymous
        .ensure_can_read(&system, Path::new("/project/doc.md"))
        .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("<anonymous>"),
        "the refusal must name the absent caller, got: {msg}"
    );
    assert!(
        msg.contains("/project/.remargin.yaml"),
        "the refusal must name the config that declared strict mode, got: {msg}"
    );
}

#[test]
fn read_gate_refuses_unregistered_caller_in_strict_realm() {
    let system = strict_realm_system();
    let err = read_caller(Some("stranger"))
        .ensure_can_read(&system, Path::new("/project/doc.md"))
        .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("stranger"),
        "the refusal must name the caller, got: {msg}"
    );
}

#[test]
fn read_gate_refuses_revoked_participant_in_strict_realm() {
    let system = strict_realm_system();
    let err = read_caller(Some("revoked_user"))
        .ensure_can_read(&system, Path::new("/project/doc.md"))
        .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("revoked_user"),
        "the refusal must name the caller, got: {msg}"
    );
}

#[test]
fn read_gate_admits_active_participant_in_strict_realm() {
    let system = strict_realm_system();
    read_caller(Some("eduardo"))
        .ensure_can_read(&system, Path::new("/project/doc.md"))
        .unwrap();
}

#[test]
fn read_gate_admits_anonymous_caller_in_open_and_registered_realms() {
    for mode in ["open", "registered"] {
        let system = MemorySystem::new()
            .with_file(
                Path::new("/project/.remargin.yaml"),
                format!("mode: {mode}\n").as_bytes(),
            )
            .unwrap()
            .with_file(
                Path::new("/project/.remargin-registry.yaml"),
                registry_yaml().as_bytes(),
            )
            .unwrap()
            .with_file(Path::new("/project/doc.md"), b"# Doc\n")
            .unwrap();

        read_caller(None)
            .ensure_can_read(&system, Path::new("/project/doc.md"))
            .unwrap();
    }
}

#[test]
fn read_gate_anchors_a_directory_target_at_itself() {
    let system = MemorySystem::new()
        .with_file(Path::new("/project/.remargin.yaml"), b"mode: open\n")
        .unwrap()
        .with_file(
            Path::new("/project/.remargin-registry.yaml"),
            registry_yaml().as_bytes(),
        )
        .unwrap()
        .with_file(Path::new("/project/open.md"), b"# Open\n")
        .unwrap()
        .with_file(
            Path::new("/project/strict/.remargin.yaml"),
            b"mode: strict\n",
        )
        .unwrap()
        .with_file(Path::new("/project/strict/doc.md"), b"# Doc\n")
        .unwrap();
    let caller = read_caller(None);

    caller
        .ensure_can_read(&system, Path::new("/project/open.md"))
        .unwrap();
    caller
        .ensure_can_read(&system, Path::new("/project/strict"))
        .unwrap_err();
    caller
        .ensure_can_read(&system, Path::new("/project/strict/doc.md"))
        .unwrap_err();
}

#[test]
fn read_gate_caches_one_verdict_per_anchor() {
    let system = strict_realm_system()
        .with_file(Path::new("/project/other.md"), b"# Other\n")
        .unwrap();
    let caller = read_caller(None);

    let mut gate = caller.read_gate();
    assert!(
        !gate.admits(&system, Path::new("/project/doc.md")).unwrap(),
        "the strict realm must refuse the anonymous caller"
    );

    system
        .write(
            Path::new("/project/.remargin.yaml"),
            b"mode: open\n",
            Condition::None,
        )
        .wait()
        .unwrap();

    assert!(
        !gate
            .admits(&system, Path::new("/project/other.md"))
            .unwrap(),
        "a sibling file shares the anchor, so the cached verdict stands"
    );
    assert!(
        caller
            .read_gate()
            .admits(&system, Path::new("/project/other.md"))
            .unwrap(),
        "a fresh gate must re-resolve the now-open realm"
    );
}
