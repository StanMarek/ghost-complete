//! Panic containment and crash reports.
//!
//! [`install`] replaces the panic hook for the proxy process. What the hook
//! does depends on where the panic happened, which [`contain`] and
//! [`contain_future`] record per thread:
//!
//! - in the suggestion path, it takes the popup off the screen; the caller of
//!   `contain` then switches the proxy to passthrough;
//! - in a single completion provider, it leaves the screen alone; the caller
//!   disables that provider;
//! - anywhere else on the thread that put the terminal into raw mode, the
//!   proxy is going down, so it also restores the terminal mode.
//!
//! The terminal comes first, then a report is written to the state directory.
//!
//! The hook runs on the panicking thread with whatever locks that thread
//! holds, so it must never wait for one. Everything it needs is stored ahead
//! of time in atomics or `OnceLock`s, and it writes to the terminal with
//! write(2) rather than through `std::io::Stdout`.
//!
//! Reports must not contain what the user typed. Two sources could carry it:
//! panic messages (`unwrap` on an `Err` quotes the error) and log lines
//! (script generators log their argv). See [`describe_payload`] and
//! [`note_log_event`].

use std::any::Any;
use std::cell::Cell;
use std::fmt::Write as _;
use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::task::Poll;
use std::time::{SystemTime, UNIX_EPOCH};

use gc_overlay::types::PopupLayout;

/// Reports kept in the state directory; older ones are deleted.
const MAX_KEPT_REPORTS: usize = 10;

/// Reports one process may write, so that a panic on every keystroke can't
/// push the interesting first report out of the directory.
const MAX_REPORTS_PER_PROCESS: u32 = 5;

const REPORT_PREFIX: &str = "crash-";
const REPORT_SUFFIX: &str = ".log";

struct Setup {
    build: &'static str,
    /// Resolved at startup: the proxy follows the shell's `cd`s, and the hook
    /// must not take the environment lock.
    report_dir: Option<PathBuf>,
}

static SETUP: OnceLock<Setup> = OnceLock::new();
static TERMINAL: OnceLock<String> = OnceLock::new();
static ORIGINAL_TERMIOS: OnceLock<libc::termios> = OnceLock::new();
static REPORTS_WRITTEN: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Nothing catches the panic, or only the runtime does.
    Uncontained,
    /// Part of the suggestion path; may hold the handler or parser lock.
    SuggestionPath(&'static str),
    /// One completion provider; holds no proxy lock.
    Provider(&'static str),
}

thread_local! {
    static SCOPE: Cell<Scope> = const { Cell::new(Scope::Uncontained) };
    static OWNS_TERMINAL: Cell<bool> = const { Cell::new(false) };
    /// Set by the hook, cleared once the panic is caught. A second panic in
    /// between comes from a destructor and aborts the process.
    static UNWINDING: Cell<bool> = const { Cell::new(false) };
}

/// The contained code panicked. The hook has already written the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Panicked;

/// Install the proxy's panic hook. `build` identifies the version and commit.
///
/// The previous hook is not chained: the default one prints to stderr, which
/// is the terminal the user's shell is running in.
pub fn install(build: &'static str) {
    let setup = Setup {
        build,
        report_dir: gc_config::state_dir(),
    };
    if SETUP.set(setup).is_ok() {
        std::panic::set_hook(Box::new(on_panic));
    }
}

/// Run a piece of the suggestion path, catching a panic in it.
pub(crate) fn contain<T>(component: &'static str, f: impl FnOnce() -> T) -> Result<T, Panicked> {
    in_scope(Scope::SuggestionPath(component), f)
}

/// [`contain`] for a future.
pub(crate) async fn contain_future<F: Future>(
    component: &'static str,
    future: F,
) -> Result<F::Output, Panicked> {
    in_scope_future(Scope::SuggestionPath(component), future).await
}

/// Run one completion provider, catching a panic in it.
pub(crate) async fn contain_provider<F: Future>(
    component: &'static str,
    future: F,
) -> Result<F::Output, Panicked> {
    in_scope_future(Scope::Provider(component), future).await
}

fn in_scope<T>(scope: Scope, f: impl FnOnce() -> T) -> Result<T, Panicked> {
    let outer = SCOPE.replace(scope);
    // Unwind safety: callers either never touch the state again (the handler
    // and parser locks are poisoned) or only shared state that recovers from
    // poisoning by itself.
    let result = catch_unwind(AssertUnwindSafe(f));
    SCOPE.set(outer);
    result.map_err(|_| {
        UNWINDING.set(false);
        Panicked
    })
}

async fn in_scope_future<F: Future>(scope: Scope, future: F) -> Result<F::Output, Panicked> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(
        move |cx| match in_scope(scope, || future.as_mut().poll(cx)) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(panicked) => Poll::Ready(Err(panicked)),
        },
    )
    .await
}

