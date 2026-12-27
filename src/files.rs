//! File work in Safari's container. macOS keeps launchd services out of it, so the stdio clients do this
//! work for the service with the access of the app that started them.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Rebuilt by Safari when needed, and most of the size of a profile.
const CACHES: [&str; 4] = [
    "NetworkCache",
    "MediaCache",
    "JavaScriptCoreDebug",
    "SearchHistory",
];
const FOLDER_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Work {
    /// Starts a separate process that keeps this offer after the client has left.
    Stay,
    /// Lists the session folders.
    Folders,
    Remove {
        folder: String,
    },
    /// Copies a session folder to a profile and replaces the earlier copy at once.
    Save {
        folder: String,
        to: PathBuf,
    },
    /// Waits for a session folder that is not in `known` and fills it from a profile.
    Seed {
        from: PathBuf,
        known: Vec<String>,
    },
}

pub fn is_folder_id(name: &str) -> bool {
    name.len() == 36
        && name.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Does the work and describes the result without any path.
pub fn perform(container: &Path, work: Work) -> Value {
    let result = match work {
        Work::Stay => Ok(Value::Null),
        Work::Folders => folders(container).map(|folders| json!(folders)),
        Work::Remove { folder } => {
            session(container, &folder).and_then(|path| match fs::remove_dir_all(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(Value::Null),
            })
        }
        Work::Save { folder, to } => session(container, &folder)
            .and_then(|from| save(&from, &to))
            .map(|()| Value::Null),
        Work::Seed { from, known } => seed(container, &from, &known).map(Value::from),
    };
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({
            "error": error.kind().to_string(),
            "denied": error.kind() == io::ErrorKind::PermissionDenied,
            "missing": error.kind() == io::ErrorKind::NotFound,
        }),
    }
}

fn session(container: &Path, folder: &str) -> io::Result<PathBuf> {
    match is_folder_id(folder) {
        true => Ok(container.join(folder)),
        false => Err(io::ErrorKind::InvalidInput.into()),
    }
}

fn folders(container: &Path) -> io::Result<Vec<String>> {
    match fs::read_dir(container) {
        Ok(entries) => Ok(entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| is_folder_id(name))
            .collect()),
        // Safari creates the container folder with its first session.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn copy(from: &Path, to: &Path, skip: &[&str]) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if skip.iter().any(|skipped| name == **skipped) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy(&entry.path(), &to.join(name), &[])?;
        } else if kind.is_file() {
            fs::copy(entry.path(), to.join(name))?;
        }
    }
    Ok(())
}

fn save(from: &Path, to: &Path) -> io::Result<()> {
    let (new, old) = (to.with_extension("new"), to.with_extension("old"));
    for leftover in [&new, &old] {
        let _ = fs::remove_dir_all(leftover);
    }
    copy(from, &new, &CACHES)?;
    if to.exists() {
        fs::rename(to, &old)?;
    }
    fs::rename(&new, to)?;
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

fn seed(container: &Path, from: &Path, known: &[String]) -> io::Result<String> {
    let known: HashSet<_> = known.iter().collect();
    let deadline = Instant::now() + FOLDER_LIMIT;
    loop {
        let mut new = folders(container)?;
        new.retain(|name| !known.contains(name));
        match new.as_slice() {
            [] if Instant::now() > deadline => return Err(io::ErrorKind::TimedOut.into()),
            [] => thread::sleep(Duration::from_millis(5)),
            [folder] => {
                // Safari creates the subfolders just after the folder itself.
                thread::sleep(Duration::from_millis(200));
                let target = container.join(folder);
                for entry in fs::read_dir(from)? {
                    let _ = fs::remove_dir_all(target.join(entry?.file_name()));
                }
                copy(from, &target, &CACHES)?;
                return Ok(folder.clone());
            }
            _ => return Err(io::ErrorKind::ResourceBusy.into()),
        }
    }
}
