use std::{
    io::{self, Write},
    ops::Range,
    os::{
        fd::{AsFd, AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Weak,
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::{
    Config,
    safari::{self, Browser},
    service,
    wire::{self, Lines},
};

pub const LOST: &str = "Safari restarted, so tabs and sign-ins are gone. Open the page again.";
const UNANSWERED: &str =
    "Safari did not answer. The call may have run; check the page before you repeat it.";
const EXITED: &str = "The Safari driver stopped during the call. The call may have run, and tabs and sign-ins are gone.";
const BUSY: &str = "Safari is still busy with an earlier call that timed out. This call did not run; try again later.";
pub const STOPPING: &str = "The shared Safari service is stopping.";
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// One response from the driver. The body stays in the received line, so large results are not reencoded.
pub struct Reply {
    line: String,
    body: Range<usize>,
    pub key: &'static str,
    pub failed: bool,
}

impl Reply {
    fn parse(line: Vec<u8>) -> Option<(u64, Self)> {
        // One validation covers every later use of the text.
        let line = String::from_utf8(line).ok()?;
        #[derive(Deserialize)]
        struct Message<'a> {
            id: u64,
            #[serde(borrow)]
            result: Option<&'a RawValue>,
            #[serde(borrow)]
            error: Option<&'a RawValue>,
        }
        #[derive(Deserialize)]
        struct Outcome {
            #[serde(rename = "isError")]
            is_error: Option<bool>,
        }
        let message: Message = serde_json::from_str(&line).ok()?;
        let id = message.id;
        let (key, body, failed) = match (message.error, message.result) {
            (Some(error), _) => ("error", error.get(), true),
            (None, Some(result)) => {
                // Successful results have no such key, which saves a second pass over large ones.
                let failed = memchr::memmem::find(result.get().as_bytes(), b"\"isError\"")
                    .is_some()
                    && serde_json::from_str::<Outcome>(result.get())
                        .is_ok_and(|outcome| outcome.is_error == Some(true));
                ("result", result.get(), failed)
            }
            (None, None) => return None,
        };
        let start = body.as_ptr() as usize - line.as_ptr() as usize;
        let body = start..start + body.len();
        Some((
            id,
            Self {
                line,
                body,
                key,
                failed,
            },
        ))
    }

    pub fn body(&self) -> &str {
        &self.line[self.body.clone()]
    }

    /// The text parts of a tool result.
    pub fn text(&self) -> String {
        let value: serde_json::Value = serde_json::from_str(self.body()).unwrap_or_default();
        let parts = value["content"].as_array().into_iter().flatten();
        let text: Vec<_> = parts.filter_map(|part| part["text"].as_str()).collect();
        text.join("\n")
    }
}

/// A tab in the results of `list_tabs` and `create_tab`.
#[derive(Deserialize)]
pub struct TabInfo {
    pub handle: String,
}

struct Process {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    lines: Lines,
}

/// Timed-out calls that the driver can still be working on.
struct Stuck {
    ids: Vec<u64>,
    since: Instant,
    tab: Option<String>,
}

struct Tab {
    handle: String,
    users: Vec<Weak<()>>,
    used: Instant,
}

/// The only owner of the driver process. Callers hold its lock for a whole page operation.
pub struct Driver {
    config: Config,
    browser: Browser,
    shutdown: RawFd,
    process: Option<Process>,
    ready: bool,
    pub generation: u64,
    next_id: u64,
    stuck: Option<Stuck>,
    tabs: Vec<Tab>,
}

impl Driver {
    /// `shutdown` becomes readable when the service stops, which ends every wait.
    pub fn new(config: Config, shutdown: RawFd) -> Self {
        let browser = Browser::new(config.browser.clone(), config.folder.join("safari.owned"));
        Self {
            config,
            browser,
            shutdown,
            process: None,
            ready: false,
            generation: 0,
            next_id: 0,
            stuck: None,
            tabs: Vec::new(),
        }
    }

    /// Closes a browser that an earlier service process launched and left behind.
    pub fn recover(&self) {
        self.browser.close();
    }

    fn alive(&mut self) -> bool {
        self.process
            .as_mut()
            .is_some_and(|process| matches!(process.child.try_wait(), Ok(None)))
    }

    /// Starts the driver process. This does not open a browser.
    fn start(&mut self) -> Result<(), String> {
        if self.alive() {
            return Ok(());
        }
        self.stop();
        self.generation += 1;
        self.process = Some(
            self.spawn()
                .map_err(|error| format!("Could not start {}: {error}", self.config.driver[0]))?,
        );
        let hello = r#"{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"safari-shared-mcp","version":"1"}}"#;
        let greeted =
            self.request("initialize", hello, START_TIMEOUT)
                .and_then(|reply| match reply.failed {
                    true => Err(format!(
                        "The Safari driver refused to start: {}",
                        reply.body()
                    )),
                    false => self
                        .send(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n"),
                });
        if greeted.is_err() {
            self.stop();
        }
        greeted
    }

    fn spawn(&self) -> io::Result<Process> {
        let mut child = Command::new(&self.config.driver[0])
            .args(&self.config.driver[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // The driver's diagnostics can contain page addresses, so they stay out of the log.
            .stderr(Stdio::null())
            .env_remove("MallocLargeCache")
            .process_group(0)
            .spawn()?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            unreachable!("both pipes were requested");
        };
        for fd in [input.as_raw_fd(), output.as_raw_fd()] {
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) };
        }
        Ok(Process {
            child,
            input,
            output,
            lines: Lines::default(),
        })
    }

    /// Ends the driver and the browser it launched. Closing its input lets it exit on its own first.
    pub fn stop(&mut self) {
        self.ready = false;
        self.stuck = None;
        self.tabs.clear();
        let Some(Process {
            mut child, input, ..
        }) = self.process.take()
        else {
            return;
        };
        drop(input);
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(3);
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.browser.close();
    }

    fn send(&mut self, line: &[u8]) -> Result<(), String> {
        self.exchange(line, None, START_TIMEOUT).map(drop)
    }

    fn request(&mut self, method: &str, params: &str, limit: Duration) -> Result<Reply, String> {
        self.next_id += 1;
        let id = self.next_id;
        let line = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}\n"
        );
        self.exchange(line.as_bytes(), Some(id), limit)?
            .ok_or_else(|| UNANSWERED.into())
    }

    /// Writes `line`, then reads until the response for `id` arrives. Never sends anything twice.
    fn exchange(
        &mut self,
        mut line: &[u8],
        id: Option<u64>,
        limit: Duration,
    ) -> Result<Option<Reply>, String> {
        if service::stopping() {
            return Err(STOPPING.into());
        }
        let deadline = Instant::now() + limit;
        loop {
            let Some(process) = &mut self.process else {
                return Err(EXITED.into());
            };
            let mut dead = false;
            if !line.is_empty() {
                match process.input.write(line) {
                    Ok(count) => line = &line[count..],
                    Err(error) if would_wait(&error) => {}
                    Err(_) => dead = true,
                }
            }
            let writing = !line.is_empty();
            if !writing && id.is_none() {
                return Ok(None);
            }
            if !dead {
                let events = wire::poll(
                    [
                        (process.output.as_raw_fd(), libc::POLLIN),
                        (self.shutdown, libc::POLLIN),
                        (
                            if writing {
                                process.input.as_raw_fd()
                            } else {
                                -1
                            },
                            libc::POLLOUT,
                        ),
                    ],
                    Some(deadline),
                );
                match events {
                    Ok(Some([_, stop, _])) if stop != 0 => return Err(STOPPING.into()),
                    Ok(Some([0, ..])) => continue,
                    Ok(Some(_)) => match process.lines.fill(process.output.as_fd()) {
                        Ok(0) => dead = true,
                        Ok(_) => {}
                        Err(error) if would_wait(&error) => continue,
                        Err(_) => dead = true,
                    },
                    Ok(None) if writing => dead = true,
                    Ok(None) => {
                        let stuck = self.stuck.get_or_insert_with(|| Stuck {
                            ids: Vec::new(),
                            since: Instant::now(),
                            tab: None,
                        });
                        stuck.ids.extend(id);
                        return Err(UNANSWERED.into());
                    }
                    Err(_) => dead = true,
                }
            }
            if dead {
                self.stop();
                return Err(EXITED.into());
            }
            if let Some(reply) = self.next_reply(id) {
                return Ok(Some(reply));
            }
        }
    }

    /// Takes received responses. A late response to a timed-out call frees the driver again.
    fn next_reply(&mut self, wanted: Option<u64>) -> Option<Reply> {
        let mut line = Vec::new();
        let process = self.process.as_mut()?;
        while process.lines.pop(&mut line) {
            let Some((id, reply)) = Reply::parse(std::mem::take(&mut line)) else {
                continue;
            };
            if let Some(stuck) = &mut self.stuck {
                stuck.ids.retain(|late| *late != id);
                if stuck.ids.is_empty() {
                    self.stuck = None;
                }
            }
            if wanted == Some(id) {
                return Some(reply);
            }
        }
        None
    }

    /// Refuses work while a timed-out call can still touch the current tab.
    fn settle(&mut self) -> Result<(), String> {
        loop {
            // The late answer can already wait behind an earlier one.
            self.next_reply(None);
            if self.stuck.is_none() {
                return Ok(());
            }
            let Some(process) = &mut self.process else {
                self.stuck = None;
                return Ok(());
            };
            match process.lines.fill(process.output.as_fd()) {
                Ok(count) if count > 0 => {}
                Err(error) if would_wait(&error) => {
                    let since = self.stuck.as_ref().map(|stuck| stuck.since.elapsed());
                    if since < Some(self.config.stuck_limit) {
                        return Err(BUSY.into());
                    }
                    self.stop();
                }
                _ => self.stop(),
            }
        }
    }

    /// Remembers whose call timed out. Only that client may answer a dialog that blocks it.
    pub fn blame(&mut self, tab: Option<&String>) {
        if let Some(stuck) = &mut self.stuck
            && stuck.tab.is_none()
        {
            stuck.tab = tab.cloned();
        }
    }

    pub fn blocked_on(&self, tab: Option<&String>) -> bool {
        self.stuck.as_ref().is_some_and(|stuck| {
            stuck.tab.is_some()
                && stuck.tab.as_ref() == tab
                && stuck.since.elapsed() < self.config.stuck_limit
        })
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn tools(&mut self) -> Result<Reply, String> {
        self.settle()?;
        self.start()?;
        self.request("tools/list", "{}", START_TIMEOUT)
    }

    /// Opens the automation session if needed.
    pub fn ensure(&mut self) -> Result<(), String> {
        self.settle()?;
        let mut reason = String::new();
        for _ in 0..2 {
            self.start()?;
            if self.ready {
                return Ok(());
            }
            let before = self.browser.running();
            match self.tool("list_tabs", "{}") {
                Ok(reply) if !reply.failed => {
                    self.browser.adopt(&before);
                    self.ready = true;
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) if error == STOPPING => return Err(error),
                Err(error) => reason = format!(" {error}"),
            }
            // A browser that appeared during a failed start can belong to another driver, so it stays open.
            self.stop();
        }
        let mut holders: Vec<_> = safari::drivers(&self.config.driver[0])
            .iter()
            .map(|pid| format!("safaridriver {pid}"))
            .collect();
        let browsers = self.browser.running();
        holders.extend(browsers.iter().map(|it| format!("Safari {}", it.pid)));
        if holders.is_empty() {
            holders.push("none found".into());
        }
        Err(format!(
            "Safari allows one automation session, and it did not start.{reason} Other processes that can hold it: {}. Tell the user; do not start another driver.",
            holders.join(", ")
        ))
    }

    pub fn tool(&mut self, name: &str, arguments: &str) -> Result<Reply, String> {
        let name = serde_json::Value::from(name);
        let params = format!(r#"{{"name":{name},"arguments":{arguments}}}"#);
        let reply = self.request("tools/call", &params, self.config.call_timeout)?;
        if reply.failed && reply.body().contains("browser session ended") {
            self.stop();
            return Err(LOST.into());
        }
        Ok(reply)
    }

    pub fn tab_tool(&mut self, name: &str, handle: &str) -> Result<Reply, String> {
        let arguments = serde_json::json!({ "handle": handle }).to_string();
        self.tool(name, &arguments)
    }

    pub fn handles(&mut self) -> Result<Vec<String>, String> {
        let reply = self.tool("list_tabs", "{}")?;
        match reply.failed {
            true => Err(format!("Could not list the tabs: {}", reply.text())),
            false => serde_json::from_str::<Vec<TabInfo>>(&reply.text())
                .map(|tabs| tabs.into_iter().map(|tab| tab.handle).collect())
                .map_err(|_| "Safari returned an unknown tab list.".into()),
        }
    }

    /// The open tabs, or `None` without a session. Never opens a browser.
    pub fn status(&mut self) -> Result<Option<Reply>, String> {
        if !self.ready || !self.alive() {
            return Ok(None);
        }
        self.settle()?;
        match self.ready {
            true => self.tool("list_tabs", "{}").map(Some),
            false => Ok(None),
        }
    }

    pub fn touch(&mut self, handle: &str, user: &Weak<()>) {
        if !self.ready {
            return;
        }
        let index = self
            .tabs
            .iter()
            .position(|tab| tab.handle == handle)
            .unwrap_or_else(|| {
                self.tabs.push(Tab {
                    handle: handle.into(),
                    users: Vec::new(),
                    used: Instant::now(),
                });
                self.tabs.len() - 1
            });
        let tab = &mut self.tabs[index];
        tab.used = Instant::now();
        if !tab.users.iter().any(|known| known.ptr_eq(user)) {
            tab.users.push(user.clone());
        }
    }

    pub fn forget(&mut self, handle: &str) {
        self.tabs.retain(|tab| tab.handle != handle);
    }

    /// Closes tabs whose clients all left long ago. One tab always stays, because closing the last ends the session.
    pub fn sweep(&mut self) -> Result<(), String> {
        let limit = self.config.stale_tab;
        let mut stale = Vec::new();
        for tab in &mut self.tabs {
            tab.users.retain(|user| user.strong_count() > 0);
            if !tab.users.is_empty() {
                tab.used = Instant::now();
            } else if tab.used.elapsed() >= limit {
                stale.push(tab.handle.clone());
            }
        }
        if stale.is_empty() || !self.ready || !self.alive() || self.stuck.is_some() {
            return Ok(());
        }
        let mut open = self.handles()?;
        for handle in stale {
            if open.contains(&handle) {
                if open.len() == 1 {
                    break;
                }
                if self.tab_tool("close_tab", &handle)?.failed {
                    continue;
                }
                open.retain(|other| *other != handle);
            }
            self.forget(&handle);
        }
        Ok(())
    }
}

fn would_wait(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
