//! Runs the binary in a realm that holds a registry file and says its registry is supplied.

use std::fs;
use std::path::Path;
use std::process::Output;

use assert_cmd::Command;
use tempfile::TempDir;

const REFUSAL: &str =
    "the registry of this realm is supplied by a program, and this command cannot read it";

/// A realm whose registry file lists Juan, in the root and in `sub`.
fn realm(config: &str) -> TempDir {
    let realm = TempDir::new().unwrap();
    let registry = "participants:\n  juan:\n    type: human\n    status: active\n";
    let sub = realm.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    for folder in [realm.path(), &sub] {
        fs::write(folder.join(".remargin-registry.yaml"), registry).unwrap();
        fs::write(folder.join("a.md"), "# A\n").unwrap();
    }
    fs::write(realm.path().join(".remargin.yaml"), config).unwrap();
    realm
}

fn run(cwd: &Path, args: &[&str], stdin: &str) -> Output {
    Command::cargo_bin("remargin")
        .unwrap()
        .current_dir(cwd)
        .env("HOME", cwd)
        .args(args)
        .write_stdin(stdin)
        .output()
        .unwrap()
}

#[test]
fn every_command_is_refused_and_no_file_changes() {
    let realm = realm("identity: juan\ntype: human\nmode: registered\nregistry: supplied\n");
    let commands: [(&[&str], &str); 7] = [
        (&["get", "a.md"], ""),
        (&["comment", "a.md", "Hello."], ""),
        (&["lint", "a.md"], ""),
        (&["verify", "a.md"], ""),
        (&["identity"], ""),
        (&["registry", "show"], ""),
        (
            &["mcp"],
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        ),
    ];
    for cwd in [realm.path().to_path_buf(), realm.path().join("sub")] {
        for (args, stdin) in commands {
            let out = run(&cwd, args, stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?} succeeded");
            assert!(stderr.contains(REFUSAL), "{args:?}: {stderr}");
        }
        assert_eq!(fs::read_to_string(cwd.join("a.md")).unwrap(), "# A\n");
    }
}

#[test]
fn the_same_realm_without_the_key_answers_from_the_file() {
    let realm = realm("identity: juan\ntype: human\nmode: registered\n");
    for args in [
        ["get", "a.md"],
        ["comment", "a.md"],
        ["lint", "a.md"],
        ["registry", "show"],
    ] {
        let mut full = args.to_vec();
        if args[0] == "comment" {
            full.push("Hello.");
        }
        let out = run(realm.path(), &full, "");
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
}
