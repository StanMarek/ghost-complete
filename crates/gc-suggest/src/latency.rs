//! Local latency statistics for `ghost-complete status --latency`.
//!
//! The proxy counts how long each stage between a keystroke and its popup
//! takes, in fixed-size histograms, and saves them per session to
//! `latency/` in the state directory. Only counts are kept: nothing about
//! which commands were typed, and generators appear under the name of their
//! kind. Script generators all share one entry, because a spec's name would
//! tell which commands are used.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Sessions kept on disk; the ones saved longest ago are deleted.
const MAX_KEPT_SESSIONS: usize = 20;

/// Changes with the layout of [`Snapshot`] or the bucket boundaries. Files of
/// any other version are ignored.
const FORMAT_VERSION: u32 = 1;

// --- Histogram --------------------------------------------------------------

/// Each power of two is split into this many buckets, so a reported value is
/// within about 6% of the recorded one.
const SUB_BUCKETS: usize = 8;
/// Covers 134 seconds in microseconds, and 134 MB in bytes.
const BUCKETS: usize = 200;

fn bucket_of(value: u64) -> usize {
    if value < SUB_BUCKETS as u64 {
        return value as usize;
    }
    let shift = value.ilog2() as usize - SUB_BUCKETS.ilog2() as usize;
    let index = (shift + 1) * SUB_BUCKETS + ((value >> shift) as usize & (SUB_BUCKETS - 1));
    index.min(BUCKETS - 1)
}

/// The middle of a bucket.
fn value_of(bucket: usize) -> u64 {
    if bucket < SUB_BUCKETS {
        return bucket as u64;
    }
    let shift = bucket / SUB_BUCKETS - 1;
    let low = ((SUB_BUCKETS + bucket % SUB_BUCKETS) as u64) << shift;
    low + ((1u64 << shift) - 1) / 2
}

struct Histogram([AtomicU32; BUCKETS]);

impl Histogram {
    const fn new() -> Self {
        Self([const { AtomicU32::new(0) }; BUCKETS])
    }

    fn record(&self, value: u64) {
        self.0[bucket_of(value)].fetch_add(1, Ordering::Relaxed);
    }

    fn record_duration(&self, duration: Duration) {
        self.record(duration.as_micros() as u64);
    }

    fn snapshot(&self) -> Distribution {
        Distribution(
            self.0
                .iter()
                .enumerate()
                .map(|(bucket, count)| (bucket, u64::from(count.load(Ordering::Relaxed))))
                .filter(|(_, count)| *count > 0)
                .collect(),
        )
    }
}

/// The non-empty buckets of a histogram: bucket number to count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Distribution(BTreeMap<usize, u64>);

impl Distribution {
    pub fn count(&self) -> u64 {
        self.0.values().fold(0, |sum, n| sum.saturating_add(*n))
    }

    /// The value that `percent` of the recorded ones don't exceed: microseconds
    /// or bytes. `None` if nothing was recorded.
    pub fn percentile(&self, percent: u32) -> Option<u64> {
        let rank = (u128::from(self.count()) * u128::from(percent)).div_ceil(100);
        let mut seen = 0u128;
        for (bucket, count) in &self.0 {
            seen += u128::from(*count);
            if seen >= rank {
                return Some(value_of(*bucket));
            }
        }
        None
    }

    fn merge(&mut self, other: &Self) {
        for (bucket, count) in &other.0 {
            // Files can be damaged; don't let one invent a bucket.
            if *bucket < BUCKETS {
                let total = self.0.entry(*bucket).or_default();
                *total = total.saturating_add(*count);
            }
        }
    }
}

// --- Recording --------------------------------------------------------------

struct GeneratorRecorder {
    durations: Histogram,
    timeouts: AtomicU32,
    failures: AtomicU32,
}

/// Counts for one session.
struct Recorder {
    keystroke_to_trigger: Histogram,
    sync_suggest: Histogram,
    first_paint: Histogram,
    bytes_per_render: Histogram,
    /// Locked once per generator run, never on the keystroke path.
    generators: Mutex<BTreeMap<&'static str, Box<GeneratorRecorder>>>,
    /// Microseconds since [`epoch`] at the latest keystroke that hasn't led to
    /// a trigger yet; 0 for none.
    keystroke: AtomicU64,
    /// The same for the latest one that has, until its popup is painted.
    awaiting_paint: AtomicU64,
}

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Never 0, which stands for "none".
fn micros_since_epoch(at: Instant) -> u64 {
    at.saturating_duration_since(epoch()).as_micros() as u64 + 1
}

