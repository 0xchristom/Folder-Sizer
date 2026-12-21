#![windows_subsystem = "windows"]

mod locale;
mod measure;
mod settings;
mod ui;

use locale::Language;
use settings::Store;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

enum Command {
    Settings(Option<PathBuf>),
    Scan(PathBuf),
    View(PathBuf),
    Measure(PathBuf),
    Due,
    Scheduler,
    StopScheduler,
    Help,
}

const USAGE: &str = "sizeshelf [--settings [PATH] | --scan PATH | --view PATH | --measure PATH | --due | --scheduler | --stop-scheduler]";

fn command(mut args: impl Iterator<Item = OsString>) -> Result<Command, ()> {
    let result = match args.next() {
        None => Command::Settings(None),
        Some(flag) if flag == "--settings" => Command::Settings(args.next().map(PathBuf::from)),
        Some(flag) if flag == "--scan" => Command::Scan(PathBuf::from(args.next().ok_or(())?)),
        Some(flag) if flag == "--view" => Command::View(PathBuf::from(args.next().ok_or(())?)),
        Some(flag) if flag == "--measure" => {
            Command::Measure(PathBuf::from(args.next().ok_or(())?))
        }
        Some(flag) if flag == "--due" => Command::Due,
        Some(flag) if flag == "--scheduler" => Command::Scheduler,
        Some(flag) if flag == "--stop-scheduler" => Command::StopScheduler,
        Some(flag) if flag == "--help" || flag == "-h" => Command::Help,
        _ => return Err(()),
    };
    if args.next().is_some() {
        return Err(());
    }
    Ok(result)
}

fn main() -> std::process::ExitCode {
    let language = Language::system();
    let command = match command(std::env::args_os().skip(1)) {
        Ok(Command::Help) => {
            ui::message(USAGE, false);
            return std::process::ExitCode::SUCCESS;
        }
        Ok(command) => command,
        Err(()) => {
            ui::message(USAGE, true);
            return std::process::ExitCode::from(2);
        }
    };
    let headless = matches!(
        command,
        Command::Due | Command::Measure(_) | Command::Scheduler | Command::StopScheduler
    );
    match Store::local().and_then(|store| match command {
        Command::Due => measure::run_due(&store).map(|successful| u8::from(!successful)),
        Command::Scheduler => measure::scheduler(&store).map(|()| 0),
        Command::StopScheduler => measure::stop_scheduler(&store).map(|()| 0),
        Command::Measure(path) => {
            let path = absolute(&path)?;
            Ok(u8::from(!measure::headless(&store, &path)))
        }
        Command::Settings(path) => {
            if let Ok(exe) = std::env::current_exe() {
                let view = exe.with_file_name("sizeshelf-view.exe");
                if view.is_file() {
                    let _ = std::process::Command::new(view).spawn();
                    let _ = std::process::Command::new(exe).arg("--scheduler").spawn();
                }
            }
            ui::settings(store, language, path)
        }
        Command::Scan(path) => ui::single(store, language, path, false),
        Command::View(path) => ui::single(store, language, path, true),
        Command::Help => unreachable!(),
    }) {
        Ok(code) => std::process::ExitCode::from(code),
        Err(error) => {
            if !headless {
                ui::message(&error, true);
            }
            std::process::ExitCode::FAILURE
        }
    }
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

fn absolute(path: &std::path::Path) -> Result<PathBuf, String> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err("The folder path contains an embedded null character.".to_owned());
    }
    std::path::absolute(path).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_paths_are_taken_as_single_arguments() {
        let args = ["--view", r"C:\Folder with spaces\zażółć"].map(OsString::from);
        assert!(
            matches!(command(args.into_iter()), Ok(Command::View(path)) if path == std::path::Path::new(r"C:\Folder with spaces\zażółć"))
        );
    }

    #[test]
    fn due_takes_no_path() {
        let args = ["--due", r"C:\Folder"].map(OsString::from);
        assert!(command(args.into_iter()).is_err());
    }
}