/// Record that this thread is about to put the terminal into raw mode, and
/// the mode to go back to.
pub(crate) fn claim_terminal() {
    OWNS_TERMINAL.set(true);
    // SAFETY: `mode` is a valid out-pointer; it is only read on success.
    unsafe {
        let mut mode = std::mem::zeroed::<libc::termios>();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut mode) == 0 {
            let _ = ORIGINAL_TERMIOS.set(mode);
        }
    }
}

pub(crate) fn release_terminal() {
    OWNS_TERMINAL.set(false);
}

pub(crate) fn set_terminal_description(description: String) {
    let _ = TERMINAL.set(description);
}

// --- Overlay area -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Area {
    pub(crate) row: u16,
    pub(crate) col: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

/// What the popup and its description box cover on screen, packed so the
/// hook reads each without a lock. 0 means nothing.
static OVERLAY: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn pack(area: Option<Area>) -> u64 {
    match area {
        Some(a) if a.width > 0 && a.height > 0 => {
            u64::from(a.row) << 48
                | u64::from(a.col) << 32
                | u64::from(a.width) << 16
                | u64::from(a.height)
        }
        _ => 0,
    }
}

fn unpack(packed: u64) -> Option<Area> {
    (packed != 0).then_some(Area {
        row: (packed >> 48) as u16,
        col: (packed >> 32) as u16,
        width: (packed >> 16) as u16,
        height: packed as u16,
    })
}

pub(crate) fn set_overlay_areas(popup: Option<Area>, detail: Option<Area>) {
    OVERLAY[0].store(pack(popup), Ordering::Release);
    OVERLAY[1].store(pack(detail), Ordering::Release);
}

/// The proxy turned color-scheme reports on (see `background`).
static SCHEME_REPORTS: AtomicBool = AtomicBool::new(false);

pub(crate) fn scheme_reports_enabled() {
    SCHEME_REPORTS.store(true, Ordering::Release);
}

/// Bytes that stop color-scheme reports, once if the proxy turned them on.
/// Nobody would keep them from the shell after this.
pub(crate) fn take_scheme_reports_off() -> &'static [u8] {
    if SCHEME_REPORTS.swap(false, Ordering::AcqRel) {
        b"\x1b[?2031l"
    } else {
        b""
    }
}

/// Bytes that take the overlay off the screen and undo the proxy's terminal
/// modes, empty if there is nothing to do. Each area is handed out once, so a
/// later caller can't blank out what the shell has drawn there since.
pub(crate) fn take_terminal_cleanup() -> Vec<u8> {
    let mut bytes = cleanup_bytes(
        OVERLAY
            .iter()
            .filter_map(|slot| unpack(slot.swap(0, Ordering::AcqRel))),
    );
    bytes.extend_from_slice(take_scheme_reports_off());
    bytes
}

fn cleanup_bytes(areas: impl Iterator<Item = Area>) -> Vec<u8> {
    let mut buf = Vec::new();
    for area in areas {
        let layout = PopupLayout {
            start_row: area.row,
            start_col: area.col,
            width: area.width,
            height: area.height,
            scroll_deficit: 0,
        };
        gc_overlay::clear_popup_unframed(&mut buf, &layout);
    }
    buf
}

// --- Recent log events ------------------------------------------------------

struct LogSlot {
    metadata: AtomicPtr<tracing::Metadata<'static>>,
    at_ms: AtomicU64,
}

static LOG: [LogSlot; 32] = [const {
    LogSlot {
        metadata: AtomicPtr::new(std::ptr::null_mut()),
        at_ms: AtomicU64::new(0),
    }
}; 32];
static LOG_NEXT: AtomicUsize = AtomicUsize::new(0);

