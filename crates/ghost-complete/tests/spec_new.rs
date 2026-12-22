//! `ghost-complete spec new` against a program made up for it (#203).

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

/// Prints the same help for everything it doesn't know, like many programs.
const PROGRAM: &str = r#"#!/bin/sh
case "$1" in
remote)
  case "$2" in
  add) echo "Usage: demo remote add <NAME> [PATH]..." ;;
  *) printf 'Usage: demo remote <COMMAND>\n\nCommands:\n  add, a  Add one\n' ;;
  esac ;;
fail) exit 1 ;;
*) cat >&2 <<'HELP'
Usage: demo [OPTIONS] <COMMAND>

Commands:
  remote  Manage remotes
  topic   Has no help of its own
  fail    Prints nothing

Options:
  -o, --output <FILE>  Where to write
      --color <WHEN>   Coloring [possible values: auto, never]
HELP
  exit 2 ;;
esac
"#;

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ghost-complete"))
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", format!("{}:/usr/bin:/bin", home.display()))
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn drafts_a_spec_that_completes() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let program = home.join("demo");
    std::fs::write(&program, PROGRAM).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = home.join(".config/ghost-complete/specs/demo.json");

    let out = run(home, &["spec", "new", "demo", "--dry-run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!file.exists());
    let spec: Value = serde_json::from_slice(&out.stdout).unwrap();
    let expected = json!({
        "name": "demo",
        "subcommands": [
            {
                "name": "remote",
                "description": "Manage remotes",
                "subcommands": [{
                    "name": "add",
                    "aliases": ["a"],
                    "description": "Add one",
                    "args": [
                        {"name": "name"},
                        {"name": "path", "template": "filepaths", "isOptional": true, "isVariadic": true}
                    ]
                }]
            },
            {"name": "topic", "description": "Has no help of its own"},
            {"name": "fail", "description": "Prints nothing"}
        ],
        "options": [
            {
                "name": ["-o", "--output"],
                "description": "Where to write",
                "args": {"name": "file", "template": "filepaths"}
            },
            {
                "name": ["--color"],
                "description": "Coloring [possible values: auto, never]",
                "args": {"name": "when", "suggestions": ["auto", "never"]}
            }
        ]
    });
    assert_eq!(spec, expected);
    let summary = stderr(&out);
    assert!(summary.contains("4 subcommands, 2 options and 2 arguments"));
    assert!(summary.contains("remote add <name>"), "{summary}");
    assert!(!summary.contains("--output"), "{summary}");

    let out = run(home, &["spec", "new", "demo", "--depth", "0", "--dry-run"]);
    let shallow: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(shallow["subcommands"][0].get("subcommands"), None);

    let out = run(home, &["spec", "new", "demo"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(written, expected);

    let out = run(home, &["status", "--json", "--rank", "demo remote "]);
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows[0]["text"], "add", "{rows}");

    std::fs::write(&file, r#"{"name":"demo"}"#).unwrap();
    let out = run(home, &["spec", "new", "demo"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--force"));
    assert_eq!(std::fs::read(&file).unwrap(), br#"{"name":"demo"}"#);
    assert!(run(home, &["spec", "new", "demo", "--force"])
        .status
        .success());
    let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(written, expected);
}

#[test]
fn says_why_it_cannot() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["spec", "new", "no-such-program"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("not in PATH"));
    let out = run(home.path(), &["spec", "new", "true"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("found no options"),
        "{}",
        stderr(&out)
    );
}
