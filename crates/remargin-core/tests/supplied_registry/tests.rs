//! Every operation over a strict realm, with the registry in a file and in the accounts of a
//! program.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Result, bail};
use os_shim::System;
use os_shim::bucket::Condition;
use os_shim::mock::MemorySystem;
use remargin_core::activity::gather_activity;
use remargin_core::config::identity::{IdentityFlags, resolve_identity_report};
use remargin_core::config::registry::{
    Registry, RegistryFile, RegistryParticipant, RegistryParticipantStatus, RegistrySource,
};
use remargin_core::config::{Mode, ResolvedConfig, load_registry};
use remargin_core::document::{self, WriteOptions};
use remargin_core::linter::lint_doc;
use remargin_core::mcp::handlers::Server;
use remargin_core::mcp::host::process_request;
use remargin_core::operations::batch::{BatchCommentOp, batch_comment};
use remargin_core::operations::cp::{CpArgs, cp};
use remargin_core::operations::mv::{MvArgs, mv};
use remargin_core::operations::plan::{PlanRequest, PurgeDirFileOutcome, dispatch};
use remargin_core::operations::projections::{ProjectBatchOp, ProjectCommentParams};
use remargin_core::operations::purge::{purge, purge_dir};
use remargin_core::operations::replace::{ReplaceOptions, replace};
use remargin_core::operations::sandbox::{SandboxBulkResult, add_to_files, remove_from_files};
use remargin_core::operations::sign::{SignOptions, SignSelection, sign_comments};
use remargin_core::operations::verify::{SignatureStatus, verify_and_refresh};
use remargin_core::operations::{
    CreateCommentParams, ack_comments, create_comment, delete_comments, edit_comment, prompt, react,
};
use remargin_core::parser::AuthorType;
use remargin_core::wait::Wait as _;
use remargin_core::writer::InsertPosition;
use serde_json::{Value, json};

const BASE: &str = "/brain";
const DOC: &str = "/brain/a.md";
const MARIA: &str = "maria_perez_agent";
const JUAN: &str = "juan_lora_agent";
const REGISTRY: &str = "/brain/.remargin-registry.yaml";
const REFUSAL: &str =
    "the registry of this realm is supplied by a program, and this command cannot read it";

const PRIVATE_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACC1X7nyFUdfsMF7x8GI40lTjtT8jK7q/sqImy3eaP4ZlQAAAJDk27dx5Nu3
cQAAAAtzc2gtZWQyNTUxOQAAACC1X7nyFUdfsMF7x8GI40lTjtT8jK7q/sqImy3eaP4ZlQ
AAAEAk2Tz65AVfgL3ddyz72e8OkjFsl+pyRUGWLQkHBKtYx7VfufIVR1+wwXvHwYjjSVOO
1PyMrur+yoibLd5o/hmVAAAADXRlc3RAcmVtYXJnaW4=
-----END OPENSSH PRIVATE KEY-----
";
const PUBLIC_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILVfufIVR1+wwXvHwYjjSVOO1PyMrur+yoibLd5o/hmV test";
const OTHER_PUBLIC_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA test";

/// The accounts of an application; `None` is a database that does not answer.
#[derive(Debug, Default)]
struct Accounts(Mutex<Option<BTreeMap<String, RegistryParticipant>>>);

impl Accounts {
    fn change(&self, change: impl FnOnce(&mut Option<BTreeMap<String, RegistryParticipant>>)) {
        change(&mut self.0.lock().unwrap());
    }

    fn of(people: &[&str]) -> Arc<Self> {
        let accounts = people
            .iter()
            .map(|id| ((*id).to_owned(), participant(PUBLIC_KEY)))
            .collect();
        Arc::new(Self(Mutex::new(Some(accounts))))
    }
}

impl RegistrySource for Accounts {
    fn registry(&self, _system: &dyn System, _start_dir: &Path) -> Result<Option<Registry>> {
        match self.0.lock().as_deref() {
            Ok(Some(accounts)) => Ok(Some(Registry::new(accounts.clone()))),
            _ => bail!("the accounts do not answer"),
        }
    }
}

/// How a participant leaves the registry.
#[derive(Debug, Clone, Copy)]
enum Leave {
    Removed,
    Revoked,
}

