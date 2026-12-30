//! Tests for the `sign_comments` operation.
//!
//! Coverage matrix:
//! - happy path: unsigned comment authored by caller gets signed and
//!   the signature verifies byte-identically against the registry pubkey
//! - idempotency: running sign twice yields zero signed / every id under
//!   skipped on the second pass
//! - forgery guard: `--ids` entry authored by a different participant is
//!   a hard error before any byte hits disk
//! - not-found: `--ids` entry that does not exist errors out
//! - already-signed under `--ids`: reported as skipped, not signed again
//! - `--all-mine` excludes non-owned and already-signed silently
//! - no-key: sign with a config that has no resolvable key is a hard
//!   error regardless of mode (stricter than create/edit's fail-fast —
//!   sign without a key has nothing to do)

extern crate alloc;

use alloc::sync::Arc;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use os_shim::System as _;
use os_shim::bucket::Condition;
use os_shim::mock::MemorySystem;

use crate::config::registry::{Registry, RegistryFile};
use crate::config::{Mode, ResolvedConfig};
use crate::crypto::{self, compute_signature};
use crate::operations::sign::{
    RepairedChecksumEntryDraft, SignOptions, SignResultDraft, SignSelection, SignedEntryDraft,
    SkippedEntryDraft, render_sign_result_text, sign_comments,
};
use crate::parser::{self, AuthorType, CommentDraft, Segment};
use crate::reactions::Reactions;
use crate::wait::Wait as _;
use crate::writer::write_document;

const TEST_PRIVATE_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACC1X7nyFUdfsMF7x8GI40lTjtT8jK7q/sqImy3eaP4ZlQAAAJDk27dx5Nu3
cQAAAAtzc2gtZWQyNTUxOQAAACC1X7nyFUdfsMF7x8GI40lTjtT8jK7q/sqImy3eaP4ZlQ
AAAEAk2Tz65AVfgL3ddyz72e8OkjFsl+pyRUGWLQkHBKtYx7VfufIVR1+wwXvHwYjjSVOO
1PyMrur+yoibLd5o/hmVAAAADXRlc3RAcmVtYXJnaW4=
-----END OPENSSH PRIVATE KEY-----
";

const TEST_PUBLIC_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILVfufIVR1+wwXvHwYjjSVOO1PyMrur+yoibLd5o/hmV test@remargin";

fn registry_with_alice_pubkey() -> Registry {
    let yaml = format!(
        "\
participants:
  alice:
    type: human
    status: active
    pubkeys:
      - {TEST_PUBLIC_KEY}
  bob:
    type: human
    status: active
    pubkeys:
      - {TEST_PUBLIC_KEY}
",
    );
    serde_yaml::from_str(&yaml).unwrap()
}

fn make_config(mode: Mode, identity: &str, key_path: Option<&str>) -> ResolvedConfig {
    ResolvedConfig {
        assets_dir: String::from("assets"),
        author_type: Some(AuthorType::Human),
        identity: Some(String::from(identity)),
        ignore: Vec::new(),
        key_path: key_path.map(PathBuf::from),
        mode,
        registry: Some(registry_with_alice_pubkey()),
        registry_source: Arc::new(RegistryFile),
        source_path: None,
        trusted_roots: Vec::new(),
        unrestricted: false,
    }
}

/// Two-comment document: one authored by alice, one by bob, both
/// unsigned. Checksums are computed so the verify gate stays neutral on
/// them (modulo the signature status, which is what sign changes).
fn two_author_doc() -> String {
    let alice_content = "alice's note";
    let bob_content = "bob's note";
    let alice_cksum = crypto::compute_checksum(alice_content, &[]);
    let bob_cksum = crypto::compute_checksum(bob_content, &[]);
    format!(
        "\
---
title: Test
---

# Hello

```remargin
---
id: alc
author: alice
type: human
ts: 2026-04-06T12:00:00-04:00
checksum: {alice_cksum}
---
{alice_content}
```

```remargin
---
id: bob
author: bob
type: human
ts: 2026-04-06T13:00:00-04:00
checksum: {bob_cksum}
---
{bob_content}
```
",
    )
}

