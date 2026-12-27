//! Shares one Safari automation session between local MCP clients.

pub mod bridge;
mod driver;
mod files;
pub mod launchd;
mod profiles;
mod safari;
pub mod service;
mod wire;

use std::{ffi::OsString, path::PathBuf, time::Duration};

pub const LABEL: &str = "com.aayush.safari-shared";

/// Everything that ties the service to a machine. The binary always uses [`Config::system`];
/// tests and benchmarks substitute a private folder and a synthetic driver.
#[derive(Clone, Debug)]
pub struct Config {
    pub folder: PathBuf,
    pub driver: Vec<String>,
    /// Suffix of the executable path of the browser that the driver launches.
    pub browser: String,
    /// Suffix of the executable path of the browser's network process.
    pub network: String,
    /// Finds the app that a helper process belongs to.
    pub owner: fn(i32) -> i32,
    /// Where the browser keeps one folder for each automation session.
    pub container: PathBuf,
    /// Command that starts the service when the socket does not answer.
    pub starter: Option<Vec<String>>,
    /// Command that does file work until the session is cleaned up.
    pub assistant: Vec<OsString>,
    pub call_timeout: Duration,
    /// For calls that only read. A page that hangs would otherwise hold up its agent for long.
    pub read_timeout: Duration,
    pub stale_tab: Duration,
    /// A session without tabs ends after this time without calls.
    pub idle_end: Duration,
    /// A session with open tabs ends after this time without calls.
    pub forgotten_end: Duration,
    /// A named profile closes after this time without calls, because it keeps other clients out.
    pub profile_end: Duration,
    pub sweep_every: Duration,
    /// How long a call waits for other agents to finish. Clients give up on a call after about a minute.
    pub busy_wait: Duration,
}

impl Config {
    pub fn system() -> Result<Self, String> {
        Ok(Self {
            folder: home()?.join("Library/Application Support/safari-shared"),
            driver: vec!["/usr/bin/safaridriver".into(), "--mcp".into()],
            browser: "/Safari.app/Contents/MacOS/Safari".into(),
            network: "/com.apple.WebKit.Networking".into(),
            owner: safari::owner,
            container: home()?
                .join("Library/Containers/com.apple.Safari/Data/tmp/SafariAutomation"),
            starter: Some(vec![
                "/bin/launchctl".into(),
                "kickstart".into(),
                format!("gui/{}/{LABEL}", unsafe { libc::getuid() }),
            ]),
            assistant: std::env::current_exe()
                .map(|program| vec![program.into(), "assist".into()])
                .unwrap_or_default(),
            call_timeout: Duration::from_secs(150),
            read_timeout: Duration::from_secs(30),
            stale_tab: Duration::from_secs(3600),
            idle_end: Duration::from_secs(30 * 60),
            forgotten_end: Duration::from_secs(6 * 3600),
            profile_end: Duration::from_secs(10 * 60),
            sweep_every: Duration::from_secs(30),
            busy_wait: Duration::from_secs(45),
        })
    }

    pub fn socket(&self) -> PathBuf {
        self.folder.join("mcp.sock")
    }
}

pub(crate) fn home() -> Result<PathBuf, String> {
    std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "HOME is not an absolute path.".into())
}