type Operation = fn(&MemorySystem, &ResolvedConfig, &str) -> Result<()>;

fn shared(accounts: &Arc<Accounts>) -> Arc<dyn RegistrySource> {
    Arc::<Accounts>::clone(accounts)
}

fn participant(key: &str) -> RegistryParticipant {
    RegistryParticipant::active(&AuthorType::Agent, vec![key.to_owned()])
}

fn flags_for(identity: &str) -> IdentityFlags {
    let mut flags = IdentityFlags::default();
    flags.identity = Some(identity.to_owned());
    flags.author_type = Some(AuthorType::Agent);
    flags.key = Some("/keys/maria".to_owned());
    flags
}

fn file_yaml(id: &str, status: &str) -> String {
    format!(
        "participants:\n  {id}:\n    type: agent\n    status: {status}\n    pubkeys:\n      - {PUBLIC_KEY}\n"
    )
}

fn put(system: &MemorySystem, path: &str, content: &str) {
    system
        .write(Path::new(path), content.as_bytes(), Condition::None)
        .wait()
        .unwrap();
}

fn realm(mode: &str) -> MemorySystem {
    let files = [
        ("/keys/maria", PRIVATE_KEY),
        ("/brain/.remargin.yaml", &format!("mode: {mode}\n")),
        (DOC, "# A\n\nneedle\n"),
        ("/brain/plain.md", "# Plain\n"),
        ("/brain/note.txt", "hello\n"),
        ("/brain/sub/inner.md", "# Inner\n"),
        (
            "/brain/sub/.remargin.yaml",
            "system_prompt:\n  name: x\n  prompt: y\n",
        ),
        ("/tmp/pic.png", "pixels"),
    ];
    files.iter().fold(MemorySystem::new(), |system, file| {
        system.with_file(file.0, file.1.as_bytes()).unwrap()
    })
}

fn resolve(
    system: &MemorySystem,
    identity: &str,
    source: Arc<dyn RegistrySource>,
) -> Result<ResolvedConfig> {
    ResolvedConfig::resolve_with_registry(
        system,
        Path::new(BASE),
        &flags_for(identity),
        None,
        source,
    )
}

/// One comment with an attachment, written by the caller of `config`.
fn seed_comment(system: &MemorySystem, config: &ResolvedConfig) -> String {
    let attachments = [PathBuf::from("/tmp/pic.png")];
    let mut params = CreateCommentParams::new("A note.", &InsertPosition::Append);
    params.attachments = &attachments;
    create_comment(system, Path::new(DOC), config, &params).unwrap()
}

fn tree(system: &MemorySystem) -> BTreeMap<PathBuf, Vec<u8>> {
    system
        .walk_dir(Path::new(BASE), false, true)
        .wait()
        .unwrap()
        .into_iter()
        .filter(|entry| entry.is_file && entry.path != Path::new(REGISTRY))
        .map(|entry| {
            let content = system.read_to_string(&entry.path).wait().unwrap();
            (entry.path, content.into_bytes())
        })
        .collect()
}

fn all_of(result: &SandboxBulkResult) -> Result<()> {
    match result.failed.first() {
        Some(failure) => bail!("{}", failure.reason),
        None => Ok(()),
    }
}

fn write_as(
    system: &MemorySystem,
    config: &ResolvedConfig,
    path: &str,
    content: &str,
    options: WriteOptions,
) -> Result<()> {
    document::write(
        system,
        Path::new(BASE),
        Path::new(path),
        content,
        config,
        options,
    )?;
    Ok(())
}