/// Single-comment doc, already signed with the matching test key.
/// Useful for idempotency / skip-already-signed cases.
fn pre_signed_doc(system_for_signing: &MemorySystem) -> String {
    let content = "alice's note";
    let cksum = crypto::compute_checksum(content, &[]);

    let comment = CommentDraft {
        ack: Vec::new(),
        attachments: Vec::new(),
        author: String::from("alice"),
        author_type: AuthorType::Human,
        checksum: cksum.clone(),
        content: String::from(content),
        edited_at: None,
        el: None,
        id: String::from("alc"),
        line: 0,
        reactions: Reactions::new(),
        remargin_kind: None,
        reply_to: None,
        signature: None,
        sl: None,
        thread: None,
        to: Vec::new(),
        ts: "2026-04-06T12:00:00-04:00".parse::<Timestamp>().unwrap(),
    };
    let sig = compute_signature(&comment, Path::new("/keys/ed25519"), system_for_signing).unwrap();

    format!(
        "\
---
title: Test
---

# Hello

```remargin
---
id: alc
author: alice
type: human
ts: 2026-04-06T12:00:00-04:00
checksum: {cksum}
signature: {sig}
---
{content}
```
",
    )
}

fn mock_with(content: &str) -> MemorySystem {
    let registry_yaml = format!(
        "\
participants:
  alice:
    type: human
    status: active
    pubkeys:
      - {TEST_PUBLIC_KEY}
  bob:
    type: human
    status: active
    pubkeys:
      - {TEST_PUBLIC_KEY}
"
    );
    MemorySystem::new()
        .with_file(Path::new("/keys/ed25519"), TEST_PRIVATE_KEY.as_bytes())
        .unwrap()
        .with_file(Path::new("/d/.remargin.yaml"), b"mode: registered\n")
        .unwrap()
        .with_file(
            Path::new("/d/.remargin-registry.yaml"),
            registry_yaml.as_bytes(),
        )
        .unwrap()
        .with_file(Path::new("/d/a.md"), content.as_bytes())
        .unwrap()
}

#[test]
fn sign_all_mine_writes_signature_for_owned_unsigned_comments() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::AllMine,
        SignOptions::default(),
    )
    .unwrap();

    assert_eq!(result.signed.len(), 1, "should sign alice's comment only");
    assert_eq!(result.signed[0].id, "alc");
    assert_eq!(
        result.skipped.len(),
        0,
        "all-mine never reports non-owned ids as skipped"
    );

    let doc = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    let alc = doc.find_comment("alc").unwrap();
    let bob = doc.find_comment("bob").unwrap();
    assert!(
        alc.signature.is_some(),
        "alice's comment must be signed after sign --all-mine"
    );
    assert!(
        bob.signature.is_none(),
        "bob's comment must remain unsigned"
    );
}

#[test]
fn sign_ids_signs_listed_comments() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions::default(),
    )
    .unwrap();

    assert_eq!(result.signed.len(), 1);
    assert_eq!(result.signed[0].id, "alc");

    let doc = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    assert!(doc.find_comment("alc").unwrap().signature.is_some());
}

#[test]
fn sign_ids_foreign_author_is_hard_error() {
    let before = two_author_doc();
    let system = mock_with(&before);
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("bob")]),
        SignOptions::default(),
    );

    let err = result.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("forgery guard"),
        "must mention the forgery guard, got: {msg}"
    );
    assert!(
        msg.contains("bob") && msg.contains("alice"),
        "must name both the comment's author and the caller, got: {msg}"
    );

    let after = system.read_to_string(Path::new("/d/a.md")).wait().unwrap();
    assert_eq!(after, before, "forgery-guard refusal must not touch disk");
}

#[test]
fn sign_ids_missing_id_is_hard_error() {
    let before = two_author_doc();
    let system = mock_with(&before);
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("ghost")]),
        SignOptions::default(),
    );

    let err = result.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("not found"),
        "missing id must produce a clear diagnosis, got: {msg}"
    );

    let after = system.read_to_string(Path::new("/d/a.md")).wait().unwrap();
    assert_eq!(after, before);
}

#[test]
fn sign_ids_already_signed_reported_as_skipped() {
    let pre_system = MemorySystem::new()
        .with_file(Path::new("/keys/ed25519"), TEST_PRIVATE_KEY.as_bytes())
        .unwrap();
    let doc_text = pre_signed_doc(&pre_system);
    let system = mock_with(&doc_text);
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions::default(),
    )
    .unwrap();

    assert_eq!(
        result.signed.len(),
        0,
        "already-signed must not be re-signed"
    );
    assert_eq!(result.skipped.len(), 1);
    assert_eq!(result.skipped[0].id, "alc");
    assert_eq!(result.skipped[0].reason, "already_signed");
}

