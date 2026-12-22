//! VS Code (and its forks) injects its zsh integration through `ZDOTDIR`. Its
//! `.zshrc` sources the user's `.zshrc` first and defines its hooks after it,
//! so `init.zsh`, which execs the proxy from the user's `.zshrc`, cuts it
//! short, and the shell behind the proxy started with the user's `ZDOTDIR`
//! never loaded it (#212). `init.zsh` must point `ZDOTDIR` back at VS Code's
//! directory before the exec.
//!
//! Runs the real `init.zsh` in an interactive zsh. The integration directory
//! is a fixture written to the contract of VS Code's scripts: `.zshenv` and
//! `.zshrc` run the user's files from `USER_ZDOTDIR`, with `VSCODE_ZDOTDIR`
//! holding the integration directory meanwhile.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const VSCODE_ZSHENV: &str = r#"if [[ -f $USER_ZDOTDIR/.zshenv ]]; then
  VSCODE_ZDOTDIR=$ZDOTDIR
  ZDOTDIR=$USER_ZDOTDIR
  . $USER_ZDOTDIR/.zshenv
  USER_ZDOTDIR=$ZDOTDIR
  ZDOTDIR=$VSCODE_ZDOTDIR
fi
"#;

const VSCODE_ZSHRC: &str = r#"if [[ -n $VSCODE_SHELL_INTEGRATION ]]; then
  ZDOTDIR=$USER_ZDOTDIR
  return
fi
VSCODE_SHELL_INTEGRATION=1
if [[ $VSCODE_INJECTION == 1 && -f $USER_ZDOTDIR/.zshrc ]]; then
  VSCODE_ZDOTDIR=$ZDOTDIR
  ZDOTDIR=$USER_ZDOTDIR
  . $USER_ZDOTDIR/.zshrc
fi
__vsc_precmd() { :; }
autoload -Uz add-zsh-hook
add-zsh-hook precmd __vsc_precmd
if [[ $options[login] = off && $USER_ZDOTDIR != $VSCODE_ZDOTDIR ]]; then
  ZDOTDIR=$USER_ZDOTDIR
fi
"#;

/// Starts an interactive zsh, as the proxy does, and reports what it loaded.
/// It is not a child of a real proxy, so `init.zsh` would start another one:
/// `BEHIND_PROXY` makes the user's `.zshrc` skip it.
const SPAWN_SHELL_PROXY: &str = r#"#!/bin/sh
export BEHIND_PROXY=1
exec zsh -i -c 'print -r -- "hooks=${(j:,:)precmd_functions} ZDOTDIR=$ZDOTDIR zshenv=${USER_ZSHENV_RAN-no}"'
"#;

/// Prints what the proxy would hand to its shell.
const PRINT_ENV_PROXY: &str = "#!/bin/sh\nprintf 'ZDOTDIR=%s\\n' \"${ZDOTDIR-unset}\"\n";

struct Fixture {
    tmp: tempfile::TempDir,
}

impl Fixture {
    fn new(proxy: &str) -> Self {
        let fx = Fixture {
            tmp: tempfile::tempdir().unwrap(),
        };
        let bin = fx.path("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("ghost-complete"), proxy).unwrap();
        std::fs::set_permissions(
            bin.join("ghost-complete"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let vscode = fx.path("vscode");
        std::fs::create_dir(&vscode).unwrap();
        std::fs::write(vscode.join(".zshenv"), VSCODE_ZSHENV).unwrap();
        std::fs::write(vscode.join(".zshrc"), VSCODE_ZSHRC).unwrap();
        fx
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// Writes the user's `.zshrc`, with the `init.zsh` block at its top.
    fn write_zshrc(&self, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let init = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shell/init.zsh");
        std::fs::write(
            dir.join(".zshrc"),
            format!(
                "[[ -n $BEHIND_PROXY ]] || source '{}'\n",
                init.to_str().unwrap()
            ),
        )
        .unwrap();
    }

    fn run(&self, env: &[(&str, &str)]) -> String {
        let output = Command::new("zsh")
            .args(["-i", "-c", "print -r -- SHELL_KEPT"])
            .env_clear()
            .env("HOME", self.tmp.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("TERM_PROGRAM", "vscode")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .expect("run zsh");
        String::from_utf8(output.stdout).unwrap()
    }
}

#[test]
fn shell_behind_the_proxy_loads_the_integration() {
    for tmux in [false, true] {
        let fx = Fixture::new(SPAWN_SHELL_PROXY);
        let home = fx.tmp.path().to_str().unwrap();
        fx.write_zshrc(fx.tmp.path());
        std::fs::write(fx.path(".zshenv"), "USER_ZSHENV_RAN=yes\n").unwrap();
        let vscode = fx.path("vscode");
        let mut env = vec![
            ("VSCODE_INJECTION", "1"),
            ("ZDOTDIR", vscode.to_str().unwrap()),
            ("USER_ZDOTDIR", home),
        ];
        if tmux {
            env.extend([
                ("TMUX", "/tmp/tmux-test/default,1,0"),
                ("TMUX_PANE", "%1"),
                ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode.sock"),
            ]);
        }
        assert_eq!(
            fx.run(&env),
            format!("hooks=__vsc_precmd ZDOTDIR={home} zshenv=yes\n"),
            "tmux: {tmux}"
        );
    }
}

/// `~/.zshenv` moves `ZDOTDIR`, so VS Code runs `.zshrc` from there.
#[test]
fn user_zdotdir_set_in_zshenv_survives() {
    let fx = Fixture::new(SPAWN_SHELL_PROXY);
    let home = fx.tmp.path().to_str().unwrap();
    let zdot = fx.path("zdot");
    fx.write_zshrc(&zdot);
    std::fs::write(fx.path(".zshenv"), "ZDOTDIR=$HOME/zdot\n").unwrap();
    let out = fx.run(&[
        ("VSCODE_INJECTION", "1"),
        ("ZDOTDIR", fx.path("vscode").to_str().unwrap()),
        ("USER_ZDOTDIR", home),
    ]);
    assert_eq!(
        out,
        format!("hooks=__vsc_precmd ZDOTDIR={} zshenv=no\n", zdot.display())
    );
}

/// VS Code's variables reach shells it didn't inject (a tmux server started
/// in its terminal, a subshell). Those must keep their own `ZDOTDIR`.
#[test]
fn inherited_variables_alone_do_not_rearm() {
    let fx = Fixture::new(PRINT_ENV_PROXY);
    let home = fx.tmp.path().to_str().unwrap();
    fx.write_zshrc(fx.tmp.path());
    let vscode = fx.path("vscode");
    let out = fx.run(&[
        ("VSCODE_INJECTION", "1"),
        ("VSCODE_ZDOTDIR", vscode.to_str().unwrap()),
        ("USER_ZDOTDIR", home),
    ]);
    assert_eq!(out, "ZDOTDIR=unset\n");
}