/// Remember a log event for the next crash report.
///
/// Only the event's static metadata is kept (level and source location),
/// never its message or fields: those can hold generator argv, paths and
/// stderr. The location is enough to find the message in the source.
pub fn note_log_event(metadata: &'static tracing::Metadata<'static>) {
    let slot = &LOG[LOG_NEXT.fetch_add(1, Ordering::Relaxed) % LOG.len()];
    slot.at_ms.store(now_ms(), Ordering::Relaxed);
    slot.metadata
        .store(std::ptr::from_ref(metadata).cast_mut(), Ordering::Release);
}

fn write_log_events(out: &mut String) {
    let next = LOG_NEXT.load(Ordering::Relaxed);
    for offset in 0..LOG.len() {
        let slot = &LOG[(next + offset) % LOG.len()];
        // SAFETY: the pointer is null or came from a `&'static Metadata`.
        let Some(metadata) = (unsafe { slot.metadata.load(Ordering::Acquire).as_ref() }) else {
            continue;
        };
        let _ = writeln!(
            out,
            "  {} {:<5} {} {}:{}",
            Timestamp::from_ms(slot.at_ms.load(Ordering::Relaxed)).rfc3339(),
            metadata.level(),
            metadata.target(),
            metadata.file().unwrap_or("?"),
            metadata.line().unwrap_or(0),
        );
    }
}

// --- The hook ---------------------------------------------------------------

fn on_panic(info: &PanicHookInfo<'_>) {
    let scope = SCOPE.get();
    let already_unwinding = UNWINDING.replace(scope != Scope::Uncontained);
    let takes_proxy_down = match scope {
        Scope::Uncontained => OWNS_TERMINAL.get(),
        _ => already_unwinding,
    };

    if takes_proxy_down || matches!(scope, Scope::SuggestionPath(_)) {
        // Clear before ending the synchronized update, so that a frame the
        // panic left open covers the clearing.
        let mut bytes = take_terminal_cleanup();
        gc_overlay::ansi::end_sync(&mut bytes);
        if takes_proxy_down {
            bytes.extend_from_slice(b"\x1b[0m\x1b[?25h");
        }
        write_to_terminal(&bytes);
    }
    if takes_proxy_down {
        if let Some(mode) = ORIGINAL_TERMIOS.get() {
            // SAFETY: `mode` was filled in by tcgetattr.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, mode) };
        }
    }

    if REPORTS_WRITTEN.fetch_add(1, Ordering::Relaxed) >= MAX_REPORTS_PER_PROCESS {
        return;
    }
    let Some(setup) = SETUP.get() else { return };
    let Some(dir) = &setup.report_dir else { return };
    let effect = match scope {
        _ if takes_proxy_down => "the proxy stopped",
        Scope::SuggestionPath(_) => {
            "completions turned off for the session; the shell kept running"
        }
        Scope::Provider(_) => "this completion source turned off for the session",
        Scope::Uncontained => "the background task stopped; the proxy kept running",
    };
    let component = match scope {
        Scope::SuggestionPath(name) | Scope::Provider(name) => name,
        Scope::Uncontained if takes_proxy_down => "main loop",
        Scope::Uncontained => "background task",
    };
    let now = Timestamp::from_ms(now_ms());
    let report = format_report(setup.build, &now, component, effect, info);
    let _ = save_report(dir, &now, &report);
}

fn write_to_terminal(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a live slice. Not `std::io::stdout()`: its lock
        // may be held by a thread that waits for a lock we hold.
        let n = unsafe { libc::write(libc::STDOUT_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        if n <= 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        bytes = &bytes[n as usize..];
    }
}

fn format_report(
    build: &str,
    now: &Timestamp,
    component: &str,
    effect: &str,
    info: &PanicHookInfo<'_>,
) -> String {
    let mut out = String::with_capacity(4096);
    let _ = writeln!(out, "ghost-complete crash report");
    let _ = writeln!(out);
    let _ = writeln!(out, "version:    {build}");
    let _ = writeln!(out, "time:       {}", now.rfc3339());
    let _ = writeln!(
        out,
        "system:     {} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = writeln!(
        out,
        "terminal:   {}",
        TERMINAL.get().map_or("not detected yet", String::as_str)
    );
    let _ = writeln!(out, "component:  {component}");
    let _ = writeln!(
        out,
        "thread:     {}",
        std::thread::current().name().unwrap_or("unnamed")
    );
    let _ = writeln!(out, "effect:     {effect}");
    match info.location() {
        Some(location) => {
            let _ = writeln!(out, "location:   {location}");
        }
        None => {
            let _ = writeln!(out, "location:   unknown");
        }
    }
    let _ = writeln!(out, "message:    {}", describe_payload(info.payload()));
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "recent log events (messages left out, they can quote commands):"
    );
    write_log_events(&mut out);
    let _ = writeln!(out);
    // Release binaries are stripped, so their frames are bare addresses. With
    // the load address they can be resolved against an unstripped build.
    let _ = writeln!(out, "loaded at:  {:#x}", image_base());
    let _ = writeln!(out, "backtrace:");
    let _ = writeln!(out, "{:#}", std::backtrace::Backtrace::force_capture());
    out
}