/// Every operation that changes a file, each of which an active participant can carry out.
fn writes() -> Vec<(&'static str, Operation)> {
    vec![
        ("ack", |system, config, id| {
            ack_comments(system, Path::new(DOC), config, &[id], false)
        }),
        ("batch", |system, config, _id| {
            let ops = [BatchCommentOp::new("More.".to_owned())];
            batch_comment(system, Path::new(DOC), config, &ops).map(drop)
        }),
        ("comment", |system, config, _id| {
            let params = CreateCommentParams::new("More.", &InsertPosition::Append);
            create_comment(system, Path::new(DOC), config, &params).map(drop)
        }),
        ("cp", |system, config, _id| {
            let args = CpArgs::new("plain.md".into(), "copy.md".into());
            cp(system, Path::new(BASE), config, &args).map(drop)
        }),
        ("delete", |system, config, id| {
            delete_comments(system, Path::new(DOC), config, &[id])
        }),
        ("edit", |system, config, id| {
            edit_comment(system, Path::new(DOC), config, id, "Changed.", None)
        }),
        ("mv", |system, config, _id| {
            let args = MvArgs::new("plain.md".into(), "moved.md".into());
            mv(system, Path::new(BASE), config, &args).map(drop)
        }),
        ("mv a folder", |system, config, _id| {
            let args = MvArgs::new("sub".into(), "moved".into());
            mv(system, Path::new(BASE), config, &args).map(drop)
        }),
        ("prompt delete", |system, config, _id| {
            prompt::delete(system, Path::new("/brain/sub"), config).map(drop)
        }),
        ("prompt set", |system, config, _id| {
            prompt::set(system, Path::new(BASE), None, "Be kind.", None, config).map(drop)
        }),
        ("purge", |system, config, _id| {
            purge(system, Path::new(DOC), config).map(drop)
        }),
        ("purge a folder", |system, config, _id| {
            let result = purge_dir(system, Path::new(BASE), config)?;
            match result.failed.first() {
                Some(failure) => bail!("{}", failure.reason),
                None => Ok(()),
            }
        }),
        ("react", |system, config, id| {
            react(system, Path::new(DOC), config, id, "+1", false)
        }),
        ("replace", |system, config, _id| {
            let options = ReplaceOptions::new("needle".to_owned(), "thread".to_owned());
            let report = replace(system, Path::new(BASE), Path::new("a.md"), &options, config)?;
            match report.files.iter().find_map(|file| file.error.as_deref()) {
                Some(error) => bail!("{error}"),
                None => Ok(()),
            }
        }),
        ("rm", |system, config, _id| {
            document::rm(system, Path::new(BASE), Path::new("plain.md"), config).map(drop)
        }),
        ("rm a folder", |system, config, _id| {
            document::rm(system, Path::new(BASE), Path::new("sub"), config).map(drop)
        }),
        ("sandbox add", |system, config, _id| {
            all_of(&add_to_files(system, &[DOC.into()], MARIA, config)?)
        }),
        ("sandbox remove", |system, config, _id| {
            all_of(&remove_from_files(system, &[DOC.into()], MARIA, config)?)
        }),
        ("sign", |system, config, _id| {
            let mine = SignSelection::AllMine;
            sign_comments(
                system,
                Path::new(DOC),
                config,
                &mine,
                SignOptions::default(),
            )
            .map(drop)
        }),
        ("write", |system, config, _id| {
            write_as(system, config, "plain.md", "# New\n", WriteOptions::new())
        }),
        ("write a new file", |system, config, _id| {
            let options = WriteOptions::new().create(true);
            write_as(system, config, "deep/new.md", "# New\n", options)
        }),
        ("write binary", |system, config, _id| {
            let options = WriteOptions::new().binary(true).create(true);
            write_as(system, config, "pic.png", "cGl4ZWxz", options)
        }),
        ("write raw", |system, config, _id| {
            let options = WriteOptions::new().raw(true);
            write_as(system, config, "note.txt", "bye\n", options)
        }),
        ("write text", |system, config, _id| {
            write_as(system, config, "note.txt", "bye\n", WriteOptions::new())
        }),
    ]
}

