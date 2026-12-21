//! On-demand directory measurements and read-only access to the saved snapshots.

mod fs;
pub mod preferences;
mod sqlite;
#[cfg(test)]
mod tests;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs::{ancestor_key, directory_key, Directory, Identity};
use sqlite::{Connection, Statement};

pub const LOCATION: &str = "index-location.txt";

/// A missing preference means first run. Never write a second index just
/// because an existing preference could not be read.
pub fn database_path(home: &Path) -> Result<PathBuf, String> {
    match std::fs::read_to_string(home.join(LOCATION)) {
        Ok(text) => {
            let path = PathBuf::from(&text);
            if !path.is_absolute()
                || text.chars().any(char::is_control)
                || !matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
            {
                return Err("Invalid index location".into());
            }
            Ok(path.join("sizes.db"))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(home.join("sizes.db")),
        Err(e) => Err(e.to_string()),
    }
}

const SCHEMA_VERSION: i64 = 1;
const APPLICATION_ID: i64 = 0x535A5348;
const CANCELLED: &str = "Scan cancelled";

const COLUMNS: &str = "(
    path BLOB PRIMARY KEY NOT NULL,
    parent BLOB NOT NULL,
    identity BLOB NOT NULL,
    bytes INTEGER NOT NULL,
    files INTEGER NOT NULL,
    dirs INTEGER NOT NULL
) WITHOUT ROWID";

const SELECT: &str = "SELECT identity, bytes, files, dirs FROM directories WHERE path = ?1";

/// A whole-tree logical size, including all regular descendants of the folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub bytes: u64,
    /// Unix timestamp in seconds of the most recent full scan of this folder.
    pub measured: i64,
    pub files: u64,
    /// Number of descendant directories, excluding this folder itself.
    pub dirs: u64,
}

impl Entry {
    fn include(&mut self, child: Entry) -> Result<(), String> {
        self.bytes = add(self.bytes, child.bytes)?;
        self.files = add(self.files, child.files)?;
        self.dirs = add(self.dirs, add(child.dirs, 1)?)?;
        Ok(())
    }

    fn replace(self, before: Self, after: Self) -> Option<Self> {
        Some(Self {
            bytes: self
                .bytes
                .checked_sub(before.bytes)?
                .checked_add(after.bytes)?,
            files: self
                .files
                .checked_sub(before.files)?
                .checked_add(after.files)?,
            dirs: self
                .dirs
                .checked_sub(before.dirs)?
                .checked_add(after.dirs)?,
            measured: self.measured,
        })
    }
}