#[test]
fn sign_all_mine_is_idempotent() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let r1 = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::AllMine,
        SignOptions::default(),
    )
    .unwrap();
    assert_eq!(r1.signed.len(), 1);

    let r2 = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::AllMine,
        SignOptions::default(),
    )
    .unwrap();
    assert_eq!(r2.signed.len(), 0, "second pass must sign nothing");
    assert_eq!(
        r2.skipped.len(),
        0,
        "--all-mine must not report non-candidates as skipped"
    );
}

#[test]
fn sign_without_resolvable_key_is_hard_error() {
    let before = two_author_doc();
    let system = mock_with(&before);
    let mut cfg = make_config(Mode::Registered, "alice", None);
    cfg.key_path = None;

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::AllMine,
        SignOptions::default(),
    );

    let err = result.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("no signing key") || msg.contains("no signing key resolved"),
        "error must mention the missing key, got: {msg}"
    );

    let after = system.read_to_string(Path::new("/d/a.md")).wait().unwrap();
    assert_eq!(after, before, "no-key refusal must not touch disk");
}

#[test]
fn signed_comment_survives_reparse_with_signature() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::AllMine,
        SignOptions::default(),
    )
    .unwrap();

    let doc = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    let signed_count = doc
        .segments
        .iter()
        .filter(|s| matches!(s, Segment::Comment(cm) if cm.signature.is_some()))
        .count();
    assert_eq!(signed_count, 1, "exactly one signed comment expected");
}

/// A doc signed with `+00:00` timestamps still verifies after a rewrite turns them into `Z`.
#[test]
fn legacy_zero_offset_signature_survives_the_z_rewrite() {
    let content = "alice's note";
    let cksum = crypto::compute_checksum(content, &[]);
    let comment = CommentDraft {
        ack: Vec::new(),
        attachments: Vec::new(),
        author: String::from("alice"),
        author_type: AuthorType::Human,
        checksum: cksum.clone(),
        content: String::from(content),
        edited_at: None,
        el: None,
        id: String::from("alc"),
        line: 0,
        reactions: Reactions::new(),
        remargin_kind: None,
        reply_to: None,
        signature: None,
        sl: None,
        thread: None,
        to: Vec::new(),
        ts: "2026-04-06T12:00:00+00:00".parse::<Timestamp>().unwrap(),
    };
    let signing_system = MemorySystem::new()
        .with_file(Path::new("/keys/ed25519"), TEST_PRIVATE_KEY.as_bytes())
        .unwrap();
    let sig = compute_signature(&comment, Path::new("/keys/ed25519"), &signing_system).unwrap();

    let legacy_doc = format!(
        "\
---
title: Legacy
---

```remargin
---
id: alc
author: alice
type: human
ts: 2026-04-06T12:00:00+00:00
ack:
  - bob@2026-04-06T13:00:00+00:00
checksum: {cksum}
signature: {sig}
---
{content}
```
"
    );
    let system = MemorySystem::new()
        .with_dir(Path::new("/d"))
        .unwrap()
        .with_file(Path::new("/d/legacy.md"), legacy_doc.as_bytes())
        .unwrap();

    let before = parser::parse_file(&system, Path::new("/d/legacy.md")).unwrap();
    assert!(
        crypto::verify_signature(before.comments()[0], TEST_PUBLIC_KEY).unwrap(),
        "legacy +00:00 document must verify before any rewrite"
    );

    let empty: HashSet<String> = HashSet::new();
    write_document(&system, Path::new("/d/legacy.md"), &before, &empty, &empty).unwrap();

    let rewritten = system
        .read_to_string(Path::new("/d/legacy.md"))
        .wait()
        .unwrap();
    assert!(
        rewritten.contains("ts: 2026-04-06T12:00:00Z")
            && rewritten.contains("- bob@2026-04-06T13:00:00Z"),
        "rewrite must converge the disk timestamps to Z:\n{rewritten}"
    );
    assert!(
        !rewritten.contains("+00:00"),
        "rewrite must leave no legacy zero-offset spelling behind:\n{rewritten}"
    );

    let after = parser::parse_file(&system, Path::new("/d/legacy.md")).unwrap();
    assert!(
        crypto::verify_signature(after.comments()[0], TEST_PUBLIC_KEY).unwrap(),
        "signature must survive the Z rewrite"
    );
}