fn plans(id: &str) -> Vec<PlanRequest<'_>> {
    let doc = PathBuf::from(DOC);
    vec![
        PlanRequest::Ack {
            path: doc.clone(),
            ids: vec![id.to_owned()],
            remove: false,
        },
        PlanRequest::Batch {
            path: doc.clone(),
            ops: vec![ProjectBatchOp::new("More.".to_owned())],
        },
        PlanRequest::Comment {
            path: doc.clone(),
            params: ProjectCommentParams::new("More.", &InsertPosition::Append),
        },
        PlanRequest::Cp {
            src: "plain.md".into(),
            dst: "copy.md".into(),
            force: false,
        },
        PlanRequest::Delete {
            path: doc.clone(),
            ids: vec![id.to_owned()],
        },
        PlanRequest::Edit {
            path: doc.clone(),
            id,
            content: "Changed.",
        },
        PlanRequest::Mv {
            src: "plain.md".into(),
            dst: "moved.md".into(),
            force: false,
        },
        PlanRequest::Purge {
            path: doc.clone(),
            recursive: false,
        },
        PlanRequest::Purge {
            path: BASE.into(),
            recursive: true,
        },
        PlanRequest::React {
            path: doc.clone(),
            id,
            emoji: "+1",
            remove: false,
        },
        PlanRequest::SandboxAdd { path: doc.clone() },
        PlanRequest::SandboxRemove { path: doc.clone() },
        PlanRequest::Sign {
            path: doc,
            selection: SignSelection::AllMine,
        },
        PlanRequest::Write {
            path: "plain.md".into(),
            content: "# New\n",
            opts: WriteOptions::new(),
        },
    ]
}

fn call(system: &MemorySystem, config: &ResolvedConfig, tool: &str, arguments: &Value) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1_i32,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    let answer = process_request(
        &Server::new(),
        system,
        Path::new(BASE),
        config.clone(),
        &request.to_string(),
    )
    .unwrap()
    .unwrap();
    serde_json::from_str(&answer).unwrap()
}

#[test]
fn a_supplied_participant_reads_and_writes_with_no_registry_file() {
    let system = realm("strict");
    let config = resolve(&system, MARIA, Accounts::of(&[MARIA])).unwrap();
    config.ensure_can_read(&system, Path::new(DOC)).unwrap();
    write_as(
        &system,
        &config,
        "new.md",
        "# New\n",
        WriteOptions::new().create(true),
    )
    .unwrap();
    let written = system
        .read_to_string(Path::new("/brain/new.md"))
        .wait()
        .unwrap();
    assert!(written.contains("author: maria_perez_agent"), "{written}");
}

#[test]
fn a_stranger_is_refused_with_the_message_of_the_file() {
    let system = realm("strict");
    let err = resolve(&system, JUAN, Accounts::of(&[MARIA])).unwrap_err();
    assert_eq!(
        err.to_string(),
        "\"juan_lora_agent\" is not in the registry (mode: Strict)"
    );
}

#[test]
fn the_supplied_registry_governs_a_realm_that_also_holds_a_file() {
    let system = realm("strict");
    put(&system, REGISTRY, &file_yaml(JUAN, "active"));
    let accounts = Accounts::of(&[MARIA]);
    resolve(&system, MARIA, shared(&accounts))
        .unwrap()
        .ensure_can_read(&system, Path::new(DOC))
        .unwrap();
    resolve(&system, JUAN, accounts).unwrap_err();
}

#[test]
fn an_error_of_the_source_fails_every_operation_with_that_error() {
    let system = realm("strict");
    let accounts = Accounts::of(&[MARIA]);
    let config = resolve(&system, MARIA, shared(&accounts)).unwrap();
    let id = seed_comment(&system, &config);
    accounts.change(|people| *people = None);

    let doc = Path::new(DOC);
    let mut errors = vec![
        ("resolve", resolve(&system, MARIA, shared(&accounts)).err()),
        ("read", config.ensure_can_read(&system, doc).err()),
        ("lint", lint_doc(&system, doc, &config).err()),
        (
            "verify",
            verify_and_refresh(&system, doc, &config).map(drop).err(),
        ),
        (
            "activity",
            gather_activity(&system, Path::new(BASE), None, &config)
                .map(drop)
                .err(),
        ),
        (
            "whoami",
            resolve_identity_report(
                &system,
                Path::new(BASE),
                &IdentityFlags::default(),
                accounts,
            )
            .map(drop)
            .err(),
        ),
    ];
    for (name, operation) in writes() {
        errors.push((name, operation(&system, &config, &id).err()));
    }
    for (name, error) in errors {
        let text = format!("{:#}", error.unwrap());
        assert!(
            text.contains("the accounts do not answer"),
            "{name}: {text}"
        );
    }
}

