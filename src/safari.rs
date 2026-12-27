//! Finds and closes only the browser process that this service's own driver launched.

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

pub struct Browser {
    executable: String,
    record: PathBuf,
}

impl Browser {
    pub fn new(executable: String, record: PathBuf) -> Self {
        Self { executable, record }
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

    /// Closes the recorded instance if it still runs.
    pub fn close(&self) {
        let Ok(record) = fs::read_to_string(&self.record) else {
            return;
        };
        let owned =
            |process: &Process| record.trim_end() == format!("{} {}", process.pid, process.started);
        if let Some(process) = self.running().into_iter().find(owned) {
            unsafe { libc::kill(process.pid, libc::SIGTERM) };
            for _ in 0..50 {
                thread::sleep(Duration::from_millis(100));
                if unsafe { libc::kill(process.pid, 0) } != 0 {
                    break;
                }
            }
            if self.running().contains(&process) {
                eprintln!("Safari did not quit yet. The next start tries again.");
                return;
            }
        }
        let _ = fs::remove_file(&self.record);
    }
}