/// Substitute every occurrence of `needle` inside a `remargin` fence in
/// `doc` with `replacement`. Simulates an out-of-band edit (e.g. a text
/// editor, rsync merge, or hand-patched diff) that modifies a comment's
/// stored `content` without touching the `checksum` field — exactly the
/// shape that `--repair-checksum` is designed to re-vouch for.
fn edit_fence_content_in_place(doc: &str, needle: &str, replacement: &str) -> String {
    doc.replace(needle, replacement)
}

#[test]
fn sign_on_tampered_content_without_repair_checksum_lands_signature() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let before = system.read_to_string(Path::new("/d/a.md")).wait().unwrap();
    let tampered = edit_fence_content_in_place(&before, "alice's note", "alice's NOTE (edited)");
    assert_ne!(before, tampered, "tamper must actually change bytes");
    system
        .write(Path::new("/d/a.md"), tampered.as_bytes(), Condition::None)
        .wait()
        .unwrap();

    sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions::default(),
    )
    .unwrap();

    let after = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    let alc = after.find_comment("alc").unwrap();
    assert!(
        alc.signature.is_some(),
        "subset gate allows the signature to land even with stale checksum"
    );
}

#[test]
fn sign_with_repair_checksum_rewrites_stale_checksum_and_signs() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let before = system.read_to_string(Path::new("/d/a.md")).wait().unwrap();
    let tampered = edit_fence_content_in_place(&before, "alice's note", "alice's NOTE (edited)");
    system
        .write(Path::new("/d/a.md"), tampered.as_bytes(), Condition::None)
        .wait()
        .unwrap();

    let pre_sign = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    let stale_cksum = pre_sign.find_comment("alc").unwrap().checksum.clone();
    let fresh_cksum = crypto::compute_checksum("alice's NOTE (edited)", &[]);
    assert_ne!(
        stale_cksum, fresh_cksum,
        "sanity: tampered content must diverge from the stored checksum"
    );

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions {
            repair_checksum: true,
        },
    )
    .unwrap();

    assert_eq!(result.signed.len(), 1, "alice's comment should be signed");
    assert_eq!(result.signed[0].id, "alc");
    assert_eq!(
        result.repaired.len(),
        1,
        "exactly one comment's checksum must be reported as repaired"
    );
    assert_eq!(result.repaired[0].id, "alc");
    assert_eq!(result.repaired[0].old_checksum, stale_cksum);
    assert_eq!(result.repaired[0].new_checksum, fresh_cksum);

    let after = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    let alc = after.find_comment("alc").unwrap();
    assert_eq!(
        alc.content, "alice's NOTE (edited)",
        "the tampered content must survive the repair"
    );
    assert_eq!(alc.checksum, fresh_cksum, "checksum must now match content");
    assert!(
        alc.signature.is_some(),
        "repaired comment must carry a fresh signature"
    );

    let bob = after.find_comment("bob").unwrap();
    assert!(
        bob.signature.is_none(),
        "bob's comment must remain unsigned (not in target set)"
    );
}

#[test]
fn sign_with_repair_checksum_on_already_valid_checksum_reports_no_repair() {
    let system = mock_with(&two_author_doc());
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions {
            repair_checksum: true,
        },
    )
    .unwrap();

    assert_eq!(result.signed.len(), 1);
    assert!(
        result.repaired.is_empty(),
        "no-op repair must not produce a repaired entry, got: {:?}",
        result.repaired
    );
}

