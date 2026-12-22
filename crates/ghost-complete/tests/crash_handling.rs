//! A panic in the proxy must leave the user with a working shell and a crash
//! report (#201). Each test asks the proxy, through an environment variable
//! that only debug builds read, to panic at one point.
#![cfg(debug_assertions)]

mod harness;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use gc_parser::test_utils::build_osc7772_envelope;
use harness::GhostProcess;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Part of the injected panic's message, standing in for what the user typed.
const SECRET: &str = "SECRET-COMMAND-LINE";

fn spawn_panicking_at(point: &str) -> GhostProcess {
    GhostProcess::spawn_with_env(&[("GHOST_COMPLETE_TEST_PANIC", point)])
}

/// Have the shell report `buffer` as its command line, the way the shell
/// integration does, and then wait for a line of input in `$held`.
fn report_buffer(proc: &mut GhostProcess, buffer: &str) {
    proc.send_line(&format!("{}; read held", print_report(buffer)));
    // `read` echoes this one; the popup waits for the display to change.
    std::thread::sleep(Duration::from_millis(500));
    proc.write_raw(b"x");
}

/// Shell command that prints the integration's report of `buffer`.
fn print_report(buffer: &str) -> String {
    let octal: String = build_osc7772_envelope(buffer, buffer.len())
        .iter()
        .map(|b| format!("\\{b:03o}"))
        .collect();
    format!("printf '{octal}'")
}

fn state_dir(proc: &GhostProcess) -> PathBuf {
    proc.home().join(".local/state/ghost-complete")
}

fn crash_reports(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            name.starts_with("crash-")
        })
        .collect()
}

/// Wait for the proxy's only crash report, and check what holds for all.
fn the_crash_report(proc: &GhostProcess) -> String {
    crash_report_among(proc, 1)
}

