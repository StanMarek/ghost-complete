//! Ask a program itself what can follow on its command line.
//!
//! Go programs built with cobra answer `<program> __complete <words>`, Rust
//! ones with clap's dynamic completion answer when `COMPLETE` is set. Other
//! programs would take either for a normal run, so the first is only used on
//! binaries that contain cobra, and the second only where the user says so.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use memchr::memmem;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub const TIMEOUT: Duration = Duration::from_millis(300);
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;

/// A value and its description, if any.
pub type Candidate = (String, Option<String>);

/// Where the shell would find `name`. `None` for anything but a bare name in
/// an absolute directory: a program in the current directory must not run
/// because somebody types its name.
pub fn find_program(name: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if name.is_empty() || name.contains('/') {
        return None;
    }
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// Without relative directories, for programs that start others.
fn absolute_dirs(path: &str) -> std::ffi::OsString {
    let dirs = std::env::split_paths(path).filter(|dir| dir.is_absolute());
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Whether `program` is a compiled binary that contains cobra with its
/// `__complete` command. Doesn't run it. Reads the whole file the first time.
pub fn is_cobra(program: &Path) -> bool {
    type Seen = HashMap<PathBuf, (SystemTime, bool)>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

    let Ok(modified) = program.metadata().and_then(|meta| meta.modified()) else {
        return false;
    };
    let seen = || SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, answer)) = seen().as_ref().and_then(|seen| seen.get(program)) {
        if *at == modified {
            return *answer;
        }
    }
    let answer = File::open(program)
        .and_then(contains_cobra)
        .unwrap_or_else(|e| {
            tracing::debug!("can't read {}: {e}", program.display());
            false
        });
    seen()
        .get_or_insert_default()
        .insert(program.to_path_buf(), (modified, answer));
    answer
}

fn contains_cobra(mut file: impl Read) -> std::io::Result<bool> {
    const NEEDLES: [&[u8]; 2] = [b"github.com/spf13/cobra", b"__complete"];
    const OVERLAP: usize = 32;
    const MAGIC: [[u8; 4]; 4] = [
        [0xcf, 0xfa, 0xed, 0xfe], // Mach-O
        [0xca, 0xfe, 0xba, 0xbe], // Mach-O, universal
        [0xca, 0xfe, 0xba, 0xbf],
        *b"\x7fELF",
    ];

    let mut magic = [0; 4];
    if file.read_exact(&mut magic).is_err() || !MAGIC.contains(&magic) {
        return Ok(false);
    }
    let finders = NEEDLES.map(memmem::Finder::new);
    let mut found = [false; 2];
    let mut buf = vec![0; 1 << 20];
    let mut kept = 0;
    loop {
        let n = match file.read(&mut buf[kept..]) {
            Ok(0) => return Ok(false),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let end = kept + n;
        for (finder, found) in finders.iter().zip(&mut found) {
            *found |= finder.find(&buf[..end]).is_some();
        }
        if found == [true; 2] {
            return Ok(true);
        }
        kept = end.min(OVERLAP);
        buf.copy_within(end - kept..end, 0);
    }
}

/// `args` are the finished words after the program, `partial` the one being
/// typed.
pub async fn cobra(
    program: &Path,
    args: &[String],
    partial: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
    timeout: Duration,
) -> Result<Vec<Candidate>> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(env)
        .arg("__complete")
        .args(args)
        .arg(partial)
        .current_dir(cwd);
    parse_cobra(&run(command, timeout).await?)
}

fn parse_cobra(output: &str) -> Result<Vec<Candidate>> {
    const ERROR: u32 = 1;
    // The lines are file extensions or a directory, not values.
    const FILTER_FILES: u32 = 8 | 16;

    let (lines, directive) = output
        .trim_end()
        .rsplit_once('\n')
        .unwrap_or(("", output.trim_end()));
    let directive: u32 = directive
        .strip_prefix(':')
        .and_then(|bits| bits.parse().ok())
        .context("no directive at the end")?;
    if directive & ERROR != 0 {
        bail!("the program reports an error");
    }
    if directive & FILTER_FILES != 0 {
        return Ok(Vec::new());
    }
    Ok(lines
        .lines()
        .filter(|line| !line.starts_with("_activeHelp_"))
        .filter_map(|line| candidate(line.split_once('\t').unwrap_or((line, ""))))
        .collect())
}

