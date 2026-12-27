//! Named profiles, and the record of session folders that still need cleanup.

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::AsFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{files::Work, wire};

const HELPER_LIMIT: Duration = Duration::from_secs(60);
pub const NO_HELPER: &str = "No connected client can reach Safari's data folder. Allow the app that runs the agent under Full Disk Access in System Settings, then reconnect.";

/// Clients that offered to do file work for the service.
#[derive(Default)]
pub struct Helpers {
    clients: Mutex<Vec<UnixStream>>,
    /// Stays when the last client leaves.
    assistant: Mutex<Option<UnixStream>>,
}

pub enum Failure {
    Missing,
    Other(String),
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Missing => "Safari's data for this session is missing.".into(),
            Failure::Other(text) => text,
        }
    }
}

impl Helpers {
    pub fn add(&self, stream: UnixStream, stays: bool) {
        let _ = stream.set_read_timeout(Some(HELPER_LIMIT));
        if stays {
            *lock(&self.assistant) = Some(stream);
            return;
        }
        let mut helpers = lock(&self.clients);
        helpers.retain(|helper| !wire::hung_up(helper.as_fd()));
        helpers.push(stream);
    }

    /// Makes sure that file work stays possible without clients.
    pub fn keep(&self) {
        let present = lock(&self.assistant)
            .as_ref()
            .is_some_and(|stream| !wire::hung_up(stream.as_fd()));
        if !present {
            let _ = self.ask(&Work::Stay);
        }
    }

    /// Lets the assistant exit.
    pub fn dismiss(&self) {
        lock(&self.assistant).take();
    }

    /// Gives a client that has just connected the time to offer its help.
    pub fn wait(&self) {
        for _ in 0..100 {
            if !lock(&self.clients).is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Asks helpers in turn until one can do the work. The work is safe to repeat.
    pub fn ask(&self, work: &Work) -> Result<Value, Failure> {
        let mut helpers = lock(&self.clients);
        while let Some(helper) = helpers.pop() {
            let Ok(reply) = exchange(&helper, work) else {
                continue;
            };
            if reply["denied"] == true {
                continue;
            }
            helpers.push(helper);
            return outcome(reply);
        }
        drop(helpers);
        let mut assistant = lock(&self.assistant);
        if let Some(stream) = assistant.as_ref()
            && let Ok(reply) = exchange(stream, work)
        {
            return outcome(reply);
        }
        assistant.take();
        Err(Failure::Other(NO_HELPER.into()))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn outcome(mut reply: Value) -> Result<Value, Failure> {
    match reply["error"].as_str() {
        None => Ok(reply["ok"].take()),
        Some(_) if reply["missing"] == true => Err(Failure::Missing),
        Some(_) if reply["denied"] == true => Err(Failure::Other(NO_HELPER.into())),
        Some(error) => Err(Failure::Other(format!(
            "Could not prepare Safari's data folder: {error}."
        ))),
    }
}

fn exchange(mut helper: &UnixStream, work: &Work) -> io::Result<Value> {
    helper.write_all(format!("{}\n", json!(work)).as_bytes())?;
    let mut line = String::new();
    BufReader::new(helper).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// The Safari folders of one session, and the profile that receives them.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Session {
    pub folders: Vec<String>,
    pub profile: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct About {
    reason: String,
    created: u64,
    used: u64,
}

pub struct Profiles {
    folder: PathBuf,
}

impl Profiles {
    pub fn new(service: &Path) -> Self {
        Self {
            folder: service.join("profiles"),
        }
    }

    pub fn check(name: &str) -> Result<(), String> {
        let valid = (1..=40).contains(&name.len())
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        match valid {
            true => Ok(()),
            false => {
                Err("A profile name has 1 to 40 lowercase letters, digits and hyphens.".into())
            }
        }
    }

    fn about(&self, name: &str) -> Option<About> {
        let text = fs::read(self.folder.join(name).join("profile.json")).ok()?;
        serde_json::from_slice(&text).ok()
    }

    fn write(&self, name: &str, about: &About) -> Result<(), String> {
        write_private(&self.folder.join(name).join("profile.json"), &json!(about))
    }

    pub fn data(&self, name: &str) -> PathBuf {
        self.folder.join(name).join("data")
    }

    pub fn create(&self, name: &str, reason: &str) -> Result<(), String> {
        Self::check(name)?;
        if reason.trim().len() < 10 {
            return Err("Say why a later day needs the same sign-in. Without such a need, use the normal session instead of a profile.".into());
        }
        if self.about(name).is_some() {
            return Err(format!(
                "Profile `{name}` already exists. Use the action open."
            ));
        }
        fs::create_dir_all(self.folder.join(name))
            .map_err(|error| format!("Could not create the profile: {error}"))?;
        let now = seconds();
        self.write(
            name,
            &About {
                reason: reason.trim().into(),
                created: now,
                used: now,
            },
        )
    }

    /// Marks the profile as used. Fails when it does not exist.
    pub fn touch(&self, name: &str) -> Result<(), String> {
        Self::check(name)?;
        let mut about = self.about(name).ok_or_else(|| {
            format!("Profile `{name}` does not exist. Use the action list to see the profiles.")
        })?;
        about.used = seconds();
        self.write(name, &about)
    }

    pub fn list(&self, open: Option<&str>) -> Value {
        let entries = fs::read_dir(&self.folder).into_iter().flatten().flatten();
        let mut names: Vec<_> = entries
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        names
            .iter()
            .filter_map(|name| {
                let about = self.about(name)?;
                Some(json!({
                    "name": name,
                    "reason": about.reason,
                    "created": date(about.created),
                    "last_used": date(about.used),
                    "size_mb": (size(&self.data(name)) as f64 / 1e5).round() / 10.0,
                    "open": open == Some(name),
                }))
            })
            .collect()
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        Self::check(name)?;
        fs::remove_dir_all(self.folder.join(name)).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => format!("Profile `{name}` does not exist."),
            _ => format!("Could not delete the profile: {error}"),
        })
    }
}

/// Replaces a file that only the user can read.
pub fn write_private(path: &Path, value: &Value) -> Result<(), String> {
    let staged = path.with_extension("new");
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)
        .and_then(|mut file| file.write_all(value.to_string().as_bytes()))
        .and_then(|()| fs::rename(&staged, path))
        .map_err(|error| format!("Could not record the profile state: {error}"))
}

fn seconds() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |time| time.as_secs())
}

fn size(folder: &Path) -> u64 {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            Some(match kind.is_dir() {
                true => size(&entry.path()),
                false => entry.metadata().ok()?.len(),
            })
        })
        .sum()
}

/// The UTC date of a Unix time, by the usual civil-from-days method.
fn date(seconds: u64) -> String {
    let days = seconds / 86_400 + 719_468;
    let era_day = days % 146_097;
    let era_year = (era_day - era_day / 1_460 + era_day / 36_524 - era_day / 146_096) / 365;
    let year_day = era_day - (365 * era_year + era_year / 4 - era_year / 100);
    let shifted = (5 * year_day + 2) / 153;
    let day = year_day - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = days / 146_097 * 400 + era_year + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_names() {
        assert_eq!(date(951_782_400), "2000-02-29");
        assert_eq!(date(1_798_329_600), "2026-12-27");
        assert!(Profiles::check("apple-ads").is_ok());
        for name in ["", "../x", "a/b", "A", "-x", ".hidden"] {
            assert!(Profiles::check(name).is_err(), "{name}");
        }
    }
}
