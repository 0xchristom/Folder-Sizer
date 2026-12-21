use std::collections::{hash_map::DefaultHasher, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sizeshelf_engine::Reader;
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentThread, ReleaseMutex, SetThreadPriority, WaitForSingleObject,
    THREAD_MODE_BACKGROUND_BEGIN,
};

struct Job {
    view: View,
    children: Vec<PathBuf>,
    force: bool,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone, PartialEq, Eq)]
struct View {
    db: PathBuf,
    parent: PathBuf,
    hours: u32,
    children: u64,
}

struct Active {
    view: View,
    force: bool,
    cancelled: Arc<AtomicBool>,
}

struct Failure {
    db: PathBuf,
    child: PathBuf,
    when: Instant,
}

#[derive(Default)]
struct State {
    pending: Option<Job>,
    active: Option<Active>,
    completed: Option<(View, Instant)>,
    failures: VecDeque<Failure>,
    running: bool,
    stopped: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    pending: None,
    active: None,
    completed: None,
    failures: VecDeque::new(),
    running: false,
    stopped: false,
});
static STOPPED: Condvar = Condvar::new();

pub fn request(db: &Path, parent: &Path, mut children: Vec<PathBuf>, hours: u32, force: bool) {
    if hours == 0 && !force {
        let mut state = STATE.lock().unwrap();
        let keep = |view: &View, forced: bool| forced && view.db == db && view.parent == parent;
        if !state
            .pending
            .as_ref()
            .is_some_and(|job| keep(&job.view, job.force))
        {
            state.pending = None;
        }
        if let Some(active) = &state.active {
            if !keep(&active.view, active.force) {
                active.cancelled.store(true, Ordering::Relaxed);
            }
        }
        return;
    }
    children.retain(|child| child.parent() == Some(parent) && child.file_name().is_some());
    children.sort_unstable();
    children.dedup();
    let mut hasher = DefaultHasher::new();
    children.hash(&mut hasher);
    let view = View {
        db: db.to_path_buf(),
        parent: parent.to_path_buf(),
        hours,
        children: hasher.finish(),
    };

    let mut state = STATE.lock().unwrap();
    let same_view = |candidate: &View| candidate.db == view.db && candidate.parent == view.parent;
    let pending_force = state.pending.as_ref().is_some_and(|job| {
        job.force
            && if force {
                job.view == view
            } else {
                same_view(&job.view)
            }
    });
    let active_force = state.active.as_ref().is_some_and(|active| {
        active.force
            && !active.cancelled.load(Ordering::Relaxed)
            && if force {
                active.view == view
            } else {
                same_view(&active.view)
            }
    });
    if state.stopped || pending_force || active_force || (!force && state.has_view(&view)) {
        return;
    }
    if let Some(active) = &state.active {
        if force
            || active.view.parent != view.parent
            || active.view.db != view.db
            || active.view.hours != hours
        {
            active.cancelled.store(true, Ordering::Relaxed);
        }
    }
    if children.is_empty() {
        state.pending = None;
        if let Some(active) = &state.active {
            active.cancelled.store(true, Ordering::Relaxed);
        }
        return;
    }
    state.pending = Some(Job {
        view,
        children,
        force,
        cancelled: Arc::new(AtomicBool::new(false)),
    });
    if !state.running {
        state.running = thread::Builder::new()
            .name("SizeShelf indexing".into())
            .spawn(worker)
            .is_ok();
        if !state.running {
            state.pending = None;
        }
    }
}

impl State {
    fn has_view(&self, view: &View) -> bool {
        self.pending.as_ref().is_some_and(|job| &job.view == view)
            || self.active.as_ref().is_some_and(|active| {
                &active.view == view && !active.cancelled.load(Ordering::Relaxed)
            })
            || (self.pending.is_none()
                && self.active.is_none()
                && self.completed.as_ref().is_some_and(|(previous, when)| {
                    previous == view && when.elapsed() < Duration::from_secs(3)
                }))
    }

