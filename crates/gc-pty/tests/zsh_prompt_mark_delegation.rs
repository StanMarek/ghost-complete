//! When the terminal's own zsh integration is loaded in the shell (Ghostty,
//! kitty, iTerm2, VS Code; `init.zsh` re-arms it behind the proxy, #186, #212,
//! #213, or the user loads it from `.zshrc`), the terminal marks
//! prompts itself, and its precmd hook runs last: our `133;A` would reach the
//! terminal before its `133;D` for the previous command. Our hooks must then
//! send the proxy only the private OSC 7771, which never reaches the
//! terminal, and otherwise keep sending exactly what they send today. With no
//! proxy (the shell it falls back to, or one started without it) nothing
//! would strip 7771, so they send nothing.

use std::process::Command;

const PRIVATE_ONLY: &str = "\x1b]7771;A\x07\x1b]7771;C\x07";

/// Behind the proxy. The environment report it also turns on is not what
/// these tests are about, so it is silenced.
const PROXY: (&str, &str) = ("GHOST_COMPLETE_ACTIVE", "1");
const NO_ENV_REPORT: &str = "_gc_report_env() { :; }";

fn zsh_available() -> bool {
    Command::new("zsh")
        .arg("-c")
        .arg("exit 0")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Sources `ghost-complete.zsh`, runs `setup`, then one prompt and one
/// command through our hooks with `env` as the whole environment. Returns
/// what the hooks printed, or `None` when zsh is missing outside CI.
fn hook_output(setup: &str, env: &[(&str, &str)]) -> Option<String> {
    if !zsh_available() {
        if std::env::var_os("CI").is_some() {
            panic!("zsh not found on CI runner");
        }
        eprintln!("zsh not available; skipping");
        return None;
    }
    let zsh_src = std::fs::read_to_string("../../shell/ghost-complete.zsh")
        .expect("read shell/ghost-complete.zsh");
    let script = format!("{zsh_src}\n{setup}\n_gc_precmd\n_gc_preexec\n");
    let out = Command::new("zsh")
        .arg("-f")
        .arg("-c")
        .arg(&script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(env.iter().copied())
        .output()
        .expect("run zsh");
    assert!(
        out.status.success(),
        "zsh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8(out.stdout).unwrap())
}

#[test]
fn ghostty_integration_gets_only_private_marks() {
    for hook in ["_ghostty_precmd", "_ghostty_deferred_init"] {
        let Some(out) = hook_output(
            &format!("{hook}() {{ :; }}\n{NO_ENV_REPORT}"),
            &[("TERM_PROGRAM", "ghostty"), PROXY],
        ) else {
            return;
        };
        assert_eq!(out, PRIVATE_ONLY, "with {hook} defined");
    }
}

#[test]
fn kitty_integration_gets_only_private_marks() {
    for hook in ["_ksi_precmd", "_ksi_deferred_init"] {
        let Some(out) = hook_output(
            &format!("{hook}() {{ :; }}\n{NO_ENV_REPORT}"),
            &[("KITTY_WINDOW_ID", "1"), PROXY],
        ) else {
            return;
        };
        assert_eq!(out, PRIVATE_ONLY, "with {hook} defined");
    }
}

#[test]
fn iterm2_integration_gets_only_private_marks() {
    let Some(out) = hook_output(
        &format!("iterm2_precmd() {{ :; }}\n{NO_ENV_REPORT}"),
        &[("TERM_PROGRAM", "iTerm.app"), PROXY],
    ) else {
        return;
    };
    assert_eq!(out, PRIVATE_ONLY);
}

/// VS Code marks prompts with its own OSC 633, and reads OSC 133 as well: ours
/// on top would mark every prompt twice.
#[test]
fn vscode_integration_gets_only_private_marks() {
    for env in [
        ("VSCODE_INJECTION", "1"),
        // Loaded from .zshrc, not injected.
        ("TERM_PROGRAM", "vscode"),
    ] {
        let Some(out) = hook_output(
            &format!("__vsc_precmd() {{ :; }}\n{NO_ENV_REPORT}"),
            &[env, PROXY],
        ) else {
            return;
        };
        assert_eq!(out, PRIVATE_ONLY, "with {env:?}");
    }
}

/// Unchanged: VS Code with its integration turned off.
#[test]
fn vscode_without_its_integration_keeps_osc133() {
    let Some(out) = hook_output("", &[("VSCODE_INJECTION", "1")]) else {
        return;
    };
    assert_eq!(out, "\x1b]133;A\x07\x1b]133;C\x07");
}

#[test]
fn terminal_integration_without_proxy_gets_nothing() {
    for (hook, env) in [
        ("_ghostty_precmd", ("TERM_PROGRAM", "ghostty")),
        ("_ksi_precmd", ("KITTY_WINDOW_ID", "1")),
        ("iterm2_precmd", ("TERM_PROGRAM", "iTerm.app")),
        ("__vsc_precmd", ("TERM_PROGRAM", "vscode")),
    ] {
        let Some(out) = hook_output(&format!("{hook}() {{ :; }}"), &[env]) else {
            return;
        };
        assert_eq!(out, "", "with {hook} defined");
    }
}

/// Unchanged: Ghostty without its integration (`shell-integration = none`)
/// parses our OSC 133 itself.
#[test]
fn ghostty_without_its_integration_keeps_osc133() {
    let Some(out) = hook_output("", &[("TERM_PROGRAM", "ghostty")]) else {
        return;
    };
    assert_eq!(out, "\x1b]133;A\x07\x1b]133;C\x07");
}

/// Unchanged: a terminal without native OSC 133 also gets OSC 7771.
#[test]
fn terminal_without_native_osc133_gets_both() {
    let Some(out) = hook_output("", &[("TERM_PROGRAM", "Apple_Terminal")]) else {
        return;
    };
    assert_eq!(
        out,
        "\x1b]133;A\x07\x1b]7771;A\x07\x1b]133;C\x07\x1b]7771;C\x07"
    );
}
