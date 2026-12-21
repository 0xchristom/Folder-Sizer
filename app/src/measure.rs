use crate::settings::{same_path, OwnedHandle, Store};
use crate::{now, wide};
use sizeshelf_engine::Entry;
use std::io;
use std::path::Path;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::{
    CancelWaitableTimer, CreateWaitableTimerW, GetCurrentThread, SetEvent, SetThreadPriority,
    SetWaitableTimer, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
    THREAD_MODE_BACKGROUND_BEGIN,
};
use windows_sys::Win32::UI::Shell::{
    SHChangeNotify, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_FLUSHNOWAIT, SHCNF_PATHW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, RegisterWindowMessageW, HWND_BROADCAST,
};

pub const SNAPSHOT_READY: &str = "SizeShelf.SnapshotReady.v1";

pub enum Outcome {
    Complete(Entry, Option<String>),
    Cancelled,
    Failed(String),
}

fn lower_priority() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

pub fn run(store: &Store, path: &Path, cancel: &AtomicBool, active: &AtomicBool) -> Outcome {
    lower_priority();
    let task = || {
        let mutex = store.mutex("Scanner")?;
        while !cancel.load(Ordering::Acquire) {
            if let Some(_owned) = mutex.acquire(100)? {
                active.store(true, Ordering::Release);
                return Ok(scan(store, path, cancel));
            }
        }
        Ok(Outcome::Cancelled)
    };
    task().unwrap_or_else(Outcome::Failed)
}

pub fn run_due(store: &Store) -> Result<bool, String> {
    Ok(try_due(store, || false)?.unwrap_or(true))
}

fn try_due(store: &Store, should_stop: impl Fn() -> bool) -> Result<Option<bool>, String> {
    let current_time = now();
    if !store.load()?.iter().any(|root| root.due(current_time)) {
        return Ok(Some(true));
    }
    lower_priority();
    let mutex = store.mutex("Scanner")?;
    let Some(_owned) = mutex.acquire(0)? else {
        return Ok(None);
    };
    let cancel = AtomicBool::new(false);
    let mut successful = true;
    for candidate in store
        .load()?
        .into_iter()
        .filter(|root| root.due(current_time))
    {
        if should_stop() {
            break;
        }
        let still_due = store
            .load()?
            .iter()
            .any(|root| same_path(&root.path, &candidate.path) && root.due(now()));
        if still_due {
            successful &= matches!(
                scan(store, &candidate.path, &cancel),
                Outcome::Complete(_, None)
            );
        }
    }
    Ok(Some(successful))
}

pub fn headless(store: &Store, path: &Path) -> bool {
    matches!(
        run(
            store,
            path,
            &AtomicBool::new(false),
            &AtomicBool::new(false)
        ),
        Outcome::Complete(_, _)
    )
}

pub fn scheduler(store: &Store) -> Result<(), String> {
    let stop = store.stop_event()?;
    let singleton = store.mutex("Scheduler")?;
    let Some(_instance) = singleton.acquire(0)? else {
        return Ok(());
    };
    let change = store.change_event()?;
    let timer = OwnedHandle::new(unsafe { CreateWaitableTimerW(null(), 0, null()) })?;
    let events = [stop.0, change.0, timer.0];
    let should_stop = || unsafe { WaitForSingleObject(stop.0, 0) } == WAIT_OBJECT_0;
    let next_due = || {
        store
            .load()
            .map(|roots| roots.iter().filter_map(|root| root.next_due()).min())
    };
    loop {
        if should_stop() {
            return Ok(());
        }
        let current = now();
        let deadline = match next_due() {
            Ok(Some(due)) if due <= current => {
                let _ = try_due(store, should_stop);
                match next_due() {
                    Ok(Some(due)) if due <= now() => Some(now().saturating_add(30)),
                    Ok(due) => due,
                    Err(_) => Some(now().saturating_add(30)),
                }
            }
            Ok(due) => due,
            Err(_) => Some(current.saturating_add(30)),
        };
        if let Some(deadline) = deadline {
            // A positive Windows wait time is absolute UTC, in 100 ns units since 1601.
            let ticks = deadline
                .saturating_add(11_644_473_600)
                .saturating_mul(10_000_000);
            if unsafe { SetWaitableTimer(timer.0, &ticks, 0, None, null(), 0) } == 0 {
                return Err(io::Error::last_os_error().to_string());
            }
        } else {
            unsafe { CancelWaitableTimer(timer.0) };
        }
        let count = if deadline.is_some() { 3 } else { 2 };
        let result = unsafe { WaitForMultipleObjects(count, events.as_ptr(), 0, INFINITE) };
        if result == WAIT_OBJECT_0 {
            return Ok(());
        }
        if result >= WAIT_OBJECT_0 + count {
            return Err(io::Error::last_os_error().to_string());
        }
    }
}

pub fn stop_scheduler(store: &Store) -> Result<(), String> {
    let stop = store.stop_event()?;
    let singleton = store.mutex("Scheduler")?;
    if unsafe { SetEvent(stop.0) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    let _stopped = singleton.acquire(INFINITE)?;
    Ok(())
}

fn scan(store: &Store, path: &Path, cancel: &AtomicBool) -> Outcome {
    if cancel.load(Ordering::Acquire) {
        return Outcome::Cancelled;
    }
    let result = store
        .db()
        .and_then(|db| sizeshelf_engine::scan(&db, path, cancel));
    if result.is_err() && cancel.load(Ordering::Acquire) {
        return Outcome::Cancelled;
    }
    let save_result = store.edit(|roots| {
        let Some(root) = roots.iter_mut().find(|root| same_path(&root.path, path)) else {
            return false;
        };
        root.last_attempt = Some(now());
        root.last_error = result.as_ref().err().cloned();
        true
    });
    match result {
        Ok(entry) => {
            notify_explorer(path);
            Outcome::Complete(entry, save_result.err())
        }
        Err(error) => Outcome::Failed(match save_result {
            Ok(_) => error,
            Err(save_error) => format!("{error}\n\n{save_error}"),
        }),
    }
}

fn notify_explorer(path: &Path) {
    let notify = |event, path: &Path| {
        let name = wide(path.as_os_str());
        unsafe {
            SHChangeNotify(
                event as i32,
                SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
                name.as_ptr().cast(),
                null(),
            )
        };
    };
    notify(SHCNE_UPDATEITEM, path);
    notify(SHCNE_UPDATEDIR, path);
    if let Some(parent) = path.parent() {
        notify(SHCNE_UPDATEDIR, parent);
    }
    let message = unsafe { RegisterWindowMessageW(wide(SNAPSHOT_READY).as_ptr()) };
    if message != 0 {
        unsafe { PostMessageW(HWND_BROADCAST, message, 0, 0) };
    }
}