pub(crate) fn add(first: u64, second: u64) -> Result<u64, String> {
    first
        .checked_add(second)
        .ok_or_else(|| "Folder totals exceed the supported range".into())
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

struct Saved {
    identity: Identity,
    entry: Entry,
}

fn saved(statement: &mut Statement<'_>, key: &[u8]) -> Result<Option<Saved>, String> {
    statement.bind_blob(1, key)?;
    let value = if statement.next()? {
        // SQLite integers have a signed interface; the counters retain all 64 bits.
        Some(Saved {
            identity: statement.blob(0)?,
            entry: Entry {
                bytes: statement.column(1) as u64,
                files: statement.column(2) as u64,
                dirs: statement.column(3) as u64,
                measured: 0,
            },
        })
    } else {
        None
    };
    statement.reset()?;
    Ok(value)
}

/// An existing SizeShelf database opened with read-only access and a short lock timeout.
pub struct Reader {
    db: Connection,
    partial_sizes: bool,
}

/// One child from a consistent view of the index. No database lock is held
/// while Explorer resolves names or while we verify filesystem identities.
pub struct ChildSize {
    path: PathBuf,
    identity: Identity,
    bytes: u64,
    partial: bool,
}

impl ChildSize {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verified_bytes(&self) -> Option<u64> {
        let name = fs::path_wide(&self.path).ok()?;
        let current = Directory::open(&name, false).ok()??;
        (current.identity == self.identity).then_some(self.bytes)
    }

    /// The total includes only the accessible or previously measured data.
    pub fn is_partial(&self) -> bool {
        self.partial
    }
}

impl Reader {
    /// Open an existing database. A missing file or an unsupported schema returns an error.
    pub fn open(db: &Path) -> Result<Self, String> {
        let db = Connection::open(db, false)?;
        schema(&db, false)?;
        let partial_sizes = has_partial_sizes(&db)?;
        Ok(Self { db, partial_sizes })
    }

    /// Look up the current folder's last saved measurement without scanning it.
    pub fn lookup(&self, path: &Path) -> Result<Option<Entry>, String> {
        let Some((directory, canonical)) = open_for_lookup(path)? else {
            return Ok(None);
        };
        let key = directory_key(&canonical);
        let transaction = self.db.read_transaction()?;
        let snapshot = saved(&mut self.db.prepare(SELECT)?, &key)?;
        let Some(mut snapshot) = snapshot.filter(|saved| saved.identity == directory.identity)
        else {
            return Ok(None);
        };
        snapshot.entry.measured = measured_at(&self.db, &canonical, key)?;
        transaction.commit()?;
        Ok(Some(snapshot.entry))
    }

    /// Return the saved logical bytes for the current folder without resolving
    /// the measurement timestamp.
    pub fn size(&self, path: &Path) -> Result<Option<u64>, String> {
        let Some((directory, canonical)) = open_for_lookup(path)? else {
            return Ok(None);
        };
        let mut query = self
            .db
            .prepare("SELECT identity, bytes FROM directories WHERE path = ?1")?;
        query.bind_blob(1, &directory_key(&canonical))?;
        if query.next()? && query.blob::<32>(0)? == directory.identity {
            Ok(Some(query.column(1) as u64))
        } else {
            Ok(None)
        }
    }

    /// Return the paths of immediate child folders with saved rows, without
    /// enumerating the folder or opening any of its children. The parent does
    /// not need its own saved row. Call `lookup` to validate each child's identity.
    pub fn children(&self, parent: &Path) -> Result<Vec<PathBuf>, String> {
        Ok(self
            .child_sizes(parent)?
            .into_iter()
            .map(|row| row.path)
            .collect())
    }

    /// Fetch all visible candidate values with one indexed SELECT, regardless
    /// of how many child folders were measured. Verify each before display.
    pub fn child_sizes(&self, parent: &Path) -> Result<Vec<ChildSize>, String> {
        let Some((_, canonical)) = open_for_lookup(parent)? else {
            return Ok(Vec::new());
        };
        let key = directory_key(&canonical);
        let sql = if self.partial_sizes {
            "SELECT d.path, d.identity, d.bytes, p.status
             FROM directories d LEFT JOIN partial_sizes p ON p.path = d.path
             WHERE d.parent = ?1 ORDER BY d.path"
        } else {
            "SELECT path, identity, bytes, 0 FROM directories WHERE parent = ?1 ORDER BY path"
        };
        let mut query = self.db.prepare(sql)?;
        query.bind_blob(1, &key)?;
        let mut paths = Vec::new();
        while query.next()? {
            let path = parent.join(fs::key_basename(query.bytes(0))?);
            if path.parent() == Some(parent) {
                paths.push(ChildSize {
                    path,
                    identity: query.blob(1)?,
                    bytes: query.column(2) as u64,
                    partial: query.column(3) != 0,
                });
            }
        }
        Ok(paths)
    }
}

fn open_for_lookup(path: &Path) -> Result<Option<(Directory, Vec<u16>)>, String> {
    let path = fs::path_wide(path)?;
    Directory::open(&path, false)?
        .map(|directory| {
            let canonical = directory.canonical_path()?;
            Ok((directory, canonical))
        })
        .transpose()
}

/// Look up a single saved measurement. A missing database is an empty cache.
pub fn lookup(db: &Path, path: &Path) -> Result<Option<Entry>, String> {
    match std::fs::metadata(db) {
        Ok(metadata) if metadata.len() == 0 => Ok(None),
        Ok(_) => Reader::open(db)?.lookup(path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Reading the SizeShelf database location: {error}")),
    }
}

/// Measure and save a folder and its descendants. Existing measurements stay
/// intact if opening or listing a folder fails, the scan is cancelled, or a
/// database update cannot be committed.
pub fn scan(db: &Path, path: &Path, cancel: &AtomicBool) -> Result<Entry, String> {
    scan_mode(db, path, cancel, false)
}

/// Save accessible data even if descendants cannot be opened, and mark the
/// affected totals as partial. An inaccessible root retains its earlier snapshot.
pub fn scan_background(db: &Path, path: &Path, cancel: &AtomicBool) -> Result<Entry, String> {
    scan_mode(db, path, cancel, true)
}

fn scan_mode(db: &Path, path: &Path, cancel: &AtomicBool, partial: bool) -> Result<Entry, String> {
    let result = scan_impl(db, path, cancel, partial);
    if result.is_err() && cancel.load(Ordering::Relaxed) {
        Err(CANCELLED.into())
    } else {
        result
    }
}

fn scan_impl(
    db: &Path,
    path: &Path,
    cancel: &AtomicBool,
    allow_partial: bool,
) -> Result<Entry, String> {
    check_cancel(cancel)?;
    let input = fs::path_wide(path)?;
    let root = Directory::open(&input, true)?
        .ok_or("The selected path is missing or is not a regular folder")?;
    let path = root.canonical_path()?;
    let key = directory_key(&path);

    let db = std::path::absolute(db).map_err(|error| error.to_string())?;
    let parent = db.parent().ok_or("The database path has no parent")?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Creating the database folder: {error}"))?;
    let database_files = fs::DatabaseFiles::new(&db)?;
    let db = Connection::open(&db, true)?;
    let _progress = db.cancel_on(cancel);
    // Keep the staging area file-backed for very large trees. The deferred
    // transaction allows readers to use the previous snapshot during the walk.
    db.execute("PRAGMA temp_store = FILE; PRAGMA temp.cache_size = -4096")?;
    if schema(&db, false).is_err() || !has_partial_sizes(&db)? {
        let schema_update = db.transaction()?;
        schema(&db, true)?;
        db.execute(
            "CREATE TABLE IF NOT EXISTS partial_sizes (path BLOB PRIMARY KEY NOT NULL,
             status INTEGER NOT NULL) WITHOUT ROWID",
        )?;
        schema_update.commit()?;
    }
    let transaction = db.read_transaction()?;
    let before = saved(&mut db.prepare(SELECT)?, &key)?
        .filter(|row| row.identity == root.identity)
        .map(|row| row.entry);
    let measured = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs();
    let measured =
        i64::try_from(measured).map_err(|_| "Scan timestamp is out of the supported range")?;

    db.execute(&format!(
        "CREATE TEMP TABLE pending {COLUMNS};
         CREATE TEMP TABLE pending_partials (path BLOB PRIMARY KEY NOT NULL, status INTEGER NOT NULL) WITHOUT ROWID;
         CREATE TEMP TABLE blocked (path BLOB PRIMARY KEY NOT NULL, limit_path BLOB NOT NULL) WITHOUT ROWID;"
    ))?;
    let mut insert = db.prepare("INSERT INTO pending VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
    let mut partials = db.prepare("INSERT OR REPLACE INTO pending_partials VALUES (?1, 1)")?;
    let mut blocked = db.prepare("INSERT OR REPLACE INTO blocked VALUES (?1, ?2)")?;
    let mut blocked_descendants =
        db.prepare("DELETE FROM blocked WHERE path > ?1 AND path < ?2")?;
    let mut blocked_status = db.prepare(
        "INSERT OR REPLACE INTO pending_partials VALUES
         (?1, COALESCE((SELECT status FROM partial_sizes WHERE path = ?1), 1))",
    )?;
    let mut blocked_previous = db.prepare(SELECT)?;
    let (root, mut entry, partial) = fs::walk_with_mode(
        root,
        path.clone(),
        &database_files,
        cancel,
        allow_partial,
        |folder, identity, entry, partial| {
            let key = directory_key(folder);
            if partial {
                execute_for_path(&mut partials, &key)?;
            }
            insert.bind_blob(1, &key)?;
            insert.bind_blob(2, &fs::immediate_parent_key(folder))?;
            insert.bind_blob(3, identity)?;
            bind_totals(&mut insert, 4, entry)?;
            insert.next()?;
            insert.reset()
        },
        |folder, identity| {
            let key = directory_key(folder);
            let limit = prefix_limit(&key);
            // Protected prefixes are disjoint, so the nearest earlier prefix
            // is the only one that can contain a given path.
            blocked_descendants.bind_blob(1, &key)?;
            blocked_descendants.bind_blob(2, &limit)?;
            blocked_descendants.next()?;
            blocked_descendants.reset()?;
            blocked.bind_blob(1, &key)?;
            blocked.bind_blob(2, &limit)?;
            blocked.next()?;
            blocked.reset()?;
            if let Some(row) =
                saved(&mut blocked_previous, &key)?.filter(|row| row.identity == *identity)
            {
                execute_for_path(&mut blocked_status, &key)?;
                Ok(row.entry)
            } else {
                Ok(Entry::default())
            }
        },
    )?;
    check_cancel(cancel)?;
    update_ancestors(&db, &path, before, entry, allow_partial, partial, cancel)?;
    replace_subtree(&db, &key, measured)?;
    entry.measured = measured;

    // The pinned root handle prevents a direct rename during the scan. Verify
    // the original name also still resolves to it, in case an alias moved.
    let current =
        Directory::open(&input, false)?.ok_or("The scanned folder moved during the scan")?;
    if current.identity != root.identity || directory_key(&current.canonical_path()?) != key {
        return Err("The scanned folder was replaced or moved during the scan".into());
    }
    check_cancel(cancel)?;
    transaction.commit()?;
    Ok(entry)
}

fn has_partial_sizes(db: &Connection) -> Result<bool, String> {
    db.integer("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'partial_sizes'")
        .map(|count| count != 0)
}

fn execute_for_path(statement: &mut Statement<'_>, key: &[u8]) -> Result<(), String> {
    statement.bind_blob(1, key)?;
    statement.next()?;
    statement.reset()
}

fn schema(db: &Connection, create: bool) -> Result<(), String> {
    let version = db.integer("PRAGMA user_version")?;
    let application = db.integer("PRAGMA application_id")?;
    match (application, version) {
        (APPLICATION_ID, SCHEMA_VERSION) => Ok(()),
        (0, 0) if create && db.integer("SELECT count(*) FROM sqlite_master")? == 0 => {
            db.execute(&format!(
                "CREATE TABLE directories {COLUMNS};
                 CREATE INDEX directories_by_parent ON directories(parent);
                 CREATE TABLE scan_roots (path BLOB PRIMARY KEY NOT NULL, measured INTEGER NOT NULL) WITHOUT ROWID;
                 PRAGMA application_id = {APPLICATION_ID};
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))
        }
        _ => Err(format!(
            "Unsupported SizeShelf database schema (application {application}, version {version})"
        )),
    }
}

fn bind_totals(statement: &mut Statement<'_>, first: i32, entry: Entry) -> Result<(), String> {
    statement.bind(first, entry.bytes as i64)?;
    statement.bind(first + 1, entry.files as i64)?;
    statement.bind(first + 2, entry.dirs as i64)
}

fn update_ancestors(
    db: &Connection,
    path: &[u16],
    before: Option<Entry>,
    after: Entry,
    keep_snapshot: bool,
    partial: bool,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut replaceable = before;
    let mut previous = db.prepare(SELECT)?;
    let mut change =
        db.prepare("UPDATE directories SET bytes = ?2, files = ?3, dirs = ?4 WHERE path = ?1")?;
    let mut delete = db.prepare("DELETE FROM directories WHERE path = ?1")?;
    let mut partial_status = db.prepare("SELECT status FROM partial_sizes WHERE path = ?1")?;
    let mut mark_partial =
        db.prepare("INSERT INTO partial_sizes VALUES (?1, 1) ON CONFLICT DO NOTHING")?;
    let mut mark_stale = db.prepare("INSERT OR REPLACE INTO partial_sizes VALUES (?1, 2)")?;
    let mut delete_status = db.prepare("DELETE FROM partial_sizes WHERE path = ?1")?;
    for ancestor in fs::ancestors(path) {
        check_cancel(cancel)?;
        let key = ancestor_key(&ancestor);
        let Some(row) = saved(&mut previous, &key)? else {
            replaceable = None;
            continue;
        };
        let current = Directory::open(&fs::path_wide(&ancestor)?, false)
            .ok()
            .flatten();
        let same_folder = current.is_some_and(|folder| folder.identity == row.identity);
        partial_status.bind_blob(1, &key)?;
        let stale = partial_status.next()? && partial_status.column(0) == 2;
        partial_status.reset()?;
        let adjusted = replaceable
            .filter(|_| !stale)
            .and_then(|before| row.entry.replace(before, after));
        if let Some(adjusted) = adjusted.filter(|_| same_folder) {
            if adjusted != row.entry {
                change.bind_blob(1, &key)?;
                bind_totals(&mut change, 2, adjusted)?;
                change.next()?;
                change.reset()?;
            }
            if partial {
                execute_for_path(&mut mark_partial, &key)?;
            }
        } else {
            // A gap or changed identity breaks the chain of known contributions.
            // Higher ancestors cannot safely subtract this subtree's former size.
            replaceable = None;
            if same_folder && keep_snapshot {
                // There is no verified previous contribution to subtract.
                // Keep the last snapshot marked stale until the ancestor's next scan.
                execute_for_path(&mut mark_stale, &key)?;
            } else {
                execute_for_path(&mut delete, &key)?;
                execute_for_path(&mut delete_status, &key)?;
            }
        }
    }
    Ok(())
}

fn measured_at(db: &Connection, canonical: &[u16], key: Vec<u8>) -> Result<i64, String> {
    let mut query = db.prepare("SELECT measured FROM scan_roots WHERE path = ?1")?;
    // Completing a scan replaces every marker below its root. Therefore the
    // nearest ancestor marker always represents the latest covering scan.
    for candidate in
        std::iter::once(key).chain(fs::ancestors(canonical).iter().map(|p| ancestor_key(p)))
    {
        query.bind_blob(1, &candidate)?;
        if query.next()? {
            return Ok(query.column(0));
        }
        query.reset()?;
    }
    Err("A saved folder has no covering scan in the SizeShelf database".into())
}

fn prefix_limit(key: &[u8]) -> Vec<u8> {
    // Every key ends with the two bytes of a UTF-16 backslash (0x5C, 0x00).
    // Increment its last byte to form an exclusive limit of the prefix range.
    let mut limit = key.to_vec();
    *limit.last_mut().expect("directory keys end in a separator") += 1;
    limit
}

fn replace_subtree(db: &Connection, key: &[u8], measured: i64) -> Result<(), String> {
    let limit = prefix_limit(key);
    let mut delete = db.prepare(
        "DELETE FROM directories WHERE path >= ?1 AND path < ?2
         AND NOT EXISTS (SELECT 1 FROM pending WHERE pending.path = directories.path)
         AND COALESCE((SELECT b.limit_path > directories.path FROM blocked b
         WHERE b.path <= directories.path ORDER BY b.path DESC LIMIT 1), 0) = 0",
    )?;
    delete.bind_blob(1, key)?;
    delete.bind_blob(2, &limit)?;
    delete.next()?;
    db.execute(
        "INSERT OR REPLACE INTO directories
         SELECT p.* FROM pending p LEFT JOIN directories d ON p.path = d.path
         WHERE d.path IS NULL OR p.parent <> d.parent OR p.identity <> d.identity
         OR p.bytes <> d.bytes OR p.files <> d.files OR p.dirs <> d.dirs",
    )?;
    let mut delete_partials = db.prepare(
        "DELETE FROM partial_sizes WHERE path >= ?1 AND path < ?2
         AND (EXISTS (SELECT 1 FROM pending WHERE pending.path = partial_sizes.path)
         OR COALESCE((SELECT b.limit_path > partial_sizes.path FROM blocked b
         WHERE b.path <= partial_sizes.path ORDER BY b.path DESC LIMIT 1), 0) = 0)",
    )?;
    delete_partials.bind_blob(1, key)?;
    delete_partials.bind_blob(2, &limit)?;
    delete_partials.next()?;
    db.execute("INSERT OR REPLACE INTO partial_sizes SELECT * FROM pending_partials")?;
    let mut delete_markers = db.prepare("DELETE FROM scan_roots WHERE path > ?1 AND path < ?2")?;
    delete_markers.bind_blob(1, key)?;
    delete_markers.bind_blob(2, &limit)?;
    delete_markers.next()?;
    let mut replace_marker = db.prepare(
        "INSERT OR REPLACE INTO scan_roots SELECT ?1, ?2
         WHERE NOT EXISTS (SELECT 1 FROM scan_roots WHERE path = ?1 AND measured = ?2)",
    )?;
    replace_marker.bind_blob(1, key)?;
    replace_marker.bind(2, measured)?;
    replace_marker.next()?;
    Ok(())
}
