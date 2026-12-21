use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY};
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::{lookup, scan, Connection, Entry, Reader};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join(".test-fixtures");
        fs::create_dir_all(&parent).unwrap();
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("Could not create fixture: {error}"),
            }
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn folder(&self, relative: &str) -> PathBuf {
        let path = self.path(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn file(&self, relative: &str, bytes: u64) -> PathBuf {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::File::create(&path).unwrap();
        if bytes >= 1 << 32 {
            // Exercise a large logical size without allocating gigabytes on the test volume.
            let mut returned = 0;
            let ok = unsafe {
                DeviceIoControl(
                    file.as_raw_handle(),
                    FSCTL_SET_SPARSE,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(
                ok,
                0,
                "Could not make fixture sparse: {}",
                std::io::Error::last_os_error()
            );
        }
        file.set_len(bytes).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn measure(db: &Path, path: &Path) -> Entry {
    scan(db, path, &AtomicBool::new(false)).unwrap()
}

fn totals(entry: Entry) -> (u64, u64, u64) {
    (entry.bytes, entry.files, entry.dirs)
}

#[test]
fn full_scan_children_and_ancestor_update() {
    let fixture = Fixture::new();
    let root = fixture.folder("Sample (wejście) %_ [folder]");
    let relative = |relative: &str| format!("Sample (wejście) %_ [folder]/{relative}");
    let child = fixture.folder(&relative("Földér"));
    let grandchild = fixture.folder(&relative("Földér/Gråndchild"));
    let empty = fixture.folder(&relative("Empty"));
    fixture.file(&relative("normal"), 53);
    fixture.file(&relative("Földér/a"), 10);
    fixture.file(&relative("Földér/Gråndchild/b"), 1 << 33);
    fixture.file(&relative("Földér/Gråndchild/empty"), 0);
    let db = fixture.path("new/subfolder/measurements.db");
    assert_eq!(lookup(&db, &root).unwrap(), None);
    assert!(!db.parent().unwrap().exists());

    let first = measure(&db, &root);
    let reader = Reader::open(&db).unwrap();
    assert_eq!(totals(first), ((1 << 33) + 63, 4, 3));
    assert_eq!(reader.lookup(&root).unwrap(), Some(first));
    assert_eq!(reader.size(&root).unwrap(), Some(first.bytes));
    assert_eq!(
        totals(reader.lookup(&grandchild).unwrap().unwrap()),
        (1 << 33, 2, 0)
    );
    assert_eq!(totals(reader.lookup(&empty).unwrap().unwrap()), (0, 0, 0));
    assert_eq!(
        reader.lookup(&root.join("FÖLDÉR")).unwrap(),
        reader.lookup(&child).unwrap()
    );
    let mut children = reader.children(&root).unwrap();
    children.sort();
    assert_eq!(children, vec![empty, child.clone()]);

    fs::remove_dir_all(&grandchild).unwrap();
    fixture.file(&relative("Földér/a"), 101);
    assert_eq!(totals(measure(&db, &child)), (101, 1, 0));
    assert_eq!(reader.lookup(&grandchild).unwrap(), None);
    assert!(reader.children(&child).unwrap().is_empty());
    let adjusted = reader.lookup(&root).unwrap().unwrap();
    assert_eq!(totals(adjusted), (154, 2, 2));
    assert_eq!(adjusted.measured, first.measured);

    let uncached = fixture.folder(&relative("new child"));
    measure(&db, &uncached);
    assert_eq!(reader.lookup(&root).unwrap(), None);
    assert_eq!(reader.children(&root).unwrap().len(), 3);
}

#[test]
fn replacement_is_never_returned_as_the_old_folder() {
    let fixture = Fixture::new();
    let db = fixture.path("measurements.db");
    let root = fixture.folder("root");
    let original = fixture.folder("root/folder");
    fixture.file("root/folder/file", 128);
    measure(&db, &root);

    let moved = fixture.path("moved");
    fs::rename(&original, &moved).unwrap();
    fixture.file("root/folder/replacement", 5);
    assert_eq!(lookup(&db, &original).unwrap(), None);
    assert_eq!(Reader::open(&db).unwrap().size(&original).unwrap(), None);
    assert_eq!(lookup(&db, &moved).unwrap(), None);
    assert_eq!(totals(measure(&db, &original)), (5, 1, 0));
    assert_eq!(lookup(&db, &root).unwrap(), None);
}

#[test]
fn scan_preserves_saved_data_on_open_failure_and_cancellation() {
    let fixture = Fixture::new();
    let db = fixture.path("measurements.db");
    let root = fixture.folder("root");
    let blocked = fixture.folder("root/blocked");
    fixture.file("root/blocked/file", 81);
    fixture.file("root/sibling/file", 11);
    let first = measure(&db, &root);
    let lock = fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(blocked)
        .unwrap();
    fixture.file("root/sibling/file", 91);
    assert!(scan(&db, &root, &AtomicBool::new(false)).is_err());
    assert_eq!(lookup(&db, &root).unwrap(), Some(first));
    assert_eq!(
        lookup(&db, &fixture.path("root/sibling"))
            .unwrap()
            .unwrap()
            .bytes,
        11
    );
    drop(lock);
    assert_eq!(
        scan(&db, &root, &AtomicBool::new(true)).unwrap_err(),
        "Scan cancelled"
    );
    assert_eq!(lookup(&db, &root).unwrap(), Some(first));
    assert_eq!(measure(&db, &root).bytes, 172);
}

#[test]
fn background_scan_marks_only_affected_totals_and_keeps_known_protected_data() {
    let fixture = Fixture::new();
    let db = fixture.path("sizes.db");
    let outer = fixture.folder("outer");
    let root = fixture.folder("outer/root");
    let blocked = fixture.folder("outer/root/blocked");
    let accessible = fixture.folder("outer/root/accessible");
    fixture.file("outer/root/blocked/data", 81);
    fixture.file("outer/root/accessible/data", 11);

    // Exercise a preexisting snapshot from a database without partial sizes.
    let old_data = fixture.path("previous.db");
    measure(&old_data, &outer);
    Connection::open(&old_data, true)
        .unwrap()
        .execute("DROP TABLE partial_sizes")
        .unwrap();
    let reader = Reader::open(&old_data).unwrap();
    assert_eq!(
        reader.child_sizes(&outer).unwrap()[0].verified_bytes(),
        Some(92)
    );
    drop(reader);

    let lock = fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&blocked)
        .unwrap();
    let cancel = AtomicBool::new(false);
    fixture.file("outer/root/accessible/data", 91);
    let new = super::scan_background(&db, &root, &cancel).unwrap();
    assert_eq!(new.bytes, 91);
    let reader = Reader::open(&db).unwrap();
    let rows = reader.child_sizes(&outer).unwrap();
    assert!(rows[0].is_partial());
    assert_eq!(rows[0].verified_bytes(), Some(91));
    let rows = reader.child_sizes(&root).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path(), accessible);
    assert!(!rows[0].is_partial());

    let updated = super::scan_background(&old_data, &root, &cancel).unwrap();
    assert_eq!(updated.bytes, 172);
    let reader = Reader::open(&old_data).unwrap();
    assert!(reader.child_sizes(&outer).unwrap()[0].is_partial());
    assert_eq!(reader.lookup(&outer).unwrap().unwrap().bytes, 172);
    let before = reader.lookup(&blocked).unwrap();
    assert!(super::scan_background(&old_data, &blocked, &cancel).is_err());
    assert_eq!(reader.lookup(&blocked).unwrap(), before);
    drop(lock);

    assert_eq!(measure(&old_data, &root).bytes, 172);
    let reader = Reader::open(&old_data).unwrap();
    assert!(!reader.child_sizes(&outer).unwrap()[0].is_partial());
    assert!(reader
        .child_sizes(&root)
        .unwrap()
        .iter()
        .all(|row| !row.is_partial()));
}

#[test]
fn background_scan_keeps_a_parent_snapshot_when_a_new_child_has_no_baseline() {
    let fixture = Fixture::new();
    let db = fixture.path("sizes.db");
    let outer = fixture.folder("outer");
    let root = fixture.folder("outer/root");
    fixture.file("outer/root/original", 47);
    let before = measure(&db, &root);
    let new = fixture.folder("outer/root/new");
    fixture.file("outer/root/new/data", 63);
    let cancel = AtomicBool::new(false);
    assert_eq!(
        super::scan_background(&db, &new, &cancel).unwrap().bytes,
        63
    );
    let reader = Reader::open(&db).unwrap();
    let rows = reader.child_sizes(&outer).unwrap();
    assert_eq!(rows[0].verified_bytes(), Some(before.bytes));
    assert!(rows[0].is_partial());
    assert_eq!(measure(&db, &root).bytes, 110);
    assert!(!reader.child_sizes(&outer).unwrap()[0].is_partial());
}

#[test]
fn database_artifacts_inside_the_tree_are_excluded() {
    let fixture = Fixture::new();
    let root = fixture.folder("root");
    let db = fixture.path("root/cache/size.db");
    fixture.file("root/cache/size.db-wal", 890);
    fixture.file("root/cache/size.db-shm", 321);
    fixture.file("root/cache/size.db-copy", 12);
    fixture.file("root/size.db", 3);
    assert_eq!(totals(measure(&db, &root)), (15, 2, 1));
    assert!(fs::metadata(&db).unwrap().len() > 0);
    assert_eq!(totals(measure(&db, &root)), (15, 2, 1));
}

#[test]
fn readers_do_not_create_or_modify_databases() {
    let fixture = Fixture::new();
    let root = fixture.folder("root");
    let db = fixture.path("nest/size.db");
    assert!(Reader::open(&db).is_err());
    assert!(!db.parent().unwrap().exists());
    measure(&db, &root);
    let contents = fs::read(&db).unwrap();
    let before = fs::metadata(&db).unwrap().modified().unwrap();
    let reader = Reader::open(&db).unwrap();
    reader.lookup(&root).unwrap();
    reader.children(&root).unwrap();
    drop(reader);
    assert_eq!(fs::read(&db).unwrap(), contents);
    assert_eq!(fs::metadata(&db).unwrap().modified().unwrap(), before);
    assert_eq!(fs::read_dir(db.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn newer_and_unrelated_databases_are_preserved() {
    let fixture = Fixture::new();
    let root = fixture.folder("root");
    let db = fixture.path("other.db");
    let external = Connection::open(&db, true).unwrap();
    external
        .execute("CREATE TABLE foreign_application (data TEXT); PRAGMA user_version = 99")
        .unwrap();
    drop(external);
    let contents = fs::read(&db).unwrap();
    assert!(Reader::open(&db).is_err());
    assert!(scan(&db, &root, &AtomicBool::new(false)).is_err());
    assert_eq!(contents, fs::read(&db).unwrap());
}

#[test]
fn sibling_paths_and_large_windows_directory_batches_are_independent() {
    let fixture = Fixture::new();
    let db = fixture.path("size.db");
    let root = fixture.folder("root");
    let adjacent = fixture.folder("root2");
    fixture.file("root2/file", 19);
    for index in 0..1_200 {
        fixture.file(
            &format!("root/file-{index:04}-0123456789-abcdefghij"),
            index,
        );
    }
    measure(&db, &adjacent);
    assert_eq!(totals(measure(&db, &root)), ((0..1_200).sum(), 1_200, 0));
    assert_eq!(lookup(&db, &adjacent).unwrap().unwrap().bytes, 19);
}

#[test]
fn unchanged_directory_rows_are_not_rewritten_when_the_measurement_time_changes() {
    let fixture = Fixture::new();
    let db = fixture.path("diff.db");
    let root = fixture.folder("root");
    let child = fixture.folder("root/child");
    let grandchild = fixture.folder("root/child/grandchild");
    fixture.file("root/child/grandchild/file", 5);
    measure(&db, &root);
    let connection = Connection::open(&db, true).unwrap();
    connection.execute(
        "UPDATE scan_roots SET measured = 1;
         CREATE TRIGGER no_insert BEFORE INSERT ON directories BEGIN SELECT RAISE(ABORT, 'unexpected insert'); END;
         CREATE TRIGGER no_update BEFORE UPDATE ON directories BEGIN SELECT RAISE(ABORT, 'unexpected update'); END;
         CREATE TRIGGER no_delete BEFORE DELETE ON directories BEGIN SELECT RAISE(ABORT, 'unexpected delete'); END;",
    ).unwrap();
    let reader = Reader::open(&db).unwrap();
    assert_eq!(reader.lookup(&grandchild).unwrap().unwrap().measured, 1);
    let child_measurement = measure(&db, &child);
    assert!(child_measurement.measured > 1);
    assert_eq!(
        reader.lookup(&grandchild).unwrap().unwrap().measured,
        child_measurement.measured
    );
    assert_eq!(reader.lookup(&root).unwrap().unwrap().measured, 1);
    assert_eq!(
        connection
            .integer("SELECT count(*) FROM scan_roots")
            .unwrap(),
        2
    );
    let root_measurement = measure(&db, &root);
    assert_eq!(
        reader.lookup(&grandchild).unwrap().unwrap().measured,
        root_measurement.measured
    );
    assert_eq!(
        connection
            .integer("SELECT count(*) FROM scan_roots")
            .unwrap(),
        1
    );
}

#[test]
fn junction_contents_are_not_counted_and_links_are_not_cached() {
    let fixture = Fixture::new();
    let root = fixture.folder("root");
    fixture.file("target/data", 500);
    fixture.file("root/regular", 19);
    let output = Command::new("cmd.exe")
        .current_dir(&fixture.0)
        .args(["/d", "/c", "mklink", "/j", r"root\junction", "target"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::metadata(root.join("junction/data")).unwrap().len(), 500);
    let db = fixture.path("junction.db");
    assert_eq!(totals(measure(&db, &root)), (19, 1, 0));
    assert_eq!(lookup(&db, &root.join("junction")).unwrap(), None);
    assert!(scan(&db, &root.join("junction"), &AtomicBool::new(false)).is_err());
    assert!(Reader::open(&db)
        .unwrap()
        .children(&root)
        .unwrap()
        .is_empty());
}

#[test]
fn cancellation_stops_an_active_walk() {
    let fixture = Fixture::new();
    let root = fixture.folder("root");
    fixture.file("root/first/file", 19);
    fixture.file("root/second/file", 11);
    let cancel = AtomicBool::new(false);
    let input = super::fs::path_wide(&root).unwrap();
    let directory = super::fs::Directory::open(&input, true).unwrap().unwrap();
    let canonical = directory.canonical_path().unwrap();
    let database = super::fs::DatabaseFiles::new(&fixture.path("unused.db")).unwrap();
    let mut completed = 0;
    let result = super::fs::walk(directory, canonical, &database, &cancel, |_, _, _| {
        completed += 1;
        cancel.store(true, Ordering::Relaxed);
        Ok(())
    });
    assert!(matches!(result, Err(error) if error == "Scan cancelled"));
    assert_eq!(completed, 1);
}

#[test]
fn database_failure_rolls_back_a_stale_row_deletion() {
    let fixture = Fixture::new();
    let root = fixture.folder("root");
    let obsolete = fixture.folder("root/obsolete");
    fixture.file("root/obsolete/file", 19);
    let db = fixture.path("rollback.db");
    let original = measure(&db, &root);
    fs::remove_dir_all(&obsolete).unwrap();
    fixture.file("root/new/file", 100);
    let connection = Connection::open(&db, true).unwrap();
    connection.execute(
        "CREATE TRIGGER no_insert BEFORE INSERT ON directories BEGIN SELECT RAISE(ABORT, 'rejected insert'); END;",
    ).unwrap();
    assert!(scan(&db, &root, &AtomicBool::new(false))
        .unwrap_err()
        .contains("rejected insert"));
    let reader = Reader::open(&db).unwrap();
    assert_eq!(reader.lookup(&root).unwrap(), Some(original));
    assert_eq!(reader.children(&root).unwrap(), vec![obsolete]);
}

#[test]
fn view_batch_validates_identity_even_after_the_query_finishes() {
    let fixture = Fixture::new();
    let dir = fixture.folder("view");
    let empty = fixture.folder("view/Empty");
    let old = fixture.folder("view/old");
    fixture.file("view/old/info", 123);
    let db = fixture.path("index.db");
    measure(&db, &dir);
    let batch = Reader::open(&db).unwrap().child_sizes(&dir).unwrap();
    assert_eq!(batch.len(), 2);
    let zero = batch.iter().find(|row| row.path() == empty).unwrap();
    let stored = batch.iter().find(|row| row.path() == old).unwrap();
    assert_eq!(zero.verified_bytes(), Some(0));
    assert_eq!(stored.verified_bytes(), Some(123));
    fs::rename(&old, fixture.path("old-retired")).unwrap();
    fs::create_dir(&old).unwrap();
    assert_eq!(stored.verified_bytes(), None);
    assert_eq!(zero.verified_bytes(), Some(0));
}
