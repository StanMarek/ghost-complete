//! Loads previews for the description box in the background and keeps the
//! last few.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gc_config::PopupConfig;
use gc_suggest::preview::{PreviewKinds, PreviewTarget};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::crash;

/// Previews kept.
const CAPACITY: usize = 32;
/// Files and branches change; a preview older than this is loaded again, and
/// shown until that is done.
const MAX_AGE: Duration = Duration::from_secs(5);

struct Loaded {
    target: PreviewTarget,
    at: Instant,
    lines: Arc<[String]>,
}

/// Most recently used last.
#[derive(Default)]
struct Cache(VecDeque<Loaded>);

impl Cache {
    fn get(&mut self, target: &PreviewTarget) -> Option<Arc<[String]>> {
        let at = self.0.iter().position(|entry| entry.target == *target)?;
        let entry = self.0.remove(at)?;
        let lines = Arc::clone(&entry.lines);
        self.0.push_back(entry);
        Some(lines)
    }

    fn is_fresh(&self, target: &PreviewTarget) -> bool {
        self.0
            .iter()
            .any(|entry| entry.target == *target && entry.at.elapsed() < MAX_AGE)
    }

    fn insert(&mut self, target: PreviewTarget, lines: Vec<String>) {
        self.0.retain(|entry| entry.target != target);
        if self.0.len() >= CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(Loaded {
            target,
            at: Instant::now(),
            lines: lines.into(),
        });
    }
}

#[derive(Default)]
pub(crate) struct Previews {
    kinds: PreviewKinds,
    max_lines: usize,
    cache: Arc<Mutex<Cache>>,
    loading: Option<(PreviewTarget, AbortHandle)>,
    /// A preview finished loading and hasn't been drawn.
    arrived: Arc<AtomicBool>,
}

pub(crate) enum Preview {
    /// Empty if there is nothing to show.
    Ready(Arc<[String]>),
    Loading,
}

impl Previews {
    pub(crate) fn configure(&mut self, config: &PopupConfig) {
        self.kinds = PreviewKinds {
            files: config.preview && config.preview_files,
            directories: config.preview && config.preview_directories,
            branches: config.preview && config.preview_branches,
        };
        self.max_lines = config.preview_lines.into();
        self.cancel();
        // Loaded with the old line count.
        *lock(&self.cache) = Cache::default();
    }

    pub(crate) fn kinds(&self) -> PreviewKinds {
        self.kinds
    }

    /// The preview of `target`. If it isn't there yet, start loading it,
    /// instead of any other, and fire `notify` when it is.
    pub(crate) fn get(&mut self, target: PreviewTarget, notify: &Arc<Notify>) -> Preview {
        let (known, fresh) = {
            let mut cache = lock(&self.cache);
            (cache.get(&target), cache.is_fresh(&target))
        };
        if !fresh {
            self.load(target, notify);
        }
        known.map_or(Preview::Loading, Preview::Ready)
    }

    /// The preview of `target` if it has been loaded, however old.
    pub(crate) fn loaded(&self, target: &PreviewTarget) -> Arc<[String]> {
        lock(&self.cache).get(target).unwrap_or_default()
    }

    fn load(&mut self, target: PreviewTarget, notify: &Arc<Notify>) {
        if let Some((loading, task)) = &self.loading {
            if *loading == target && !task.is_finished() {
                return;
            }
        }
        self.cancel();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let cache = Arc::clone(&self.cache);
        let arrived = Arc::clone(&self.arrived);
        let notify = Arc::clone(notify);
        let max_lines = self.max_lines;
        let wanted = target.clone();
        let task = runtime.spawn(async move {
            let load = wanted.clone().load(max_lines);
            let lines = crash::contain_provider("preview", load)
                .await
                .unwrap_or_default();
            lock(&cache).insert(wanted, lines);
            arrived.store(true, Ordering::Release);
            notify.notify_one();
        });
        self.loading = Some((target, task.abort_handle()));
    }

    pub(crate) fn cancel(&mut self) {
        if let Some((_, task)) = self.loading.take() {
            task.abort();
        }
    }

    /// Whether a preview has arrived since the last call.
    pub(crate) fn take_arrived(&self) -> bool {
        self.arrived.swap(false, Ordering::AcqRel)
    }
}

fn lock(cache: &Mutex<Cache>) -> MutexGuard<'_, Cache> {
    cache.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(n: usize) -> PreviewTarget {
        PreviewTarget::File(format!("/{n}").into())
    }

    #[test]
    fn the_least_recently_used_preview_goes_first() {
        let mut cache = Cache::default();
        for n in 0..CAPACITY {
            cache.insert(target(n), vec![n.to_string()]);
        }
        assert!(cache.get(&target(0)).is_some());
        cache.insert(target(CAPACITY), Vec::new());
        assert_eq!(cache.0.len(), CAPACITY);
        assert!(cache.get(&target(0)).is_some());
        assert!(cache.get(&target(1)).is_none());
    }

    #[tokio::test]
    async fn asking_for_another_preview_cancels_the_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = |name: &str| {
            std::fs::write(dir.path().join(name), name).unwrap();
            PreviewTarget::File(dir.path().join(name))
        };
        let (a, b) = (file("a"), file("b"));
        let mut previews = Previews::default();
        previews.configure(&PopupConfig {
            preview: true,
            ..Default::default()
        });
        let notify = Arc::new(Notify::new());
        assert!(matches!(previews.get(a.clone(), &notify), Preview::Loading));
        assert!(matches!(previews.get(b.clone(), &notify), Preview::Loading));
        notify.notified().await;
        assert!(previews.take_arrived());
        assert!(!previews.take_arrived());
        let Preview::Ready(lines) = previews.get(b.clone(), &notify) else {
            panic!("not loaded");
        };
        assert_eq!(*lines, ["b"]);
        assert_eq!(*previews.loaded(&b), ["b"]);
        assert!(lock(&previews.cache).get(&a).is_none());
    }
}
