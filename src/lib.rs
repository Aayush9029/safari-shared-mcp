//! Shares one Safari automation session between local MCP clients.

pub mod bridge;
mod driver;
pub mod launchd;
mod safari;
pub mod service;
mod wire;

use std::{path::PathBuf, time::Duration};

pub const LABEL: &str = "com.aayush.safari-shared";

/// Everything that ties the service to a machine. The binary always uses [`Config::system`];
/// tests and benchmarks substitute a private folder and a synthetic driver.
#[derive(Clone, Debug)]
pub struct Config {
    pub folder: PathBuf,
    pub driver: Vec<String>,
    /// Suffix of the executable path of the browser that the driver launches.
    pub browser: String,
    /// Command that starts the service when the socket does not answer.
    pub starter: Option<Vec<String>>,
    pub call_timeout: Duration,
    /// How long a call may stay unanswered after its timeout before the session is replaced.
    pub stuck_limit: Duration,
    pub stale_tab: Duration,
    pub sweep_every: Duration,
}

impl Config {
    pub fn system() -> Result<Self, String> {
        Ok(Self {
            folder: home()?.join("Library/Application Support/safari-shared"),
            driver: vec!["/usr/bin/safaridriver".into(), "--mcp".into()],
            browser: "/Safari.app/Contents/MacOS/Safari".into(),
            starter: Some(vec![
                "/bin/launchctl".into(),
                "kickstart".into(),
                format!("gui/{}/{LABEL}", unsafe { libc::getuid() }),
            ]),
            call_timeout: Duration::from_secs(150),
            stuck_limit: Duration::from_secs(600),
            stale_tab: Duration::from_secs(3600),
            sweep_every: Duration::from_secs(300),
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