/// See [`cobra`]. Only for programs known to answer: others would run with
/// the user's arguments.
pub async fn clap(
    program: &Path,
    name: &str,
    args: &[String],
    partial: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<Vec<Candidate>> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(env)
        .env("COMPLETE", "zsh")
        .env("_CLAP_IFS", "\n")
        .env("_CLAP_COMPLETE_INDEX", (args.len() + 1).to_string())
        .args(["--", name])
        .args(args)
        .arg(partial)
        .current_dir(cwd);
    Ok(parse_clap(&run(command, TIMEOUT).await?))
}

/// Lines are `value:description`, with `\:` for a colon in the value.
fn parse_clap(output: &str) -> Vec<Candidate> {
    output
        .lines()
        .filter_map(|line| {
            let mut value = String::new();
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                match c {
                    ':' => break,
                    '\\' => value.extend(chars.next()),
                    c => value.push(c),
                }
            }
            candidate((&value, &chars.as_str().replace("\\:", ":")))
        })
        .collect()
}

pub(crate) fn candidate((value, description): (&str, &str)) -> Option<Candidate> {
    let description = description.trim();
    let is_plain = |text: &str| !text.contains(char::is_control);
    (!value.is_empty() && is_plain(value)).then(|| {
        (
            value.to_string(),
            (!description.is_empty() && is_plain(description)).then(|| description.to_string()),
        )
    })
}

/// Kills the process group unless the program finished by itself.
struct Group(i32);

impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: no pointers. The group is ours: its leader called setsid,
        // and hasn't been reaped.
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

/// What `<program> <args> --help` prints, on stderr if stdout is empty, and
/// whatever its exit status is.
pub async fn help(
    program: &Path,
    args: &[String],
    env: &HashMap<String, String>,
    timeout: Duration,
) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .arg("--help")
        .env_clear()
        .envs(env)
        // Some open a manual page.
        .envs([("PAGER", "cat"), ("MANPAGER", "cat"), ("GIT_PAGER", "cat")])
        .envs([("NO_COLOR", "1"), ("TERM", "dumb"), ("COLUMNS", "200")]);
    let (stdout, stderr, _) = output(command, timeout).await?;
    Ok(if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    })
}

/// The output of `command`, which gets no input and can't reach the terminal.
pub(crate) async fn run(command: Command, timeout: Duration) -> Result<String> {
    let (stdout, _, status) = output(command, timeout).await?;
    if !status.success() {
        bail!("{status}");
    }
    Ok(stdout)
}

/// Its stdout, stderr and exit status.
async fn output(mut command: Command, timeout: Duration) -> Result<(String, String, ExitStatus)> {
    let path = command
        .as_std()
        .get_envs()
        .find(|(name, _)| *name == "PATH")
        .and_then(|(_, path)| Some(absolute_dirs(path?.to_str()?)));
    if let Some(path) = path {
        command.env("PATH", path);
    }
    command
        .env_remove("GHOST_COMPLETE_ACTIVE")
        .env_remove(SHELL_FPATH)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let group = child.id().map(|pid| Group(pid as i32));
    let stdout = child.stdout.take().context("no stdout")?;
    let stderr = child.stderr.take().context("no stderr")?;
    let (mut stdout, mut stderr) = (stdout.take(MAX_OUTPUT_BYTES), stderr.take(MAX_OUTPUT_BYTES));
    let finished = tokio::time::timeout(timeout, async {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err),)?;
        let status = child.wait().await?;
        // Its id may be reused from here on.
        std::mem::forget(group);
        anyhow::Ok((out, err, status))
    })
    .await;
    let Ok(finished) = finished else {
        crate::latency::timed_out();
        bail!("timed out after {} ms", timeout.as_millis());
    };
    let (out, err, status) = finished?;
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    Ok((text(out), text(err), status))
}