/// The panic message, if it can't quote what the user typed.
///
/// Literal messages are fixed at compile time. Of the formatted ones, only
/// the standard library's index and range checks are known to contain nothing
/// but numbers.
fn describe_payload(payload: &(dyn Any + Send)) -> &str {
    const NUMBERS_ONLY: [&str; 4] = [
        "index out of bounds: the len is ",
        "range start index ",
        "range end index ",
        "slice index starts at ",
    ];
    if let Some(literal) = payload.downcast_ref::<&'static str>() {
        return literal;
    }
    match payload.downcast_ref::<String>() {
        Some(message) if NUMBERS_ONLY.iter().any(|p| message.starts_with(p)) => message,
        _ => "left out, it can quote the command line (see location)",
    }
}

fn image_base() -> usize {
    // SAFETY: `info` is a valid out-pointer, and is all zeroes if dladdr
    // doesn't fill it in.
    unsafe {
        let mut info = std::mem::zeroed::<libc::Dl_info>();
        libc::dladdr(on_panic as *const libc::c_void, &mut info);
        info.dli_fbase as usize
    }
}

// --- Report files -----------------------------------------------------------

fn save_report(dir: &Path, now: &Timestamp, report: &str) -> std::io::Result<PathBuf> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // The pid keeps two proxies that crash together apart.
    let path = dir.join(format!(
        "{REPORT_PREFIX}{}-{}{REPORT_SUFFIX}",
        now.compact(),
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(report.as_bytes())?;

    let mut reports = report_paths(dir);
    reports.truncate(reports.len().saturating_sub(MAX_KEPT_REPORTS));
    for old in reports {
        let _ = std::fs::remove_file(old);
    }
    Ok(path)
}

/// Crash reports in `dir`, oldest first: the names sort by time.
fn report_paths(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with(REPORT_PREFIX) && name.ends_with(REPORT_SUFFIX)).then(|| entry.path())
        })
        .collect();
    paths.sort();
    paths
}

/// The most recent crash report in the state directory.
pub fn latest_report() -> Option<PathBuf> {
    report_paths(&gc_config::state_dir()?).pop()
}

// --- Time -------------------------------------------------------------------

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A UTC time.
struct Timestamp {
    tm: libc::tm,
    ms: u64,
}

impl Timestamp {
    fn from_ms(ms: u64) -> Self {
        let seconds = (ms / 1000) as libc::time_t;
        // SAFETY: both pointers are valid; `tm` is plain data, and stays all
        // zeroes if the conversion fails.
        let tm = unsafe {
            let mut tm = std::mem::zeroed::<libc::tm>();
            libc::gmtime_r(&seconds, &mut tm);
            tm
        };
        Self { tm, ms: ms % 1000 }
    }

    fn rfc3339(&self) -> String {
        let tm = &self.tm;
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            self.ms
        )
    }

    /// For file names.
    fn compact(&self) -> String {
        self.rfc3339().replace(['-', ':'], "")
    }
}

// --- Test support -----------------------------------------------------------

