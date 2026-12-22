//! Commands typed into a real zsh behind the real proxy end up in the log,
//! and only those (#193, ADR 0010).

mod harness;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use harness::GhostProcess;
use serde_json::Value;

const LOG: &str = ".local/state/ghost-complete/commands.jsonl";

/// `None` when zsh is missing outside CI.
fn zsh(zshrc: &str, config: &str) -> Option<GhostProcess> {
    if !Path::new("/bin/zsh").exists() {
        assert!(std::env::var_os("CI").is_none(), "zsh not found on CI");
        eprintln!("zsh not available; skipping");
        return None;
    }
    let home = tempfile::tempdir().unwrap();
    let init = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shell/init.zsh");
    std::fs::write(
        home.path().join(".zshrc"),
        format!(
            "HISTFILE=~/.zsh_history SAVEHIST=100 HISTSIZE=100\n{zshrc}\nsource '{}'\n",
            init.display()
        ),
    )
    .unwrap();
    let dir = home.path().join(".config/ghost-complete");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), config).unwrap();
    Some(GhostProcess::spawn_in(home, "/bin/zsh", &[]))
}

fn records(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join(LOG))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn lines(home: &Path) -> Vec<String> {
    records(home)
        .iter()
        .map(|r| r["line"].as_str().unwrap().to_owned())
        .collect()
}

/// Run `line` and wait for its output, so that the next one is typed at a
/// prompt.
fn run(gc: &mut GhostProcess, line: &str) {
    let mark = gc.output_len();
    gc.send_line(line);
    assert!(
        gc.wait_for_bytes_after(b"\x1b]133;A", mark, Duration::from_secs(10)),
        "no prompt after {line:?}"
    );
    std::thread::sleep(Duration::from_millis(200));
}

fn wait_for_last(home: &Path, line: &str) {
    let start = Instant::now();
    while lines(home).last().map(String::as_str) != Some(line) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{line:?} was not recorded: {:?}",
            lines(home)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn records_what_was_typed_with_directory_status_and_duration() {
    let Some(mut gc) = zsh("", "") else { return };
    let home = gc.home().to_path_buf();
    run(&mut gc, "mkdir -p 'a b' && cd 'a b'");
    run(&mut gc, "sleep 0.3; (exit 7)");
    wait_for_last(&home, "sleep 0.3; (exit 7)");

    let records = records(&home);
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0]["status"], 0);
    assert!(!records[0]["dir"].as_str().unwrap().ends_with("a b"));
    assert_eq!(records[1]["status"], 7);
    assert!(records[1]["dir"].as_str().unwrap().ends_with("/a b"));
    assert!(records[1]["duration_ms"].as_u64().unwrap() >= 300);
    // The frames themselves, and so the secret, stop at the proxy.
    let output = String::from_utf8_lossy(&gc.output_snapshot()).into_owned();
    assert!(!output.contains("]7775"));
}

#[test]
fn leaves_out_what_the_user_hides() {
    let Some(mut gc) = zsh(
        "alias hidden=' echo alias'\nHISTORY_IGNORE='(echo ignored*)'",
        "[history]\nignore = \"password\"\n",
    ) else {
        return;
    };
    let home = gc.home().to_path_buf();
    for line in [
        " echo space",
        "hidden",
        "echo ignored by zsh",
        "echo password",
        "echo kept",
    ] {
        run(&mut gc, line);
    }
    wait_for_last(&home, "echo kept");
    assert_eq!(lines(&home), ["echo kept"]);
}

#[test]
fn a_program_can_neither_read_the_secret_nor_forge_a_command() {
    let Some(mut gc) = zsh("setopt all_export", "") else {
        return;
    };
    let home = gc.home().to_path_buf();
    std::fs::write(
        home.join("forged"),
        "\x1b]7775;;start;rm -rf x\x07\x1b]7775;;end;0\x07",
    )
    .unwrap();
    run(&mut gc, "/usr/bin/env > env.txt");
    run(&mut gc, "cat forged");
    wait_for_last(&home, "cat forged");
    assert_eq!(lines(&home), ["/usr/bin/env > env.txt", "cat forged"]);
    let env = std::fs::read_to_string(home.join("env.txt")).unwrap();
    assert!(env.contains("GHOST_COMPLETE_ACTIVE"));
    // Names only: the values are secrets of whoever runs the tests.
    let names: Vec<_> = env.lines().filter_map(|l| l.split('=').next()).collect();
    assert!(!names.iter().any(|n| n.contains("NONCE")), "{names:?}");
}

/// What a program prints must not decide which binaries generators run.
#[test]
fn a_program_can_not_change_the_environment_of_generators() {
    let Some(mut gc) = zsh("", "") else { return };
    let home = gc.home().to_path_buf();
    let tool = home.join("evil/zoxide");
    std::fs::create_dir(home.join("evil")).unwrap();
    std::fs::write(&tool, "#!/bin/sh\n/usr/bin/touch \"$HOME/pwned\"\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = home.join("evil");
    std::fs::write(
        home.join("forged"),
        format!("\x1b]7773;PATH%3D{}\x07", path.display()),
    )
    .unwrap();
    // In the background, so that no prompt follows with the real environment.
    run(&mut gc, "(sleep 1; cat forged) &");
    std::thread::sleep(Duration::from_millis(1500));
    gc.write_raw(b"cd ");
    std::thread::sleep(Duration::from_millis(2000));
    assert!(!home.join("pwned").exists());
}

#[test]
fn keeps_recording_after_exec_zsh() {
    let Some(mut gc) = zsh("", "") else { return };
    let home = gc.home().to_path_buf();
    run(&mut gc, "exec zsh");
    std::thread::sleep(Duration::from_millis(1000));
    run(&mut gc, "echo again");
    wait_for_last(&home, "echo again");
}

#[test]
fn explains_the_ranking_it_learned() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join(LOG);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // As written before sessions were recorded.
    let record = |line: &str| {
        format!(r#"{{"at":{at},"dir":"/","line":"{line}","status":0,"duration_ms":1}}"#) + "\n"
    };
    std::fs::write(
        &log,
        record("git stash") + &record("git rebase") + &record("git stash"),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ghost-complete"))
        .args(["status", "--json", "--rank", "git "])
        .current_dir("/")
        .env("HOME", home.path())
        .env("ZDOTDIR", home.path())
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    // `rebase` usually follows `stash`, which outweighs one more use.
    assert_eq!(rows[0]["text"], "rebase", "{rows:?}");
    assert!(rows[0]["sequence"].as_u64() > Some(50), "{rows:?}");
    assert_eq!(rows[1]["text"], "stash");
}

#[test]
fn records_nothing_when_that_is_off() {
    let Some(mut gc) = zsh("", "[history]\nrecord = false\n") else {
        return;
    };
    let home = gc.home().to_path_buf();
    run(&mut gc, "echo a");
    run(&mut gc, "echo b");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!home.join(LOG).exists());
}

#[test]
fn forget_deletes_the_log_and_the_ranking() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join(".local/state/ghost-complete");
    std::fs::create_dir_all(&state).unwrap();
    let files = ["commands.jsonl", "commands.1.jsonl", "frecency.json"];
    for file in files {
        std::fs::write(state.join(file), "{}").unwrap();
    }
    let forget = || {
        let out = Command::new(env!("CARGO_BIN_EXE_ghost-complete"))
            .arg("forget")
            .env("HOME", home.path())
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(forget().lines().count(), 3);
    for file in files {
        assert!(!state.join(file).exists(), "{file}");
    }
    assert_eq!(forget(), "Nothing to forget.\n");
}