#[test]
fn someone_who_leaves_the_source_no_longer_reads_with_the_same_config() {
    let system = realm("strict");
    let accounts = Accounts::of(&[MARIA]);
    let config = resolve(&system, MARIA, shared(&accounts)).unwrap();
    accounts.change(|people| *people = Some(BTreeMap::new()));
    config.ensure_can_read(&system, Path::new(DOC)).unwrap_err();
    accounts.change(|people| *people = Some([(MARIA.to_owned(), participant(PUBLIC_KEY))].into()));
    config.ensure_can_read(&system, Path::new(DOC)).unwrap();
}

/// Runs `operation` for a participant, who leaves first when `leave` says so, and answers its
/// error.
fn error_of_write(
    mode: &str,
    supplied: bool,
    leave: Option<Leave>,
    operation: Operation,
) -> Option<String> {
    let system = realm(mode);
    let accounts = Accounts::of(&[MARIA]);
    put(&system, REGISTRY, &file_yaml(MARIA, "active"));
    let source: Arc<dyn RegistrySource> = if supplied {
        shared(&accounts)
    } else {
        Arc::new(RegistryFile::default())
    };
    let config = resolve(&system, MARIA, source).unwrap();
    let id = seed_comment(&system, &config);

    // Only the registry in use changes, so an answer from the other one shows.
    match (leave, supplied) {
        (None, _) => {}
        (Some(Leave::Removed), true) => {
            accounts.change(|people| *people = Some(BTreeMap::new()));
        }
        (Some(Leave::Revoked), true) => accounts.change(|people| {
            for account in people.iter_mut().flat_map(BTreeMap::values_mut) {
                account.status = RegistryParticipantStatus::Revoked;
            }
        }),
        (Some(Leave::Removed), false) => put(&system, REGISTRY, &file_yaml(JUAN, "active")),
        (Some(Leave::Revoked), false) => put(&system, REGISTRY, &file_yaml(MARIA, "revoked")),
    }

    let before = tree(&system);
    let error = operation(&system, &config, &id).err()?;
    assert_eq!(tree(&system), before, "a refused write changed a file");
    Some(format!("{error:#}"))
}

#[test]
fn a_participant_carries_out_every_write() {
    for (name, operation) in writes() {
        for supplied in [true, false] {
            assert_eq!(
                error_of_write("strict", supplied, None, operation),
                None,
                "{name}"
            );
        }
    }
}

#[test]
fn someone_who_leaves_is_refused_by_every_write_and_no_file_changes() {
    for (name, operation) in writes() {
        for mode in ["registered", "strict"] {
            for supplied in [true, false] {
                for (leave, reason) in [
                    (Leave::Removed, "is not registered"),
                    (Leave::Revoked, "has been revoked"),
                ] {
                    let text =
                        error_of_write(mode, supplied, Some(leave), operation).unwrap_or_default();
                    // `cp` and `mv` read their source first, which a strict realm refuses.
                    assert!(
                        text.contains(reason) || text.contains("read denied"),
                        "{name}, {mode}, {supplied}: {text}"
                    );
                }
            }
        }
    }
}

/// In a registered realm: a plan attaches no signature, so a strict one rejects a new comment.
#[test]
fn a_plan_refuses_whoever_the_operation_refuses() {
    let system = realm("registered");
    let accounts = Accounts::of(&[MARIA]);
    let config = resolve(&system, MARIA, shared(&accounts)).unwrap();
    let id = seed_comment(&system, &config);
    let promised = |request: &PlanRequest<'_>| {
        dispatch(&system, Path::new(BASE), &config, request).is_ok_and(|report| {
            report.would_commit
                && report.purge_dir_diff.as_ref().is_none_or(|diff| {
                    diff.files
                        .iter()
                        .all(|file| !matches!(file.outcome, PurgeDirFileOutcome::Refused))
                })
        })
    };

    for request in plans(&id) {
        assert!(
            promised(&request),
            "{} by a participant",
            request.op_label()
        );
    }
    accounts.change(|people| {
        for account in people.iter_mut().flat_map(BTreeMap::values_mut) {
            account.status = RegistryParticipantStatus::Revoked;
        }
    });
    for request in plans(&id) {
        assert!(!promised(&request), "{} once revoked", request.op_label());
    }
}