/// Panic here if a test asked for it through `GHOST_COMPLETE_TEST_PANIC`.
/// Compiled out of release builds.
#[inline(always)]
pub(crate) fn test_panic(point: &'static str) {
    #[cfg(debug_assertions)]
    {
        static REQUESTED: OnceLock<Option<String>> = OnceLock::new();
        let requested = REQUESTED.get_or_init(|| std::env::var("GHOST_COMPLETE_TEST_PANIC").ok());
        if requested.as_deref() == Some(point) {
            // Formatted, like a panic that quotes the command line would be.
            panic!("requested at {point}: SECRET-COMMAND-LINE");
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = point;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The payload of a real panic, so the tests follow the standard
    /// library's wording.
    fn payload_of(f: impl FnOnce()) -> Box<dyn Any + Send> {
        catch_unwind(AssertUnwindSafe(f)).expect_err("must panic")
    }

    #[test]
    fn literal_and_numeric_panic_messages_are_reported() {
        let literal = payload_of(|| panic!("a literal message"));
        assert_eq!(describe_payload(&*literal), "a literal message");

        let items = [1, 2, 3];
        let index = std::hint::black_box(7);
        let out_of_bounds = payload_of(|| {
            std::hint::black_box(items[index]);
        });
        assert_eq!(
            describe_payload(&*out_of_bounds),
            "index out of bounds: the len is 3 but the index is 7"
        );
    }

    #[test]
    fn panic_messages_that_can_quote_the_buffer_are_left_out() {
        let buffer = String::from("mysql -phunter2");
        let failure: Result<(), String> = std::hint::black_box(Err(buffer.clone()));
        let unwrapped = payload_of(|| failure.unwrap());
        let raw = unwrapped.downcast_ref::<String>().expect("formatted");
        assert!(raw.contains("hunter2"), "precondition: std quotes it");
        assert!(!describe_payload(&*unwrapped).contains("hunter2"));

        let formatted = payload_of(|| panic!("bad buffer {buffer}"));
        assert!(!describe_payload(&*formatted).contains("hunter2"));
    }

    #[test]
    fn log_events_are_reported_without_their_content() {
        struct Recorder;
        impl tracing::Subscriber for Recorder {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                note_log_event(event.metadata());
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        tracing::subscriber::with_default(Recorder, || {
            tracing::warn!(argv = "hunter2", "script hunter2 failed");
        });
        let mut out = String::new();
        write_log_events(&mut out);
        assert!(out.contains("WARN") && out.contains("crash.rs:"), "{out}");
        assert!(!out.contains("hunter2"), "{out}");
    }

    #[test]
    fn overlay_area_round_trips_through_its_packed_form() {
        let area = Area {
            row: 0,
            col: 0,
            width: 60,
            height: u16::MAX,
        };
        assert_eq!(unpack(pack(Some(area))), Some(area));
        assert_eq!(unpack(pack(None)), None);
        let empty = Area { width: 0, ..area };
        assert_eq!(unpack(pack(Some(empty))), None);
    }

    #[test]
    fn cleanup_blanks_exactly_the_area() {
        let area = Area {
            row: 4,
            col: 2,
            width: 3,
            height: 2,
        };
        assert_eq!(
            cleanup_bytes([area].into_iter()),
            b"\x1b7\x1b[5;3H   \x1b[6;3H   \x1b8"
        );
        assert!(cleanup_bytes(std::iter::empty()).is_empty());
    }

    #[test]
    fn reports_are_private_and_only_the_newest_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("ghost-complete.log"), "log").unwrap();

        let mut last = None;
        for i in 0..MAX_KEPT_REPORTS as u64 + 3 {
            let at = Timestamp::from_ms(1_700_000_000_000 + i * 1000);
            last = Some(save_report(&dir, &at, "report").unwrap());
        }
        let last = last.unwrap();

        let kept = report_paths(&dir);
        assert_eq!(kept.len(), MAX_KEPT_REPORTS);
        assert_eq!(kept.last(), Some(&last));
        let mode = std::fs::metadata(&last).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(dir.join("ghost-complete.log").exists());
    }

    #[test]
    fn timestamps_are_utc() {
        let at = Timestamp::from_ms(1_700_000_000_042);
        assert_eq!(at.rfc3339(), "2023-11-14T22:13:20.042Z");
        assert_eq!(at.compact(), "20231114T221320.042Z");
    }

    #[test]
    fn a_contained_panic_is_caught_and_the_scope_restored() {
        assert_eq!(contain("test", || 7), Ok(7));
        assert_eq!(contain("test", || panic!("boom")), Err::<(), _>(Panicked));
        assert_eq!(SCOPE.get(), Scope::Uncontained);
        assert!(!UNWINDING.get());
    }

    #[tokio::test]
    async fn a_contained_future_can_panic_after_suspending() {
        let result = contain_provider("test", async {
            tokio::task::yield_now().await;
            panic!("boom");
        })
        .await;
        assert_eq!(result, Err::<(), _>(Panicked));
        assert_eq!(contain_future("test", async { 7 }).await, Ok(7));
    }
}
