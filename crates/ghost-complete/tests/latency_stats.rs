//! A session's latency statistics end up in `status --latency` (#202).

#[allow(dead_code)]
mod harness;

use std::process::Command;
use std::time::Duration;

use gc_parser::test_utils::build_osc7772_envelope;
use harness::GhostProcess;

#[test]
fn a_session_is_measured_saved_and_reported_without_what_was_typed() {
    let mut proc = GhostProcess::spawn();
    let before = proc.output_len();
    let octal: String = build_osc7772_envelope("git checkout ", 13)
        .iter()
        .map(|b| format!("\\{b:03o}"))
        .collect();
    proc.send_line(&format!("printf '{octal}'; read held"));
    // Typed into `read`; its echo is the display change the popup waits for.
    std::thread::sleep(Duration::from_millis(500));
    proc.write_raw(b"x");
    assert!(
        proc.wait_for_bytes_after(b"\x1b7", before, Duration::from_secs(10)),
        "no popup"
    );
    // Let the git generators finish.
    std::thread::sleep(Duration::from_secs(1));
    proc.write_raw(&[0x1b]);
    proc.send_line("");
    assert_eq!(proc.exit_with_code(0), 0);

    let dir = proc.home().join(".local/state/ghost-complete/latency");
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let saved = std::fs::read_to_string(files[0].path()).unwrap();
    for typed in ["checkout", "printf", "held"] {
        assert!(!saved.contains(typed), "{saved}");
    }

    let status = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_ghost-complete"))
            .args(["status", "--latency"])
            .args(args)
            .env("HOME", proc.home())
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let report: serde_json::Value = serde_json::from_str(&status(&["--json"])).unwrap();
    assert_eq!(report["sessions"], 1);
    for stage in [
        "keystroke_to_trigger",
        "sync_suggest",
        "first_paint",
        "bytes_per_render",
    ] {
        assert!(report[stage]["count"].as_u64() > Some(0), "{report:#}");
    }
    let names: Vec<_> = report["generators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"git_branches"), "{report:#}");
    assert!(status(&[]).starts_with("Latency over the last 1 session(s)"));
}
