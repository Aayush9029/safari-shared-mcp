use std::{
    fs,
    io::{self, Write},
    ops::Range,
    os::{
        fd::{AsFd, AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::{
    Config,
    files::Work,
    profiles::{self, Failure, Helpers, NO_HELPER, Profiles, Session},
    safari::{self, Browser},
    service::{self, TAB_FREE},
    wire::{self, Lines},
};

pub const LOST: &str = "Safari restarted, so tabs and sign-ins are gone. Open the page again.";
/// Starts each error that ends when other agents finish.
pub const TAKEN: &str = "Safari is in use";
const UNANSWERED: &str =
    "Safari did not answer. The call may have run; check the page before you repeat it.";
const EXITED: &str = "The Safari driver stopped during the call. The call may have run, and tabs and sign-ins are gone.";
/// Tools that only read, or that Safari itself answers. They are quick unless something hangs.
const QUICK: [&str; 11] = [
    "browser_console_messages",
    "browser_dialogs",
    "close_tab",
    "get_network_request",
    "get_page_content",
    "list_network_requests",
    "list_tabs",
    "page_info",
    "screenshot",
    "set_viewport_size",
    "switch_tab",
];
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

/// A timed-out call. Safari runs each call in the tab where it started, so only that tab is blocked.
struct Late {
    id: u64,
    tab: String,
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
    late: Vec<Late>,
    timed_out: Option<u64>,
    current: Option<String>,
    tabs: Vec<Tab>,
    pub helpers: Arc<Helpers>,
    pub profiles: Profiles,
    /// The current session.
    live: Session,
    /// Ended sessions whose folders still exist.
    ended: Vec<Session>,
    members: Vec<Weak<()>>,
    used: Instant,
}

impl Driver {
    /// `shutdown` becomes readable when the service stops, which ends every wait.
    pub fn new(config: Config, shutdown: RawFd) -> Self {
        let browser = Browser::new(&config);
        let ended = fs::read(config.folder.join("sessions.json"))
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        let profiles = Profiles::new(&config.folder);
        Self {
            config,
            browser,
            shutdown,
            process: None,
            ready: false,
            generation: 0,
            next_id: 0,
            late: Vec::new(),
            timed_out: None,
            current: None,
            tabs: Vec::new(),
            helpers: Arc::default(),
            profiles,
            live: Session::default(),
            ended,
            members: Vec::new(),
            used: Instant::now(),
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
        if self.ready {
            self.note_folders();
        }
        self.ready = false;
        self.late.clear();
        self.current = None;
        self.tabs.clear();
        self.members.clear();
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
        if self.live != Session::default() {
            self.ended.push(std::mem::take(&mut self.live));
        }
        self.clean();
    }

    /// Records which folders belong to the session, so that a crash cannot leave them behind.
    fn note_folders(&mut self) {
        let before = self.live.folders.len();
        for folder in self.browser.folders() {
            if !self.live.folders.contains(&folder) {
                self.live.folders.push(folder);
            }
        }
        if self.live.folders.len() != before {
            self.helpers.keep();
            self.record();
        }
    }

    fn record(&self) {
        let current = Some(&self.live).filter(|live| **live != Session::default());
        let sessions: Vec<_> = self.ended.iter().chain(current).collect();
        let path = self.config.folder.join("sessions.json");
        if let Err(error) = profiles::write_private(&path, &json!(sessions)) {
            eprintln!("{error}");
        }
    }

    /// Saves the profiles of ended sessions and deletes their folders. What fails stays recorded.
    pub fn clean(&mut self) {
        if self.ended.is_empty() || !(self.process.is_some() || self.browser.close()) {
            return self.record();
        }
        let helpers = Arc::clone(&self.helpers);
        for session in &mut self.ended {
            if let (Some(profile), Some(folder)) = (&session.profile, session.folders.first()) {
                let work = Work::Save {
                    folder: folder.clone(),
                    to: self.profiles.data(profile),
                };
                match helpers.ask(&work) {
                    Ok(_) | Err(Failure::Missing) => session.profile = None,
                    Err(Failure::Other(_)) => continue,
                }
            }
            session.folders.retain(|folder| {
                let work = Work::Remove {
                    folder: folder.clone(),
                };
                matches!(helpers.ask(&work), Err(Failure::Other(_)))
            });
        }
        self.ended.retain(|session| !session.folders.is_empty());
        self.record();
        if self.ended.is_empty() && self.process.is_none() {
            self.helpers.dismiss();
        }
    }

    pub fn leftovers(&self) -> usize {
        self.ended.iter().map(|session| session.folders.len()).sum()
    }

    pub fn profile(&self) -> Option<&str> {
        self.live.profile.as_deref()
    }

    /// Keeps other clients out of an open profile, and notes that the session is in use.
    pub fn admit(&mut self, client: &Weak<()>) -> Result<(), String> {
        if let Some(name) = self.profile()
            && !self.members.iter().any(|member| member.ptr_eq(client))
        {
            return Err(format!(
                "{TAKEN}: another agent has the profile `{name}` open. This call did not run. Try again in a few minutes; the profile closes by itself when it is not used."
            ));
        }
        self.used = Instant::now();
        Ok(())
    }

    /// Ends the current session and opens a profile in a new one. Returns its first tab.
    pub fn open_profile(&mut self, name: &str, client: &Weak<()>) -> Result<String, String> {
        self.settle();
        self.profiles.touch(name)?;
        if self.ready && self.alive() {
            if self.profile() == Some(name) {
                self.members.push(client.clone());
                return self.first_tab();
            }
            let open = self.handles()?;
            let busy = self.tabs.iter().any(|tab| {
                open.contains(&tab.handle)
                    && tab
                        .users
                        .iter()
                        .any(|user| user.strong_count() > 0 && !user.ptr_eq(client))
            });
            if busy {
                return Err(format!(
                    "{TAKEN}: other agents have tabs open, and a profile needs a session of its own. This call did not run. Try again in a few minutes."
                ));
            }
        }
        // Without file access the sign-ins of the profile could be neither loaded nor saved.
        self.helpers.wait();
        let known = self.helpers.ask(&Work::Folders)?;
        let known: Vec<String> = serde_json::from_value(known).unwrap_or_default();
        self.stop();
        if self
            .ended
            .iter()
            .any(|it| it.profile.as_deref() == Some(name))
        {
            return Err(
                "The last session of this profile is not saved yet. Try again later.".into(),
            );
        }
        self.ensure()?;
        let from = self.profiles.data(name);
        let tab = match from.exists() {
            true => self.restored_tab(from, known),
            false => self.first_tab(),
        };
        if tab.is_err() || self.live.folders.is_empty() {
            // No profile is set yet, so the saved data stays as it is.
            self.stop();
            return Err(tab
                .err()
                .unwrap_or_else(|| "Safari's data folder was not found.".into()));
        }
        self.live.profile = Some(name.into());
        self.record();
        self.members.push(client.clone());
        self.used = Instant::now();
        tab
    }

    fn first_tab(&mut self) -> Result<String, String> {
        let reply = self.tool("create_tab", "{}")?;
        self.note_folders();
        self.tab_of(&reply)
    }

    fn tab_of(&self, reply: &Reply) -> Result<String, String> {
        serde_json::from_str::<TabInfo>(&reply.text())
            .map(|tab| tab.handle)
            .map_err(|_| format!("Could not open a tab: {}", reply.text()))
    }

    /// Safari chooses a new folder with the first tab, and its network process then reads that folder
    /// once. With the process paused, the saved data gets there first.
    fn restored_tab(&mut self, from: PathBuf, known: Vec<String>) -> Result<String, String> {
        let pause = self
            .browser
            .pause()
            .ok_or("Safari's network process was not found, so the profile stays closed.")?;
        self.next_id += 1;
        let id = self.next_id;
        let line = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"create_tab\",\"arguments\":{{}}}}}}\n"
        );
        self.exchange(line.as_bytes(), None, START_TIMEOUT)?;
        let folder = self.helpers.ask(&Work::Seed { from, known });
        drop(pause);
        let reply = self.exchange(b"", Some(id), self.config.call_timeout)?;
        let folder = folder?;
        self.live.folders.extend(folder.as_str().map(String::from));
        self.note_folders();
        self.tab_of(&reply.ok_or(UNANSWERED)?)
    }

    /// Saves and closes the open profile.
    pub fn close_profile(&mut self) -> Result<String, String> {
        let Some(name) = self.profile().map(String::from) else {
            return Err("No profile is open.".into());
        };
        self.stop();
        match self
            .ended
            .iter()
            .any(|it| it.profile.as_ref() == Some(&name))
        {
            true => Err(format!(
                "The profile `{name}` is closed but not saved yet. {NO_HELPER}"
            )),
            false => Ok(name),
        }
    }

    /// Deletes a profile, including a save that still waits.
    pub fn discard(&mut self, name: &str) -> Result<(), String> {
        self.profiles.delete(name)?;
        for session in &mut self.ended {
            session.profile.take_if(|profile| profile == name);
        }
        self.record();
        Ok(())
    }

    /// Whether the session is no longer needed.
    fn unused(&mut self) -> Result<bool, String> {
        let idle = self.used.elapsed();
        if self.live.profile.is_some() {
            self.members.retain(|member| member.strong_count() > 0);
            return Ok(self.members.is_empty() || idle >= self.config.profile_end);
        }
        Ok(idle >= self.config.forgotten_end
            || (idle >= self.config.idle_end && self.handles()?.is_empty()))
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
                        self.timed_out = id;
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
            self.late.retain(|late| late.id != id);
            if wanted == Some(id) {
                return Some(reply);
            }
        }
        None
    }

    /// Takes late answers, which free their tabs again, and notices a driver that has exited.
    fn settle(&mut self) {
        loop {
            // A late answer can already wait behind an earlier one.
            self.next_reply(None);
            let Some(process) = &mut self.process else {
                return;
            };
            match process.lines.fill(process.output.as_fd()) {
                Ok(count) if count > 0 => {}
                Err(error) if would_wait(&error) => return,
                _ => return self.stop(),
            }
        }
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn tools(&mut self) -> Result<Reply, String> {
        self.settle();
        self.start()?;
        self.request("tools/list", "{}", START_TIMEOUT)
    }

    /// Opens the automation session if needed.
    pub fn ensure(&mut self) -> Result<(), String> {
        self.settle();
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
        let in_tab = !TAB_FREE.contains(&name);
        if in_tab
            && name != "browser_dialogs"
            && let Some(late) = self
                .late
                .iter()
                .find(|it| self.current.as_ref() == Some(&it.tab))
        {
            return Err(format!(
                "This tab is still busy with an earlier call, so this call did not run. {}",
                way_on(&late.tab)
            ));
        }
        let quick = QUICK.contains(&name);
        let limit = match quick {
            true => self.config.read_timeout,
            false => self.config.call_timeout,
        };
        let params = json!({ "name": name }).to_string();
        let params = format!(
            "{},\"arguments\":{arguments}}}",
            params.trim_end_matches('}')
        );
        let reply = match self.request("tools/call", &params, limit) {
            Ok(reply) => reply,
            Err(error) => return Err(self.explain(error, name, in_tab, quick)),
        };
        if reply.failed && reply.body().contains("browser session ended") {
            self.stop();
            return Err(LOST.into());
        }
        if name == "create_tab" && self.live.folders.is_empty() {
            self.note_folders();
        }
        Ok(reply)
    }

    /// Limits a timeout to the tab that caused it. When Safari itself does not answer, only a new session helps.
    fn explain(&mut self, error: String, name: &str, in_tab: bool, quick: bool) -> String {
        let Some(id) = self.timed_out.take() else {
            return error;
        };
        if !in_tab {
            // A new tab can wait for its page. The tab list tells whether Safari still answers at all.
            if !quick {
                return self.handles().err().unwrap_or(error);
            }
            self.stop();
            return LOST.into();
        }
        let Some(tab) = self.current.clone() else {
            return error;
        };
        let effect = match quick && name != "browser_dialogs" {
            true => "The call changed nothing.",
            false => "The call may have run, so check that before you repeat it.",
        };
        let text = format!("The page did not answer. {effect} {}", way_on(&tab));
        self.late.push(Late { id, tab });
        text
    }

    pub fn tab_tool(&mut self, name: &str, handle: &str) -> Result<Reply, String> {
        let arguments = json!({ "handle": handle }).to_string();
        let reply = self.tool(name, &arguments)?;
        if name == "switch_tab" && !reply.failed {
            self.current = Some(handle.into());
        }
        Ok(reply)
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
        self.settle();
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
        self.late.retain(|late| late.tab != handle);
        self.tabs.retain(|tab| tab.handle != handle);
    }

    /// Closes tabs that were not used for long, also when their client is still connected, and ends a session that nobody uses.
    pub fn sweep(&mut self) -> Result<(), String> {
        let limit = self.config.stale_tab;
        let mut stale = Vec::new();
        for tab in &mut self.tabs {
            tab.users.retain(|user| user.strong_count() > 0);
            if tab.used.elapsed() >= limit {
                stale.push(tab.handle.clone());
            }
        }
        if !self.ready || !self.alive() {
            return Ok(());
        }
        if !stale.is_empty() {
            let open = self.handles()?;
            for handle in stale {
                if open.contains(&handle) && self.tab_tool("close_tab", &handle)?.failed {
                    continue;
                }
                self.forget(&handle);
            }
        }
        if self.unused()? {
            self.stop();
        } else {
            self.helpers.keep();
        }
        Ok(())
    }
}

fn way_on(tab: &str) -> String {
    format!(
        "Other tabs still work: call create_tab to go on in a new tab, and close_tab with the handle {tab} for this one."
    )
}

fn would_wait(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