    fn cancel(&mut self) {
        self.pending = None;
        if let Some(active) = &self.active {
            active.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

pub fn busy(parent: &Path) -> bool {
    let state = STATE.lock().unwrap();
    state
        .pending
        .as_ref()
        .is_some_and(|job| job.view.parent == parent)
        || state.active.as_ref().is_some_and(|active| {
            active.view.parent == parent && !active.cancelled.load(Ordering::Relaxed)
        })
}

pub fn cancel() {
    STATE.lock().unwrap().cancel();
}

pub fn shutdown() {
    let mut state = STATE.lock().unwrap();
    state.stopped = true;
    state.cancel();
    drop(
        STOPPED
            .wait_timeout_while(state, Duration::from_secs(2), |state| state.running)
            .unwrap(),
    );
}

fn worker() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    loop {
        let job = {
            let mut state = STATE.lock().unwrap();
            let Some(job) = state.pending.take() else {
                state.running = false;
                STOPPED.notify_all();
                return;
            };
            state.active = Some(Active {
                view: job.view.clone(),
                force: job.force,
                cancelled: job.cancelled.clone(),
            });
            job
        };
        index(&job);
        {
            let mut state = STATE.lock().unwrap();
            state.active = None;
            if !job.cancelled.load(Ordering::Relaxed) {
                state.completed = Some((job.view, Instant::now()));
            }
        }
        crate::panel_updated();
    }
}

fn index(job: &Job) {
    let db = &job.view.db;
    let interval = Duration::from_secs(u64::from(job.view.hours) * 3600);
    let Some(home) = crate::DB.get().unwrap_or(db).parent() else {
        return;
    };
    let Some(scanner) = Scanner::new(home) else {
        return;
    };
    let reader = Reader::open(db).ok();
    let mut notified = Instant::now();
    for child in &job.children {
        if job.cancelled.load(Ordering::Relaxed) {
            break;
        }
        if !job.force && recent_failure(db, child, interval) {
            continue;
        }
        let cached = || {
            reader
                .as_ref()
                .and_then(|reader| reader.lookup(child).ok().flatten())
                .is_some_and(|entry| is_fresh(entry.measured, unix_now(), interval))
        };
        if !job.force && cached() {
            continue;
        }
        let Some(_scan) = scanner.acquire(&job.cancelled) else {
            return;
        };
        // Settings can relocate the database between two children.
        if sizeshelf_engine::database_path(home).as_ref() != Ok(db) {
            return;
        }
        // A foreground scan may have populated the cache while we waited.
        if !job.force
            && sizeshelf_engine::lookup(db, child)
                .ok()
                .flatten()
                .is_some_and(|entry| is_fresh(entry.measured, unix_now(), interval))
        {
            continue;
        }
        match sizeshelf_engine::scan_background(db, child, &job.cancelled) {
            Ok(_) => {
                clear_failure(db, child);
                if notified.elapsed() >= Duration::from_millis(150) {
                    crate::panel_updated();
                    notified = Instant::now();
                }
            }
            Err(_) if !job.cancelled.load(Ordering::Relaxed) => remember_failure(db, child),
            Err(_) => break,
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

fn is_fresh(measured: i64, now: i64, interval: Duration) -> bool {
    measured > 0 && now.saturating_sub(measured) < interval.as_secs() as i64
}

fn recent_failure(db: &Path, child: &Path, interval: Duration) -> bool {
    STATE.lock().unwrap().failures.iter().any(|failure| {
        failure.db == db && failure.child == child && failure.when.elapsed() < interval
    })
}

fn clear_failure(db: &Path, child: &Path) {
    STATE
        .lock()
        .unwrap()
        .failures
        .retain(|failure| failure.db != db || failure.child != child);
}

fn remember_failure(db: &Path, child: &Path) {
    let mut state = STATE.lock().unwrap();
    state
        .failures
        .retain(|failure| failure.db != db || failure.child != child);
    if state.failures.len() >= 512 {
        state.failures.pop_front();
    }
    state.failures.push_back(Failure {
        db: db.to_path_buf(),
        child: child.to_path_buf(),
        when: Instant::now(),
    });
}

struct Scanner(HANDLE);

impl Scanner {
    fn new(home: &Path) -> Option<Self> {
        // Match the native SizeShelf app's per-user scanner lock.
        let mut hasher = DefaultHasher::new();
        home.as_os_str()
            .to_string_lossy()
            .to_lowercase()
            .hash(&mut hasher);
        let name: Vec<_> = format!("Local\\SizeShelf.Scanner.{:016x}", hasher.finish())
            .encode_utf16()
            .chain([0])
            .collect();
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        (!handle.is_null()).then(|| Self(handle))
    }

    fn acquire(&self, cancelled: &AtomicBool) -> Option<Scan<'_>> {
        while !cancelled.load(Ordering::Relaxed) {
            match unsafe { WaitForSingleObject(self.0, 100) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Some(Scan { scanner: self }),
                WAIT_TIMEOUT => {}
                _ => return None,
            }
        }
        None
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct Scan<'a> {
    scanner: &'a Scanner,
}

impl Drop for Scan<'_> {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.scanner.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_interval_checks_the_latest_measurement() {
        let day = Duration::from_secs(86_400);
        let now = 2 * 86_400;
        assert!(is_fresh(now - 86_399, now, day));
        assert!(!is_fresh(now - 86_400, now, day));
        assert!(!is_fresh(0, now, day));
    }
}