/// The folder sits in an open realm and holds a strict one that does not admit the caller.
#[test]
fn a_folder_with_a_realm_that_refuses_the_caller_is_not_moved_nor_removed() {
    let system = realm("open")
        .with_file("/brain/sub/deep/.remargin.yaml", b"mode: strict\n")
        .unwrap()
        .with_file("/brain/sub/deep/secret.md", b"# Secret\n")
        .unwrap();
    let config = resolve(&system, JUAN, Accounts::of(&[MARIA])).unwrap();
    let before = tree(&system);
    let args = MvArgs::new("sub".into(), "moved".into());
    mv(&system, Path::new(BASE), &config, &args).unwrap_err();
    document::rm(&system, Path::new(BASE), Path::new("sub"), &config).unwrap_err();
    assert_eq!(tree(&system), before);
}

#[test]
fn a_signature_is_checked_with_the_key_of_the_source() {
    let system = realm("strict");
    let accounts = Accounts::of(&[MARIA]);
    let config = resolve(&system, MARIA, shared(&accounts)).unwrap();
    seed_comment(&system, &config);
    let status = || {
        verify_and_refresh(&system, Path::new(DOC), &config)
            .unwrap()
            .results[0]
            .signature
    };
    assert!(matches!(status(), SignatureStatus::Valid));
    accounts.change(|people| {
        *people = Some([(MARIA.to_owned(), participant(OTHER_PUBLIC_KEY))].into());
    });
    assert!(matches!(status(), SignatureStatus::Invalid));
}

#[test]
fn a_recipient_is_looked_up_in_the_source() {
    let system = realm("strict");
    let accounts = Accounts::of(&[MARIA, JUAN]);
    let config = resolve(&system, MARIA, shared(&accounts)).unwrap();
    let to = [JUAN.to_owned()];
    let mut params = CreateCommentParams::new("For you.", &InsertPosition::Append);
    params.to = &to;
    let doc = Path::new(DOC);
    create_comment(&system, doc, &config, &params).unwrap();
    let clean = lint_doc(&system, doc, &config).unwrap();
    assert_eq!(clean.recipients.len(), 0);

    accounts.change(|people| *people = Some([(MARIA.to_owned(), participant(PUBLIC_KEY))].into()));
    create_comment(&system, doc, &config, &params).unwrap_err();
    let report = lint_doc(&system, doc, &config).unwrap();
    assert_eq!(report.recipients.len(), 1);
    assert!(report.recipients[0].message.contains(JUAN));
}

#[test]
fn lint_returns_the_error_of_a_registry_file_that_does_not_parse() {
    for mode in ["registered", "strict"] {
        let system = realm(mode);
        put(&system, REGISTRY, &file_yaml(MARIA, "active"));
        let config = resolve(&system, MARIA, Arc::new(RegistryFile::default())).unwrap();
        put(&system, REGISTRY, "participants: [");
        let err = lint_doc(&system, Path::new(DOC), &config).unwrap_err();
        assert!(format!("{err:#}").contains(REGISTRY), "{mode}: {err:#}");
    }
}

#[test]
fn activity_takes_the_type_of_who_acknowledged_from_the_source() {
    let system = realm("strict");
    let accounts = Accounts::of(&[MARIA]);
    let config = resolve(&system, MARIA, accounts).unwrap();
    let id = seed_comment(&system, &config);
    ack_comments(&system, Path::new(DOC), &config, &[&id], false).unwrap();
    put(&system, REGISTRY, &file_yaml(JUAN, "active"));

    let since = "2020-01-01T00:00:00Z".parse().unwrap();
    let result = gather_activity(&system, Path::new(DOC), Some(since), &config).unwrap();
    let changes = serde_json::to_value(&result.files[0].changes).unwrap();
    let ack = changes
        .as_array()
        .unwrap()
        .iter()
        .find(|change| change["kind"] == "ack")
        .unwrap();
    assert_eq!(ack["author_type"], "agent");
}