impl Recorder {
    const fn new() -> Self {
        Self {
            keystroke_to_trigger: Histogram::new(),
            sync_suggest: Histogram::new(),
            first_paint: Histogram::new(),
            bytes_per_render: Histogram::new(),
            generators: Mutex::new(BTreeMap::new()),
            keystroke: AtomicU64::new(0),
            awaiting_paint: AtomicU64::new(0),
        }
    }

    fn keystroke(&self, at: Instant) {
        // A popup still to come for an older keystroke is not an answer to
        // this one.
        self.awaiting_paint.store(0, Ordering::Relaxed);
        self.keystroke
            .store(micros_since_epoch(at), Ordering::Relaxed);
    }

    fn triggered(&self, now: Instant) {
        // 0 also when the shell triggered this one, by reporting a new
        // directory for example.
        let keystroke = self.keystroke.swap(0, Ordering::Relaxed);
        if keystroke != 0 {
            self.keystroke_to_trigger
                .record(micros_since_epoch(now).saturating_sub(keystroke));
            self.awaiting_paint.store(keystroke, Ordering::Relaxed);
        }
    }

    fn rendered(&self, bytes: usize, now: Instant) {
        self.bytes_per_render.record(bytes as u64);
        let keystroke = self.awaiting_paint.swap(0, Ordering::Relaxed);
        if keystroke != 0 {
            self.first_paint
                .record(micros_since_epoch(now).saturating_sub(keystroke));
        }
    }

    fn lock_generators(&self) -> MutexGuard<'_, BTreeMap<&'static str, Box<GeneratorRecorder>>> {
        self.generators
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn generator_done(&self, name: &'static str, took: Duration, outcome: Outcome) {
        if outcome == Outcome::Cached {
            return;
        }
        let mut generators = self.lock_generators();
        let generator = generators.entry(name).or_insert_with(|| {
            Box::new(GeneratorRecorder {
                durations: Histogram::new(),
                timeouts: AtomicU32::new(0),
                failures: AtomicU32::new(0),
            })
        });
        generator.durations.record_duration(took);
        match outcome {
            Outcome::TimedOut => generator.timeouts.fetch_add(1, Ordering::Relaxed),
            Outcome::Failed => generator.failures.fetch_add(1, Ordering::Relaxed),
            Outcome::Completed | Outcome::Cached => 0,
        };
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            version: FORMAT_VERSION,
            keystroke_to_trigger_us: self.keystroke_to_trigger.snapshot(),
            sync_suggest_us: self.sync_suggest.snapshot(),
            first_paint_us: self.first_paint.snapshot(),
            bytes_per_render: self.bytes_per_render.snapshot(),
            generators: self
                .lock_generators()
                .iter()
                .map(|(name, generator)| {
                    let stats = GeneratorStats {
                        durations_us: generator.durations.snapshot(),
                        timeouts: generator.timeouts.load(Ordering::Relaxed).into(),
                        failures: generator.failures.load(Ordering::Relaxed).into(),
                    };
                    ((*name).to_owned(), stats)
                })
                .collect(),
        }
    }
}

static SESSION: Recorder = Recorder::new();

/// A key was read from the terminal at `at`.
pub fn keystroke(at: Instant) {
    SESSION.keystroke(at);
}

/// Suggestions are about to be computed for the current command line.
pub fn triggered() {
    SESSION.triggered(Instant::now());
}

/// The popup was written to the terminal.
pub fn rendered(bytes: usize) {
    SESSION.rendered(bytes, Instant::now());
}

/// Time the synchronous part of computing suggestions.
pub fn sync_suggest<T>(f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = f();
    SESSION.sync_suggest.record_duration(start.elapsed());
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Completed,
    /// Answered from a cache, which says nothing about the generator.
    Cached,
    TimedOut,
    Failed,
}

tokio::task_local! {
    /// Generators turn most errors into "no suggestions" where they happen.
    /// This carries what went wrong up to [`generator`].
    static OUTCOME: Cell<Outcome>;
}

/// Time a generator run. A run that the next keystroke cancels isn't counted.
pub(crate) async fn generator<T>(
    name: &'static str,
    run: impl Future<Output = Result<T>>,
) -> Result<T> {
    let start = Instant::now();
    let (result, outcome) = OUTCOME
        .scope(Cell::new(Outcome::Completed), async {
            let result = run.await;
            (result, OUTCOME.with(Cell::get))
        })
        .await;
    let outcome = match outcome {
        Outcome::Completed if result.is_err() => Outcome::Failed,
        outcome => outcome,
    };
    SESSION.generator_done(name, start.elapsed(), outcome);
    result
}

