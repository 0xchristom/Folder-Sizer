//! Exercise the real CLI with a private LOCALAPPDATA, including process restarts.
use serde_json::json;
use sizeshelf_engine::lookup;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Sandbox(PathBuf);
impl Sandbox {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-fixtures")
            .join(format!(
                "{}-{}-{}",
                name,
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir_all(dir.join("SizeShelf")).unwrap();
        Self(dir)
    }
    fn cmd(&self, arg: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_sizeshelf"));
        c.env("LOCALAPPDATA", &self.0).arg(arg);
        c
    }
    fn db(&self) -> PathBuf {
        self.0.join("SizeShelf/sizes.db")
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn manual_snapshot_survives_restarts_and_does_not_follow_edits() {
    let test = Sandbox::new("manual");
    let folder = test.0.join("Directory with spaces – żółć");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("sample.bin");
    fs::write(&file, [1; 512]).unwrap();
    assert!(test.cmd("--due").status().unwrap().success());
    assert!(!test.db().exists());
    assert!(test
        .cmd("--measure")
        .arg(&folder)
        .status()
        .unwrap()
        .success());
    let saved = fs::read(test.db()).unwrap();
    fs::write(&file, [9; 900]).unwrap();
    assert!(test.cmd("--due").status().unwrap().success());
    for _ in 0..20 {
        assert_eq!(lookup(&test.db(), &folder).unwrap().unwrap().bytes, 512);
    }
    assert_eq!(fs::read(test.db()).unwrap(), saved);
    assert!(test
        .cmd("--measure")
        .arg(&folder)
        .status()
        .unwrap()
        .success());
    assert_eq!(lookup(&test.db(), &folder).unwrap().unwrap().bytes, 900);
}

#[test]
fn due_process_skips_manual_roots_and_does_not_run_twice() {
    let test = Sandbox::new("due");
    let auto = test.0.join("scheduled");
    let manual = test.0.join("manual");
    for dir in [&auto, &manual] {
        fs::create_dir(dir).unwrap();
    }
    let settings = test.0.join("SizeShelf/settings.json");
    fs::write(
        &settings,
        json!([
            {"path":auto,"interval":"hours72","added_at":0},
            {"path":manual,"interval":"manual","added_at":0}
        ])
        .to_string(),
    )
    .unwrap();
    assert!(test.cmd("--due").status().unwrap().success());
    assert_eq!(lookup(&test.db(), &auto).unwrap().unwrap().bytes, 0);
    assert_eq!(lookup(&test.db(), &manual).unwrap(), None);
    let config = fs::read(&settings).unwrap();
    fs::write(auto.join("new.txt"), b"new").unwrap();
    assert!(test.cmd("--due").status().unwrap().success());
    assert_eq!(fs::read(&settings).unwrap(), config);
    assert_eq!(lookup(&test.db(), &auto).unwrap().unwrap().bytes, 0);
}

#[test]
fn cli_and_scheduled_scans_share_the_chosen_index_location() {
    let test = Sandbox::new("relocated");
    let storage = test.0.join("Moja baza");
    let selected = test.0.join("Example");
    fs::create_dir(&storage).unwrap();
    fs::create_dir(&selected).unwrap();
    let pointer = test.0.join("SizeShelf").join(sizeshelf_engine::LOCATION);
    fs::write(&pointer, storage.to_str().unwrap()).unwrap();
    let db = storage.join("sizes.db");
    fs::write(selected.join("file"), b"12").unwrap();
    assert!(test
        .cmd("--measure")
        .arg(&selected)
        .status()
        .unwrap()
        .success());
    assert_eq!(lookup(&db, &selected).unwrap().unwrap().bytes, 2);
    fs::write(selected.join("file"), b"12345").unwrap();
    fs::write(
        test.0.join("SizeShelf/settings.json"),
        json!([
            {"path":selected,"interval":"hours24","added_at":0}
        ])
        .to_string(),
    )
    .unwrap();
    assert!(test.cmd("--due").status().unwrap().success());
    assert_eq!(lookup(&db, &selected).unwrap().unwrap().bytes, 5);
    fs::write(&pointer, "../invalid").unwrap();
    assert!(!test
        .cmd("--measure")
        .arg(&selected)
        .status()
        .unwrap()
        .success());
    assert!(!test.db().exists());
}