/// Same, for one of `count` reports.
fn crash_report_among(proc: &GhostProcess, count: usize) -> String {
    let start = Instant::now();
    let path = loop {
        let reports = crash_reports(&state_dir(proc));
        // Created before they are written, so wait for the last section too.
        let written = |path: &PathBuf| {
            std::fs::read_to_string(path)
                .unwrap()
                .contains("backtrace:")
        };
        if reports.len() == count && reports.iter().all(written) {
            break reports[0].clone();
        }
        assert!(start.elapsed() < TIMEOUT, "crash reports: {reports:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let report = std::fs::read_to_string(&path).unwrap();
    for expected in [
        concat!("version:    ", env!("CARGO_PKG_VERSION"), " ("),
        "terminal:   Ghostty",
        "location:   crates/gc-pty/src/crash.rs:",
        "backtrace:",
    ] {
        assert!(report.contains(expected), "no {expected:?} in:\n{report}");
    }
    assert!(!report.contains(SECRET), "message leaked:\n{report}");
    report
}

/// The shell answers, and its exit code still comes through.
fn assert_shell_works(proc: &mut GhostProcess) {
    // The arithmetic keeps the marker out of the echoed command line.
    proc.send_line("echo still_$((40+2))_alive");
    proc.expect_output("still_42_alive");
    assert_eq!(proc.exit_with_code(7), 7);
}

/// Wait until the plain shell has taken the proxy's place. Until the exec, the
/// proxy's reader thread is still blocked on the terminal, and would take what
/// is typed.
fn expect_fallback_shell(proc: &mut GhostProcess) {
    let message = b"starting /bin/sh without completions";
    proc.expect_output(std::str::from_utf8(message).unwrap());
    let output = proc.output_snapshot();
    let at = output
        .windows(message.len())
        .position(|window| window == message)
        .unwrap();
    assert!(
        proc.wait_for_bytes_after(b"$ ", at, TIMEOUT)
            || proc.wait_for_bytes_after(b"# ", at, TIMEOUT),
        "no prompt from the fallback shell"
    );
}

fn assert_nothing_printed_to_terminal(proc: &GhostProcess) {
    let output = String::from_utf8_lossy(&proc.output_snapshot()).into_owned();
    assert!(!output.contains(SECRET), "{output}");
    assert!(!output.contains("panicked"), "{output}");
}

#[test]
fn panic_while_handling_a_key_clears_the_popup_and_loses_no_input() {
    let mut proc = spawn_panicking_at("popup-key");
    let before_popup = proc.output_len();
    report_buffer(&mut proc, "git ");
    assert!(
        proc.wait_for_bytes_after(b"checkout", before_popup, TIMEOUT)
            || proc.wait_for_bytes_after(b"commit", before_popup, TIMEOUT),
        "no popup"
    );

    // The first of these panics with the handler lock held.
    let before_panic = proc.output_len();
    proc.write_raw(b"yz");
    assert!(
        proc.wait_for_bytes_after(b"\x1b8\x1b[?2026l", before_panic, TIMEOUT),
        "popup not cleared"
    );
    proc.send_line("");
    proc.send_line("echo held=$held.");
    proc.expect_output("held=xyz.");

    assert!(the_crash_report(&proc).contains("component:  stdin task"));
    assert_nothing_printed_to_terminal(&proc);
    assert_shell_works(&mut proc);
}

/// With `preset = "auto"` the proxy keeps the terminal's color reports from
/// the shell. After a crash nobody does, so it must turn them off, and still
/// swallow the reply it is waiting for.
#[test]
fn color_reports_do_not_reach_the_shell_after_a_crash() {
    let mut proc = GhostProcess::spawn_with(
        &[("GHOST_COMPLETE_TEST_PANIC", "shell-output")],
        Some("[theme]\npreset = \"auto\"\n"),
    );
    the_crash_report(&proc);
    proc.expect_output("\x1b[?2031h");
    proc.expect_output("\x1b[?2031l");

    proc.send_line("read held");
    std::thread::sleep(Duration::from_millis(300));
    proc.write_raw(b"a\x1b]11;rgb:0000/0000/0000\x07b\n");
    proc.send_line("echo held=$held.");
    proc.expect_output("held=ab.");
    assert_shell_works(&mut proc);
}

#[test]
fn panic_while_reading_shell_output_loses_no_output() {
    // The very first output, so everything below runs in passthrough.
    let mut proc = spawn_panicking_at("shell-output");
    assert!(the_crash_report(&proc).contains("component:  stdout task"));

    // Private frames must still be kept from the terminal.
    let before = proc.output_len();
    report_buffer(&mut proc, "git ");
    proc.send_line("");
    proc.send_line("echo end_of_$((1+1))_frames");
    proc.expect_output("end_of_2_frames");
    let output = proc.output_snapshot()[before..].to_vec();
    assert!(!String::from_utf8_lossy(&output).contains("\x1b]7772"));

    assert_nothing_printed_to_terminal(&proc);
    assert_shell_works(&mut proc);
}

#[test]
fn panic_in_a_spawned_task_turns_completions_off_only() {
    let mut proc = spawn_panicking_at("debounce");
    // The first report answers the spaces typed here, which trigger at once.
    // Only the second one goes through the debounce task.
    proc.send_line(&format!(
        "{}; echo; sleep 0.3; {}; echo; read held",
        print_report("git "),
        print_report("git c"),
    ));
    let report = the_crash_report(&proc);
    assert!(report.contains("component:  debounce task"), "{report}");
    assert!(report.contains("completions turned off"), "{report}");

    proc.send_line("");
    assert_nothing_printed_to_terminal(&proc);
    assert_shell_works(&mut proc);
}

#[test]
fn panic_in_a_provider_turns_only_that_provider_off() {
    let mut proc = spawn_panicking_at("git-provider");
    for _ in 0..2 {
        let before = proc.output_len();
        report_buffer(&mut proc, "git checkout ");
        assert!(
            proc.wait_for_bytes_after(b"\x1b7", before, TIMEOUT),
            "completions must keep working"
        );
        proc.write_raw(&[0x1b]);
        proc.send_line("");
        std::thread::sleep(Duration::from_millis(300));
    }
    // Branches and tags are two providers. The second round ran neither.
    let report = crash_report_among(&proc, 2);
    assert!(report.contains("component:  git provider"), "{report}");

    assert_nothing_printed_to_terminal(&proc);
    assert_shell_works(&mut proc);
}

#[test]
fn panic_in_the_main_loop_falls_back_to_a_plain_shell() {
    let mut proc = spawn_panicking_at("main-loop");
    let pid = proc.child_pid().expect("proxy pid");
    // Repeated, because the signal is ignored until the main loop listens.
    let start = Instant::now();
    while crash_reports(&state_dir(&proc)).is_empty() {
        assert!(start.elapsed() < TIMEOUT, "no crash");
        // SAFETY: plain kill(2) on our own child.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGWINCH) };
        std::thread::sleep(Duration::from_millis(50));
    }
    expect_fallback_shell(&mut proc);

    let report = the_crash_report(&proc);
    assert!(report.contains("effect:     the proxy stopped"), "{report}");
    proc.send_line("echo fallback=$GHOST_COMPLETE_FALLBACK_PID.");
    proc.expect_output(&format!("fallback={pid}."));
    // Raw mode would leave these off.
    proc.send_line("stty -a | grep -o ' icanon.* echo '");
    proc.expect_output(" icanon ");
    assert_shell_works(&mut proc);
}

#[test]
fn panic_during_startup_falls_back_to_a_plain_shell() {
    let mut proc = spawn_panicking_at("startup");
    expect_fallback_shell(&mut proc);
    the_crash_report(&proc);
    assert_shell_works(&mut proc);
}

#[test]
fn doctor_and_crash_log_show_the_latest_report() {
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join("state");
    let run = |command: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_ghost-complete"))
            .arg(command)
            .env("HOME", home.path())
            .env("XDG_STATE_HOME", &state)
            .env("TERM_PROGRAM", "ghostty")
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run("crash-log"), "No crash reports.\n");
    assert!(run("doctor").contains("No crash reports"));

    let dir = state.join("ghost-complete");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("crash-20260101T000000.000Z-9.log"), "older").unwrap();
    let newest = dir.join("crash-20260102T000000.000Z-1.log");
    std::fs::write(&newest, "line one\n\x1b[31mline two\n").unwrap();

    let printed = run("crash-log");
    assert!(printed.starts_with(newest.to_str().unwrap()), "{printed}");
    assert!(printed.ends_with("line one\n[31mline two\n"), "{printed}");
    assert!(run("doctor").contains(newest.to_str().unwrap()));
}