/// Reported by our zsh integration, along with the environment: the shell's
/// `$fpath`, once `compinit` has run. Not for programs.
pub const SHELL_FPATH: &str = "_GC_FPATH";

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn program(dir: &Path, name: &str, body: &str) -> PathBuf {
        let file = dir.join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        file
    }

    fn some(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn finds_programs_like_the_shell_but_not_in_relative_directories() {
        let dir = tempfile::tempdir().unwrap();
        let foo = program(dir.path(), "foo", "");
        std::fs::write(dir.path().join("data"), "").unwrap();
        let path = format!(".:/nonexistent:{}", dir.path().display());
        assert_eq!(find_program("foo", &path), Some(foo));
        assert_eq!(find_program("data", &path), None);
        assert_eq!(find_program("./foo", &path), None);
        assert_eq!(find_program("", &path), None);
        assert_eq!(find_program("Cargo.toml", "."), None);
    }

    #[test]
    fn recognizes_cobra_in_binaries_only() {
        let binary = |magic: &[u8], text: &str| {
            let mut bytes = magic.to_vec();
            // The path straddles two reads.
            bytes.resize((1 << 20) - 5, b'.');
            bytes.extend(text.as_bytes());
            contains_cobra(&bytes[..]).unwrap()
        };
        let text = "github.com/spf13/cobra..__complete";
        assert!(binary(b"\xcf\xfa\xed\xfe", text));
        assert!(binary(b"\x7fELF", text));
        assert!(!binary(b"#!/bin/sh", text));
        assert!(!binary(b"\xcf\xfa\xed\xfe", "github.com/spf13/cobra"));
        assert!(!binary(b"\xcf\xfa\xed\xfe", "__complete"));
        assert!(!contains_cobra(&b""[..]).unwrap());
    }

    #[test]
    fn reads_cobra_answers() {
        assert_eq!(
            parse_cobra("get\tShow it\nrun\n_activeHelp_ Hint\n\n:4\n").unwrap(),
            [("get".into(), some("Show it")), ("run".into(), None)]
        );
        assert_eq!(parse_cobra(":4\n").unwrap(), []);
        // Extensions to filter files by.
        assert_eq!(parse_cobra("yaml\n:8\n").unwrap(), []);
        assert!(parse_cobra("get\n:1\n").is_err());
        assert!(parse_cobra("unknown command\n").is_err());
        assert!(parse_cobra("").is_err());
    }

    #[test]
    fn reads_clap_answers() {
        assert_eq!(
            parse_clap("log:Show it\\: all\n--flag\nhost\\:80:Port\n"),
            [
                ("log".into(), some("Show it: all")),
                ("--flag".into(), None),
                ("host:80".into(), some("Port")),
            ]
        );
    }

    #[tokio::test]
    async fn asks_the_program_in_its_own_session() {
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::from([("PATH".into(), ".::bin:/usr/bin:/bin".into())]);
        let foo = program(
            dir.path(),
            "foo",
            "for a; do echo \"[$a]\"; done
             (exec 3</dev/tty) 2>/dev/null && echo has-terminal
             read input || echo no-input
             echo \"$PATH\"
             echo :0",
        );
        let args = ["a b".to_string()];
        let found = cobra(&foo, &args, "", dir.path(), &env, Duration::from_secs(5)).await;
        let found: Vec<_> = found.unwrap().into_iter().map(|(value, _)| value).collect();
        assert_eq!(
            found,
            ["[__complete]", "[a b]", "[]", "no-input", "/usr/bin:/bin"]
        );
    }

    #[tokio::test]
    async fn stops_the_program_and_what_it_started_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let foo = program(dir.path(), "foo", "(sleep 1; echo x > late) & sleep 5");
        let env = HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]);
        let timeout = Duration::from_millis(300);
        let result = cobra(&foo, &[], "", dir.path(), &env, timeout).await;
        assert!(result.unwrap_err().to_string().contains("timed out"));
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!dir.path().join("late").exists());
    }
}