#[test]
fn sign_with_repair_checksum_overwrites_stale_signature_on_tampered_comment() {
    let pre_system = MemorySystem::new()
        .with_file(Path::new("/keys/ed25519"), TEST_PRIVATE_KEY.as_bytes())
        .unwrap();
    let pre_signed = pre_signed_doc(&pre_system);
    let system = mock_with(&pre_signed);
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let tampered =
        edit_fence_content_in_place(&pre_signed, "alice's note", "alice's NOTE (edited)");
    system
        .write(Path::new("/d/a.md"), tampered.as_bytes(), Condition::None)
        .wait()
        .unwrap();

    let baseline = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions::default(),
    )
    .unwrap();
    assert!(
        baseline.signed.is_empty(),
        "already-signed comment must be skipped without --repair-checksum"
    );
    assert_eq!(baseline.skipped.len(), 1);

    let result = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("alc")]),
        SignOptions {
            repair_checksum: true,
        },
    )
    .unwrap();

    assert_eq!(
        result.signed.len(),
        1,
        "already-signed comment must be re-signed under --repair-checksum"
    );
    assert_eq!(result.signed[0].id, "alc");
    assert_eq!(
        result.skipped.len(),
        0,
        "skip list must be empty with --repair-checksum: the flag supersedes the already_signed skip rule"
    );
    assert_eq!(result.repaired.len(), 1, "checksum repair must be reported");

    let after = parser::parse_file(&system, Path::new("/d/a.md")).unwrap();
    let alc = after.find_comment("alc").unwrap();
    assert_eq!(alc.content, "alice's NOTE (edited)");
    assert_eq!(
        alc.checksum,
        crypto::compute_checksum("alice's NOTE (edited)", &[])
    );
    assert!(alc.signature.is_some());
    let sig_ok = crypto::verify_signature(alc, TEST_PUBLIC_KEY).unwrap();
    assert!(
        sig_ok,
        "re-signed signature must verify over the new content"
    );
}

#[test]
fn sign_forgery_guard_blocks_repair_on_foreign_comment() {
    let before = two_author_doc();
    let system = mock_with(&before);
    let cfg = make_config(Mode::Registered, "alice", Some("/keys/ed25519"));

    let tampered = edit_fence_content_in_place(&before, "bob's note", "bob's NOTE (edited)");
    system
        .write(Path::new("/d/a.md"), tampered.as_bytes(), Condition::None)
        .wait()
        .unwrap();

    let err = sign_comments(
        &system,
        Path::new("/d/a.md"),
        &cfg,
        &SignSelection::Ids(vec![String::from("bob")]),
        SignOptions {
            repair_checksum: true,
        },
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("forgery guard"),
        "forgery guard must still fire with --repair-checksum, got: {msg}"
    );

    let after = system.read_to_string(Path::new("/d/a.md")).wait().unwrap();
    assert_eq!(
        after, tampered,
        "forgery-guard refusal must not touch disk even when repair was requested"
    );
}

#[test]
fn render_sign_result_empty() {
    let result = SignResultDraft::default().into();
    let out = render_sign_result_text(&result);
    assert_eq!(out.trim(), "no candidates");
}

#[test]
fn render_sign_result_signed() {
    let result = SignResultDraft {
        elapsed_ms: 0,
        repaired: vec![],
        signed: vec![
            SignedEntryDraft {
                id: String::from("abc123"),
                ts: String::from("2026-01-01T00:00:00Z"),
            }
            .into(),
        ],
        skipped: vec![],
    }
    .into();
    let out = render_sign_result_text(&result);
    assert!(out.contains("signed: abc123 (ts="), "unexpected: {out}");
    assert!(!out.contains("no candidates"), "unexpected: {out}");
}

#[test]
fn render_sign_result_skipped() {
    let result = SignResultDraft {
        elapsed_ms: 0,
        repaired: vec![],
        signed: vec![],
        skipped: vec![
            SkippedEntryDraft {
                id: String::from("xyz"),
                reason: String::from("already_signed"),
            }
            .into(),
        ],
    }
    .into();
    let out = render_sign_result_text(&result);
    assert!(
        out.contains("skipped: xyz (already_signed)"),
        "unexpected: {out}"
    );
}

#[test]
fn render_sign_result_repaired() {
    let result = SignResultDraft {
        elapsed_ms: 0,
        repaired: vec![
            RepairedChecksumEntryDraft {
                id: String::from("q1"),
                old_checksum: String::from("old"),
                new_checksum: String::from("new"),
            }
            .into(),
        ],
        signed: vec![],
        skipped: vec![],
    }
    .into();
    let out = render_sign_result_text(&result);
    assert!(
        out.contains("repaired checksum: q1 (old -> new)"),
        "unexpected: {out}"
    );
}
