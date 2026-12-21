use crate::{now, wide};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null;
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, ReleaseMutex, SetEvent, WaitForSingleObject,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interval {
    #[default]
    Manual,
    Hours24,
    Hours72,
    Hours168,
}

impl Interval {
    pub const ALL: [Self; 4] = [Self::Manual, Self::Hours24, Self::Hours72, Self::Hours168];

    fn seconds(self) -> Option<i64> {
        match self {
            Self::Manual => None,
            Self::Hours24 => Some(24 * 3600),
            Self::Hours72 => Some(72 * 3600),
            Self::Hours168 => Some(168 * 3600),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Root {
    #[serde(with = "windows_path")]
    pub path: PathBuf,
    pub interval: Interval,
    pub added_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl Root {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            interval: Interval::Manual,
            added_at: now(),
            last_attempt: None,
            last_error: None,
        }
    }

    pub fn due(&self, at: i64) -> bool {
        self.next_due().is_some_and(|time| time <= at)
    }

    pub fn next_due(&self) -> Option<i64> {
        self.interval.seconds().map(|seconds| {
            let baseline = self.last_attempt.unwrap_or(self.added_at);
            baseline.saturating_add(seconds)
        })
    }
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
    namespace: u64,
}

impl Store {
    pub fn local() -> Result<Self, String> {
        let dir = env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(|value| PathBuf::from(value).join("SizeShelf"))
            .ok_or_else(|| "LOCALAPPDATA is unavailable".to_owned())?;
        Ok(Self::at(dir))
    }

    fn at(dir: PathBuf) -> Self {
        let mut hasher = DefaultHasher::new();
        dir.as_os_str()
            .to_string_lossy()
            .to_lowercase()
            .hash(&mut hasher);
        Self {
            dir,
            namespace: hasher.finish(),
        }
    }

    pub fn db(&self) -> Result<PathBuf, String> {
        sizeshelf_engine::database_path(&self.dir)
    }

    /// Keep the original database authoritative until a verified copy is
    /// available and the preference has been replaced atomically.
    pub fn relocate(&self, directory: &Path) -> Result<bool, String> {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let mutex = self.mutex("Scanner")?;
        let _owned = mutex
            .acquire(300)?
            .ok_or("Indexing in progress. Try again when it finishes.")?;
        let path = directory.to_str().ok_or("Invalid folder name")?;
        let root = directory.ancestors().last().ok_or("Missing drive")?;
        if !directory.is_absolute()
            || path.chars().any(char::is_control)
            || !matches!(directory.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
            || unsafe { GetDriveTypeW(wide(root).as_ptr()) } != 3
            || !directory.is_dir()
        {
            return Err("Choose a folder on a local fixed drive.".into());
        }
        self.ensure_dir()?;
        let from = self.db()?;
        let to = directory.join("sizes.db");
        if same_path(&from, &to) {
            return Ok(true);
        }
        for database in [&from, &to] {
            for name in ["sizes.db-journal", "sizes.db-wal", "sizes.db-shm"] {
                if database
                    .with_file_name(name)
                    .try_exists()
                    .map_err(|e| e.to_string())?
                {
                    return Err(
                        "SQLite journal present. Finish indexing before moving the database."
                            .into(),
                    );
                }
            }
        }
        let exists = from.try_exists().map_err(|e| e.to_string())?;
        if exists {
            sizeshelf_engine::Reader::open(&from)?;
        }
        let mut dest = File::create_new(&to).map_err(|e| contextual(&to, e))?;
        let result = (|| {
            if exists {
                let mut src = File::open(&from).map_err(|e| contextual(&from, e))?;
                io::copy(&mut src, &mut dest)
                    .and_then(|_| dest.sync_all())
                    .map_err(|e| contextual(&to, e))?;
            }
            drop(dest);
            if exists {
                sizeshelf_engine::Reader::open(&to)?;
            } else {
                fs::remove_file(&to).map_err(|e| contextual(&to, e))?;
            }
            let target = self.dir.join(sizeshelf_engine::LOCATION);
            let tmp = self
                .dir
                .join(format!("index-location.{}.tmp", std::process::id()));
            let mut file = File::create_new(&tmp).map_err(|e| contextual(&tmp, e))?;
            let saved = file
                .write_all(path.as_bytes())
                .and_then(|_| file.sync_all());
            drop(file);
            let saved = saved.and_then(|_| {
                if unsafe {
                    MoveFileExW(
                        wide(&tmp).as_ptr(),
                        wide(&target).as_ptr(),
                        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                    )
                } == 0
                {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
            if saved.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            saved.map_err(|e| contextual(&target, e))
        })();
        if result.is_err() && exists {
            let _ = fs::remove_file(&to);
        }
        result?;
        Ok(!exists || fs::remove_file(&from).is_ok())
    }

    pub fn ensure_dir(&self) -> Result<(), String> {
        fs::create_dir_all(&self.dir).map_err(|error| error.to_string())
    }

    pub fn load(&self) -> Result<Vec<Root>, String> {
        let path = self.dir.join("settings.json");
        match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|error| contextual(&path, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(contextual(&path, error)),
        }
    }

    pub fn edit(&self, change: impl FnOnce(&mut Vec<Root>) -> bool) -> Result<Vec<Root>, String> {
        let mutex = self.mutex("Settings")?;
        let _owned = mutex
            .acquire(3000)?
            .ok_or_else(|| "settings file is busy".to_owned())?;
        let mut roots = self.load()?;
        if change(&mut roots) {
            self.save(&roots)?;
            if let Ok(event) = self.change_event() {
                unsafe { SetEvent(event.0) };
            }
        }
        Ok(roots)
    }

    fn save(&self, roots: &[Root]) -> Result<(), String> {
        self.ensure_dir()?;
        let target = self.dir.join("settings.json");
        let temporary = self.dir.join("settings.json.tmp");
        let result = (|| {
            let mut file = File::create(&temporary).map_err(|error| error.to_string())?;
            serde_json::to_writer_pretty(&mut file, roots).map_err(|error| error.to_string())?;
            file.write_all(b"\n")
                .and_then(|_| file.sync_all())
                .map_err(|error| error.to_string())?;
            drop(file);
            let source = wide(temporary.as_os_str());
            let destination = wide(target.as_os_str());
            let moved = unsafe {
                MoveFileExW(
                    source.as_ptr(),
                    destination.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if moved == 0 {
                return Err(io::Error::last_os_error().to_string());
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result.map_err(|error| contextual(&target, error))
    }

    pub fn mutex(&self, purpose: &str) -> Result<NamedMutex, String> {
        let name = self.object_name(purpose);
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error().to_string());
        }
        Ok(NamedMutex(handle))
    }

    pub fn change_event(&self) -> Result<OwnedHandle, String> {
        let name = self.object_name("Changed");
        OwnedHandle::new(unsafe { CreateEventW(null(), 0, 0, name.as_ptr()) })
    }

    pub fn stop_event(&self) -> Result<OwnedHandle, String> {
        let name = self.object_name("StopScheduler");
        OwnedHandle::new(unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) })
    }

    fn object_name(&self, purpose: &str) -> Vec<u16> {
        wide(format!(
            "Local\\SizeShelf.{purpose}.{:016x}",
            self.namespace
        ))
    }
}

fn contextual(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}\n{error}", path.display())
}

pub fn same_path(left: &Path, right: &Path) -> bool {
    fn normalized(path: &Path) -> Vec<u16> {
        let mut path = path
            .as_os_str()
            .encode_wide()
            .map(|unit| match unit {
                47 => 92,
                unit => unit,
            })
            .collect::<Vec<_>>();
        while path.last() == Some(&92) {
            path.pop();
        }
        path.push(0);
        path
    }
    let left = normalized(left);
    let right = normalized(right);
    unsafe { CompareStringOrdinal(left.as_ptr(), -1, right.as_ptr(), -1, 1) == CSTR_EQUAL }
}

pub struct NamedMutex(HANDLE);

pub struct OwnedHandle(pub HANDLE);

impl OwnedHandle {
    pub fn new(handle: HANDLE) -> Result<Self, String> {
        if handle.is_null() {
            return Err(io::Error::last_os_error().to_string());
        }
        Ok(Self(handle))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl NamedMutex {
    pub fn acquire(&self, millis: u32) -> Result<Option<MutexGuard<'_>>, String> {
        match unsafe { WaitForSingleObject(self.0, millis) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(MutexGuard(self))),
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error().to_string()),
        }
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub struct MutexGuard<'a>(&'a NamedMutex);

impl Drop for MutexGuard<'_> {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0 .0) };
    }
}

mod windows_path {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Unicode(String),
        Wide(Vec<u16>),
    }

    pub fn serialize<S: serde::Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        let repr = match path.to_str() {
            Some(text) => Repr::Unicode(text.to_owned()),
            None => Repr::Wide(path.as_os_str().encode_wide().collect()),
        };
        repr.serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        let path = match Repr::deserialize(deserializer)? {
            Repr::Unicode(text) => PathBuf::from(text),
            Repr::Wide(units) => PathBuf::from(OsString::from_wide(&units)),
        };
        if !path.is_absolute() || path.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err(serde::de::Error::custom(
                "a scan root must be an absolute Windows path",
            ));
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocating_the_index_preserves_results_and_refuses_collisions() {
        let home = env::temp_dir().join(format!(
            "sizeshelf-relocate-{}-{}",
            std::process::id(),
            now()
        ));
        let store = Store::at(home.clone());
        let target = home.join("Baza danych Łódź");
        let files = home.join("Files");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir(&files).unwrap();
        fs::write(files.join("item"), b"abcd").unwrap();
        let db = store.db().unwrap();
        let next = target.join("sizes.db");
        assert!(store.relocate(&target).unwrap());
        assert_eq!(store.db().unwrap(), next);
        assert!(store.relocate(&home).unwrap());
        sizeshelf_engine::scan(&db, &files, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        fs::write(&next, b"other").unwrap();
        assert!(store.relocate(&target).is_err());
        assert_eq!(fs::read(&next).unwrap(), b"other");
        assert_eq!(store.db().unwrap(), db);
        fs::remove_file(&next).unwrap();
        assert!(store.relocate(&target).unwrap());
        assert!(!db.exists());
        assert_eq!(
            sizeshelf_engine::Reader::open(&store.db().unwrap())
                .unwrap()
                .size(&files)
                .unwrap(),
            Some(4)
        );
        assert!(store.relocate(&home).unwrap());
        assert_eq!(store.db().unwrap(), db);
        assert!(!next.exists());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn schedule_uses_the_most_recent_attempt() {
        let mut root = Root::new(PathBuf::from(r"C:\Test"));
        root.added_at = 100;
        assert!(!root.due(3_000_000));
        for (interval, hours) in [
            (Interval::Hours24, 24),
            (Interval::Hours72, 72),
            (Interval::Hours168, 168),
        ] {
            root.interval = interval;
            root.last_attempt = Some(200);
            root.last_error = Some("Unavailable".to_owned());
            assert!(!root.due(199 + hours * 3600));
            assert!(root.due(200 + hours * 3600));
        }
    }

    #[test]
    fn settings_preserve_a_non_unicode_path() {
        let path = PathBuf::from(OsString::from_wide(&[67, 58, 92, 0xD800]));
        let source = Root::new(path.clone());
        let json = serde_json::to_string(&source).unwrap();
        let restored: Root = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.path, path);
        assert_eq!(restored.interval, Interval::Manual);
    }

    #[test]
    fn drive_paths_match_across_case_and_trailing_separators() {
        assert!(same_path(
            Path::new(r"C:\Folder\Child\"),
            Path::new("c:/folder/child")
        ));
        assert!(!same_path(
            Path::new(r"C:\Folder\Child"),
            Path::new(r"C:\Folder")
        ));
    }

    #[test]
    fn editing_settings_wakes_the_idle_scheduler() {
        use std::thread;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("sizeshelf-{}-{unique}", std::process::id()));
        let store = Store::at(dir.clone());
        let event = store.change_event().unwrap();
        let ownership = store.mutex("Scheduler").unwrap();
        let worker = store.clone();
        let thread = thread::spawn(move || crate::measure::scheduler(&worker));
        let deadline = Instant::now() + Duration::from_secs(5);
        while ownership.acquire(0).unwrap().is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        // Give the scheduler one turn to load the empty settings and enter its wait.
        thread::sleep(Duration::from_millis(50));
        let mut root = Root::new(dir.join("missing-folder"));
        root.interval = Interval::Hours24;
        root.added_at = now() - 3 * 24 * 3600;
        let edit = store.edit(|roots| {
            roots.push(root);
            true
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let observed = loop {
            let observed = store
                .load()
                .ok()
                .and_then(|roots| roots.first()?.last_error.clone());
            if observed.is_some() || Instant::now() >= deadline {
                break observed;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let stopped = crate::measure::stop_scheduler(&store);
        let result = thread.join().unwrap();
        drop(event);
        fs::remove_file(dir.join("settings.json")).unwrap();
        fs::remove_dir(dir).unwrap();
        edit.unwrap();
        stopped.unwrap();
        result.unwrap();
        assert!(observed.is_some());
    }
}