#[test]
fn whoami_and_doctor_answer_from_the_source() {
    let settings = json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{ "type": "command", "command": "remargin claude pretool" }],
            }],
        },
    });
    // The realm's own identity is María. The file and the accounts disagree on who takes part.
    for (in_file, in_accounts, found) in [(JUAN, MARIA, true), (MARIA, JUAN, false)] {
        let system = realm("registered")
            .with_file("/home/u/settings.json", settings.to_string().as_bytes())
            .unwrap();
        put(
            &system,
            "/brain/.remargin.yaml",
            "identity: maria_perez_agent\ntype: agent\nmode: registered\n",
        );
        put(
            &system,
            "/brain/staged.md",
            "---\nsandbox:\n- maria_perez_agent@2026-04-06T12:00:00Z\n---\n\n# Staged\n",
        );
        put(&system, REGISTRY, &file_yaml(in_file, "active"));
        let config = resolve(&system, in_accounts, Accounts::of(&[in_accounts])).unwrap();

        let who = call(&system, &config, "whoami", &json!({}));
        let text = who.to_string();
        assert_eq!(text.contains(MARIA), found, "{text}");

        let doctor = call(
            &system,
            &config,
            "doctor",
            &json!({ "check": "stale-sandbox", "user_settings_file": "/home/u/settings.json" }),
        );
        let answer = doctor.to_string();
        // Doctor resolves the realm's own identity, whom these accounts either hold or refuse.
        assert_eq!(answer.contains("is not registered"), !found, "{answer}");
        assert!(!answer.contains("stale_sandbox"), "{answer}");
    }
}

#[test]
fn a_realm_with_a_supplied_registry_refuses_the_file_and_works_with_the_source() {
    for mode in ["open", "registered", "strict"] {
        for registry_at in [REGISTRY, "/brain/sub/.remargin-registry.yaml"] {
            let system = realm(mode);
            put(
                &system,
                "/brain/.remargin.yaml",
                &format!("mode: {mode}\nregistry: supplied\n"),
            );
            put(&system, registry_at, &file_yaml(JUAN, "active"));
            let file = || -> Arc<dyn RegistrySource> { Arc::new(RegistryFile::default()) };

            for folder in [BASE, "/brain/sub"] {
                let cwd = Path::new(folder);
                let refusals = [
                    ResolvedConfig::resolve(&system, cwd, &flags_for(JUAN), None).unwrap_err(),
                    load_registry(&system, cwd).unwrap_err(),
                    resolve_identity_report(&system, cwd, &flags_for(JUAN), file()).unwrap_err(),
                    resolve_identity_report(&system, cwd, &IdentityFlags::default(), file())
                        .unwrap_err(),
                ];
                for refusal in refusals {
                    assert_eq!(refusal.to_string(), REFUSAL, "{mode}, {folder}");
                }
            }
            resolve(&system, MARIA, Accounts::of(&[MARIA]))
                .unwrap()
                .ensure_can_read(&system, Path::new("/brain/sub/inner.md"))
                .unwrap();
        }
    }
}

/// A caller resolved outside the realm is refused by each write into it.
#[test]
fn a_caller_from_outside_cannot_write_into_a_realm_with_a_supplied_registry() {
    let system = realm("open");
    let config = resolve(&system, JUAN, Arc::new(RegistryFile::default())).unwrap();
    assert!(matches!(config.mode, Mode::Open));
    let id = seed_comment(&system, &config);
    put(
        &system,
        "/brain/.remargin.yaml",
        "mode: open\nregistry: supplied\n",
    );
    for (name, operation) in writes() {
        let outcome = operation(&system, &config, &id);
        let text = outcome.map_or_else(|err| format!("{err:#}"), |()| String::new());
        assert!(text.contains(REFUSAL), "{name}: {text:?}");
    }
}

#[test]
fn a_misspelled_origin_is_an_error_that_names_the_file() {
    let system = realm("strict");
    put(
        &system,
        "/brain/.remargin.yaml",
        "mode: strict\nregistry: suplied\n",
    );
    put(&system, REGISTRY, &file_yaml(JUAN, "active"));
    let err =
        ResolvedConfig::resolve(&system, Path::new(BASE), &flags_for(JUAN), None).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("/brain/.remargin.yaml"), "{text}");
    assert!(text.contains("suplied"), "{text}");
}