/// The current generator run gave up waiting for something.
pub fn timed_out() {
    let _ = OUTCOME.try_with(|outcome| outcome.set(Outcome::TimedOut));
}

/// The current generator run hit an error. A timeout that caused it stands.
pub fn failed() {
    let _ = OUTCOME.try_with(|outcome| {
        if outcome.get() != Outcome::TimedOut {
            outcome.set(Outcome::Failed);
        }
    });
}

/// The current generator run was answered from a cache.
pub(crate) fn cached() {
    let _ = OUTCOME.try_with(|outcome| outcome.set(Outcome::Cached));
}

// --- Persistence ------------------------------------------------------------

/// The statistics of one session, or of several merged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    version: u32,
    pub keystroke_to_trigger_us: Distribution,
    pub sync_suggest_us: Distribution,
    pub first_paint_us: Distribution,
    pub bytes_per_render: Distribution,
    pub generators: BTreeMap<String, GeneratorStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratorStats {
    pub durations_us: Distribution,
    pub timeouts: u64,
    pub failures: u64,
}

impl Snapshot {
    fn merge(&mut self, other: &Self) {
        self.keystroke_to_trigger_us
            .merge(&other.keystroke_to_trigger_us);
        self.sync_suggest_us.merge(&other.sync_suggest_us);
        self.first_paint_us.merge(&other.first_paint_us);
        self.bytes_per_render.merge(&other.bytes_per_render);
        for (name, stats) in &other.generators {
            let total = self.generators.entry(name.clone()).or_default();
            total.durations_us.merge(&stats.durations_us);
            total.timeouts = total.timeouts.saturating_add(stats.timeouts);
            total.failures = total.failures.saturating_add(stats.failures);
        }
    }
}

fn sessions_dir() -> Option<PathBuf> {
    gc_config::state_dir().map(|dir| dir.join("latency"))
}

/// Save this session's statistics, unless nothing changed since the last time.
/// Does file I/O: not for the keystroke path.
pub fn save_session() -> Result<()> {
    static SAVED: Mutex<Option<Snapshot>> = Mutex::new(None);
    static FILE_NAME: OnceLock<String> = OnceLock::new();

    let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
    let snapshot = SESSION.snapshot();
    let nothing = Snapshot {
        version: FORMAT_VERSION,
        ..Snapshot::default()
    };
    if snapshot == *saved.as_ref().unwrap_or(&nothing) {
        return Ok(());
    }
    // One file per proxy, so that several running at once don't overwrite
    // each other. The time keeps a reused pid from replacing an old session.
    let file_name = FILE_NAME.get_or_init(|| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!("{}-{}.json", now.as_millis(), std::process::id())
    });
    let dir = sessions_dir().context("no home directory")?;
    save_to(&dir, file_name, &snapshot)?;
    *saved = Some(snapshot);
    Ok(())
}

fn save_to(dir: &Path, file_name: &str, snapshot: &Snapshot) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    // Created with mode 0600.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, snapshot)?;
    file.persist(dir.join(file_name))?;

    // Includes temporary files that a killed proxy left behind.
    let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.metadata().ok()?.modified().ok()?, entry.path()))
        })
        .collect();
    files.sort();
    for (_, old) in files.iter().rev().skip(MAX_KEPT_SESSIONS) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

/// The saved sessions merged into one, and how many there are.
pub fn load_sessions() -> (Snapshot, usize) {
    sessions_dir().map_or_else(Default::default, |dir| load_from(&dir))
}

