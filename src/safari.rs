//! Finds and closes only the browser process that this service's own driver launched.

use crate::{Config, files};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

/// A process ID with its start time, so a reused ID never matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    started: String,
}

fn processes(keep: impl Fn(&str) -> bool) -> Vec<Process> {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-xww", "-o", "pid=,lstart=,command="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| parse(line, &keep))
        .collect()
}

fn parse(line: &str, keep: impl Fn(&str) -> bool) -> Option<Process> {
    let mut rest = line.trim_start();
    let mut fields = [""; 6];
    for field in &mut fields {
        (*field, rest) = rest.split_once(' ')?;
        rest = rest.trim_start();
    }
    keep(rest).then_some(())?;
    Some(Process {
        pid: fields[0].parse().ok()?,
        started: fields[1..].join(" "),
    })
}

pub fn drivers(program: &str) -> Vec<i32> {
    processes(|command| command.split(' ').next() == Some(program))
        .into_iter()
        .map(|process| process.pid)
        .collect()
}

/// The app that macOS holds responsible for a process. WebKit's helpers have launchd as their parent,
/// so the parent does not tell whose they are.
pub fn owner(pid: i32) -> i32 {
    let name = c"responsibility_get_pid_responsible_for_pid";
    // SAFETY: the symbol, when present, is a C function from a pid to a pid.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if symbol.is_null() {
            return -1;
        }
        std::mem::transmute::<*mut libc::c_void, extern "C" fn(libc::pid_t) -> libc::pid_t>(symbol)(
            pid,
        )
    }
}

pub struct Browser {
    executable: String,
    network: String,
    owner: fn(i32) -> i32,
    record: PathBuf,
}

/// Holds the browser's network process still, and lets it go on in every case.
pub struct Pause(Vec<i32>);

impl Drop for Pause {
    fn drop(&mut self) {
        for pid in &self.0 {
            unsafe { libc::kill(*pid, libc::SIGCONT) };
        }
    }
}

impl Browser {
    pub fn new(config: &Config) -> Self {
        Self {
            executable: config.browser.clone(),
            network: config.network.clone(),
            owner: config.owner,
            record: config.folder.join("safari.owned"),
        }
    }

    fn recorded(&self) -> Option<Process> {
        let record = fs::read_to_string(&self.record).ok()?;
        self.running()
            .into_iter()
            .find(|process| record.trim_end() == format!("{} {}", process.pid, process.started))
    }

    fn networks(&self, browser: i32) -> Vec<i32> {
        processes(|command| {
            command
                .split(' ')
                .next()
                .is_some_and(|it| it.ends_with(&self.network))
        })
        .into_iter()
        .map(|process| process.pid)
        .filter(|pid| (self.owner)(*pid) == browser)
        .collect()
    }

    /// Stops the network process of the owned browser before it opens the data of the first tab.
    pub fn pause(&self) -> Option<Pause> {
        let browser = self.recorded()?.pid;
        for _ in 0..100 {
            let networks = self.networks(browser);
            if !networks.is_empty() {
                for pid in &networks {
                    unsafe { libc::kill(*pid, libc::SIGSTOP) };
                }
                return Some(Pause(networks));
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// The session folders that the owned browser has open.
    pub fn folders(&self) -> Vec<String> {
        let Some(browser) = self.recorded() else {
            return Vec::new();
        };
        let Ok(output) = Command::new("/usr/sbin/lsof")
            .args(["-nPw", "-Fn", "-p", &browser.pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        let mut folders = Vec::<String>::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some((_, rest)) = line.split_once("/SafariAutomation/")
                && let Some(folder) = rest.split('/').next()
                && files::is_folder_id(folder)
                && !folders.iter().any(|known| known == folder)
            {
                folders.push(folder.into());
            }
        }
        folders
    }

    /// Automation instances. The person's own Safari never has `--automation`.
    pub fn running(&self) -> Vec<Process> {
        processes(|command| {
            let mut words = command.split(' ');
            words
                .next()
                .is_some_and(|program| program.ends_with(&self.executable))
                && words.any(|word| word == "--automation")
        })
    }

    /// Records the instance behind a session that just opened. Safari allows one automation session, so
    /// it must be the only instance and newer than `before`. Otherwise nothing is recorded, because an
    /// unowned leftover is safer than closing another client's browser.
    pub fn adopt(&self, before: &[Process]) {
        if let [process] = self.running().as_slice()
            && !before.contains(process)
        {
            let line = format!("{} {}\n", process.pid, process.started);
            if let Err(error) = fs::write(&self.record, line) {
                eprintln!("Could not record the Safari process: {error}");
            }
        }
    }

    /// Closes the recorded instance if it still runs. Returns whether it is gone.
    pub fn close(&self) -> bool {
        if let Some(process) = self.recorded() {
            let networks = self.networks(process.pid);
            unsafe { libc::kill(process.pid, libc::SIGTERM) };
            // The network process writes the last cookies after its browser has quit.
            for pid in std::iter::once(process.pid).chain(networks) {
                for _ in 0..50 {
                    if unsafe { libc::kill(pid, 0) } != 0 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            if self.running().contains(&process) {
                eprintln!("Safari did not quit yet. The next start tries again.");
                return false;
            }
        }
        let _ = fs::remove_file(&self.record);
        true
    }
}