fn load_from(dir: &Path) -> (Snapshot, usize) {
    let mut merged = Snapshot::default();
    let mut sessions = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let session = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice::<Snapshot>(&bytes)?));
        match session {
            Ok(session) if session.version == FORMAT_VERSION => {
                merged.merge(&session);
                sessions += 1;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("skipping latency file {}: {e}", path.display()),
        }
    }
    (merged, sessions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn recorded(values: impl IntoIterator<Item = u64>) -> Distribution {
        let histogram = Histogram::new();
        values.into_iter().for_each(|v| histogram.record(v));
        histogram.snapshot()
    }

    #[test]
    fn buckets_are_contiguous_and_values_stay_within_7_percent() {
        let mut previous = 0;
        for value in 0..200_000u64 {
            let bucket = bucket_of(value);
            assert!(bucket == previous || bucket == previous + 1, "at {value}");
            previous = bucket;
            let error = value_of(bucket).abs_diff(value) as f64;
            assert!(error <= value as f64 * 0.07, "{value} in {bucket}");
        }
        assert_eq!(bucket_of((1 << 27) - 1), BUCKETS - 1);
        assert_eq!(bucket_of(u64::MAX), BUCKETS - 1);
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let d = recorded([1; 94].into_iter().chain([5; 5]).chain([7]));
        assert_eq!(d.count(), 100);
        assert_eq!(d.percentile(50), Some(1));
        assert_eq!(d.percentile(95), Some(5));
        assert_eq!(d.percentile(99), Some(5));
        assert_eq!(d.percentile(100), Some(7));
        assert_eq!(recorded([3]).percentile(50), Some(3));
        assert_eq!(recorded([]).percentile(50), None);
    }

    #[test]
    fn a_keystroke_is_followed_to_its_trigger_and_first_paint_once() {
        let recorder = Recorder::new();
        let start = epoch() + Duration::from_secs(1);
        let at = |us| start + Duration::from_micros(us);

        // Not caused by a keystroke.
        recorder.triggered(at(0));
        recorder.rendered(100, at(1));
        recorder.keystroke(at(10));
        recorder.triggered(at(13));
        recorder.rendered(100, at(15));
        // Results merged in later: neither a trigger nor a first paint.
        recorder.rendered(100, at(5_000));
        // Overtaken by the next keystroke before its popup came.
        recorder.keystroke(at(6_000));
        recorder.triggered(at(6_002));
        recorder.keystroke(at(6_003));
        recorder.rendered(100, at(9_000));

        let snapshot = recorder.snapshot();
        assert_eq!(snapshot.keystroke_to_trigger_us, recorded([3, 2]));
        assert_eq!(snapshot.first_paint_us, recorded([5]));
        assert_eq!(snapshot.bytes_per_render.count(), 4);
    }

    #[tokio::test]
    async fn swallowed_errors_are_counted() {
        async fn run(name: &'static str, mark: fn(), result: Result<()>) {
            let _ = generator(name, async {
                tokio::task::yield_now().await;
                mark();
                result
            })
            .await;
        }
        run("test_a", || (), Ok(())).await;
        run("test_a", timed_out, Ok(())).await;
        run("test_a", failed, Ok(())).await;
        run("test_a", || (), Err(anyhow::anyhow!("surfaced"))).await;
        let timed_out_then_failed = || {
            timed_out();
            failed();
        };
        run("test_a", timed_out_then_failed, Ok(())).await;
        run("test_b", cached, Ok(())).await;

        let generators = SESSION.snapshot().generators;
        let a = &generators["test_a"];
        assert_eq!((a.durations_us.count(), a.timeouts, a.failures), (5, 2, 2));
        assert!(!generators.contains_key("test_b"));
        // Outside a run these do nothing.
        failed();
    }

    #[test]
    fn sessions_are_private_bounded_and_merged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("latency");
        let recorder = Recorder::new();
        recorder.sync_suggest.record(5);
        recorder.generator_done("script", Duration::from_micros(7), Outcome::TimedOut);
        let snapshot = recorder.snapshot();
        for i in 0..MAX_KEPT_SESSIONS + 3 {
            let name = format!("{i}-1.json");
            save_to(&dir, &name, &snapshot).unwrap();
            // The order must not depend on the clock's resolution.
            let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i as u64);
            let file = std::fs::File::options().write(true).open(dir.join(&name));
            file.unwrap().set_modified(at).unwrap();
        }
        // Saving the same session again replaces its file.
        let last = format!("{}-1.json", MAX_KEPT_SESSIONS + 2);
        save_to(&dir, &last, &snapshot).unwrap();

        assert!(!dir.join("0-1.json").exists());
        let mode = std::fs::metadata(dir.join(&last)).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        let (merged, sessions) = load_from(&dir);
        assert_eq!(sessions, MAX_KEPT_SESSIONS);
        assert_eq!(merged.sync_suggest_us.count(), sessions as u64);
        assert_eq!(merged.generators["script"].timeouts, sessions as u64);
    }

    #[test]
    fn damaged_and_unknown_files_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| std::fs::write(tmp.path().join(name), body).unwrap();
        write("1-1.json", "{");
        write("2-1.json", r#"{"version": 99}"#);
        write(
            "3-1.json",
            r#"{"version":1,"keystroke_to_trigger_us":{},"sync_suggest_us":{"3":18446744073709551615,"9999":1},
                "first_paint_us":{},"bytes_per_render":{},"generators":{}}"#,
        );
        write(".tmpabc", "partial");
        let (mut merged, sessions) = load_from(tmp.path());
        assert_eq!(sessions, 1);
        assert_eq!(merged.sync_suggest_us.percentile(99), Some(3));
        let again = merged.clone();
        merged.merge(&again);
        assert_eq!(merged.sync_suggest_us.count(), u64::MAX);
    }
}
