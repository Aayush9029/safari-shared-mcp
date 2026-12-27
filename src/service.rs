use std::{
    borrow::Cow,
    env,
    fs::{self, File, TryLockError},
    io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    process::Command,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::{
    Config,
    driver::{Driver, LOST, Reply, STOPPING, TAKEN, TabInfo},
    profiles::Helpers,
    wire::{self, Lines},
};

pub(crate) const TAB_FREE: [&str; 4] = ["list_tabs", "create_tab", "switch_tab", "close_tab"];
const VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const CANCELED: &str = "notifications/cancelled";
const CLOSED: &str = "Your tab was closed, perhaps after an hour without use. This call did not run. Call create_tab, or list_tabs and switch_tab.";
pub(crate) const HELP: &str = "safari-shared/help";
/// The actions of the `profiles` tool. Version 0.2 had one tool for each, and those names still work.
const PROFILE_ACTIONS: [(&str, &str); 5] = [
    ("list", "list_profiles"),
    ("create", "create_profile"),
    ("open", "open_profile"),
    ("close", "close_profile"),
    ("delete", "delete_profile"),
];
/// How often a page that is still empty after its navigation is read again.
const EMPTY_RETRIES: u32 = 8;
const BUSY_PAUSE: Duration = Duration::from_millis(250);
const EMPTY_PAUSE: Duration = Duration::from_millis(300);
pub(crate) const STATUS: &str = "safari-shared/status";
const INSTRUCTIONS: &str = "One Safari session that all agents on this Mac share, with its sign-ins. Your first page call opens your own tab. \
Close your tabs when you finish. Leave other agents' tabs alone, and never sign out or start safaridriver. \
The session and its sign-ins are deleted when nobody uses it. Only when a later day needs the same sign-in, use the profiles tool.";

static STOP: AtomicBool = AtomicBool::new(false);
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

/// Whether a signal asked the service to stop. No new driver work may start then.
pub(crate) fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    // SAFETY: write is async-signal-safe, and the descriptor stays open for the process lifetime.
    unsafe { libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), b"x".as_ptr().cast(), 1) };
}

struct Service {
    busy_wait: Duration,
    driver: Mutex<Driver>,
    /// Outside the driver's lock, because the driver waits for helpers.
    helpers: Arc<Helpers>,
    tools: OnceLock<String>,
}

impl Service {
    fn lock(&self) -> MutexGuard<'_, Driver> {
        self.driver.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The macOS allocator keeps freed large blocks, which grows a service that runs for days to about
/// 500 MB after some large results. It reads this setting only when a process starts.
const NO_LARGE_CACHE: (&str, &str) = ("MallocLargeCache", "0");

fn limit_memory() {
    if env::var_os(NO_LARGE_CACHE.0).is_none()
        && let Ok(program) = env::current_exe()
    {
        let error = Command::new(program)
            .args(env::args_os().skip(1))
            .env(NO_LARGE_CACHE.0, NO_LARGE_CACHE.1)
            .exec();
        eprintln!("Could not limit the memory cache: {error}");
    }
}

/// Runs the service until SIGTERM, SIGINT or SIGHUP. Call it first, because it can restart the program.
pub fn serve(config: Config) -> Result<(), String> {
    limit_memory();
    let folder = &config.folder;
    fs::create_dir_all(folder)
        .and_then(|()| fs::set_permissions(folder, fs::Permissions::from_mode(0o700)))
        .map_err(|error| format!("Could not prepare {}: {error}", folder.display()))?;
    let guard = File::create(folder.join("serve.lock")).map_err(|error| error.to_string())?;
    match guard.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err("The service already runs.".into()),
        Err(TryLockError::Error(error)) => return Err(format!("Could not lock: {error}")),
    }
    let path = config.socket();
    if UnixStream::connect(&path).is_ok() {
        return Err("Another service already answers on the socket.".into());
    }

    let (signal, shutdown) = UnixStream::pair().map_err(|error| error.to_string())?;
    SIGNAL_PIPE.store(signal.as_raw_fd(), Ordering::Relaxed);
    let handler = on_signal as extern "C" fn(libc::c_int);
    for number in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::signal(number, handler as libc::sighandler_t) };
    }

    let driver = Driver::new(config.clone(), shutdown.as_raw_fd());
    driver.recover();
    let _ = fs::remove_file(&path);
    unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(&path);
    unsafe { libc::umask(0o077) };
    let listener =
        listener.map_err(|error| format!("Could not listen on {}: {error}", path.display()))?;
    let inode = fs::metadata(&path).map(|file| file.ino()).ok();
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;

    let service = Arc::new(Service {
        busy_wait: config.busy_wait,
        helpers: Arc::clone(&driver.helpers),
        driver: Mutex::new(driver),
        tools: OnceLock::new(),
    });
    let sweeper = Arc::clone(&service);
    thread::spawn(move || {
        loop {
            thread::sleep(config.sweep_every);
            if let Err(error) = sweeper.lock().sweep() {
                eprintln!("Could not close old tabs: {error}");
            }
        }
    });

    loop {
        let interests = [
            (listener.as_raw_fd(), libc::POLLIN),
            (shutdown.as_raw_fd(), libc::POLLIN),
        ];
        match wire::poll(interests, None) {
            Ok(Some([_, 0])) => {}
            _ => break,
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let service = Arc::clone(&service);
                let client = thread::Builder::new().name("client".into());
                if let Err(error) = client.spawn(move || Client::new(&service, stream).run()) {
                    eprintln!("Could not serve a client: {error}");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => {
                eprintln!("Could not accept a client: {error}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    // New clients must not queue behind the shutdown. The lock file still keeps a new service away.
    if fs::metadata(&path).map(|file| file.ino()).ok() == inode {
        let _ = fs::remove_file(&path);
    }
    drop(listener);
    // Every wait in the driver ends now, so the lock is soon free. Clients never get it back.
    let mut driver = service.lock();
    driver.stop();
    std::mem::forget(driver);
    Ok(())
}

#[derive(Deserialize)]
struct Request<'a> {
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    #[serde(borrow)]
    method: Option<Cow<'a, str>>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Call<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Default, Deserialize)]
struct Target<'a> {
    #[serde(borrow)]
    handle: Option<Cow<'a, str>>,
    #[serde(borrow)]
    tab_uuid: Option<Cow<'a, str>>,
}

enum Answer<'a> {
    Driver(Reply),
    Result(Cow<'a, str>),
    Error(i32, String),
    /// The client canceled the call before it ran.
    Canceled,
    /// The client left, so its remaining calls must not run either.
    Departed,
}

impl Answer<'_> {
    fn tool_error(text: &str) -> Self {
        Self::Result(
            json!({"content": [{"type": "text", "text": text}], "isError": true})
                .to_string()
                .into(),
        )
    }
}

struct Client<'a> {
    service: &'a Service,
    stream: UnixStream,
    lines: Lines,
    tab: Option<String>,
    profile: Option<String>,
    /// The options of this client's latest get_page_content call.
    reading: String,
    generation: u64,
    alive: Arc<()>,
}

impl<'a> Client<'a> {
    fn new(service: &'a Service, stream: UnixStream) -> Self {
        Self {
            service,
            stream,
            lines: Lines::default(),
            tab: None,
            profile: None,
            reading: "{}".into(),
            generation: 0,
            alive: Arc::new(()),
        }
    }

    fn run(mut self) {
        if self.stream.set_nonblocking(false).is_err() {
            return;
        }
        wire::widen(self.stream.as_fd());
        let mut line = Vec::new();
        loop {
            while self.lines.pop(&mut line) {
                if self.answer(&line).is_err() {
                    return;
                }
                wire::recycle(&mut line);
            }
            if !matches!(self.lines.fill(self.stream.as_fd()), Ok(count) if count > 0) {
                return;
            }
        }
    }

    fn answer(&mut self, line: &[u8]) -> io::Result<()> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let request: Request = match serde_json::from_slice(line) {
            Ok(request) => request,
            Err(error) => {
                let (code, message) = match error.classify() {
                    serde_json::error::Category::Data => (-32600, "Invalid request"),
                    _ => (-32700, "Parse error"),
                };
                return self.send("null", &Answer::Error(code, message.into()));
            }
        };
        let (Some(id), Some(method)) = (request.id, request.method) else {
            return Ok(());
        };
        if !id
            .get()
            .starts_with(|first: char| first == '"' || first == '-' || first.is_ascii_digit())
        {
            let answer = Answer::Error(-32600, "Invalid request ID".into());
            return self.send("null", &answer);
        }
        if method == HELP {
            let stays = request
                .params
                .is_some_and(|params| params.get().contains("\"stay\":true"));
            self.help(stays);
            // The service writes to this connection from now on, and nobody reads it here.
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let params = request.params.map_or("{}", RawValue::get);
        let answer = match &*method {
            "tools/call" => self.call(id.get(), params),
            "ping" => Answer::Result("{}".into()),
            "initialize" => Answer::Result(greeting(params).into()),
            "tools/list" => self.tools(id.get()),
            STATUS => self.status(id.get()),
            _ => Answer::Error(-32601, "Method not found".into()),
        };
        self.send(id.get(), &answer)
    }

    fn send(&self, id: &str, answer: &Answer) -> io::Result<()> {
        let error;
        let (key, body) = match answer {
            Answer::Driver(reply) => (reply.key, reply.body()),
            Answer::Result(body) => ("result", &**body),
            Answer::Error(code, message) => {
                error = json!({"code": code, "message": message}).to_string();
                ("error", error.as_str())
            }
            Answer::Canceled => return Ok(()),
            Answer::Departed => return Err(io::ErrorKind::BrokenPipe.into()),
        };
        let head = format!(r#"{{"jsonrpc":"2.0","id":{id},"{key}":"#);
        wire::write_parts(&self.stream, [head.as_bytes(), body.as_bytes(), b"}\n"])
    }

    /// Takes the driver, unless the call must not run anymore. The check also covers calls that waited
    /// behind an earlier call of the same client.
    fn driver(&mut self, id: &str) -> Result<MutexGuard<'a, Driver>, Answer<'a>> {
        let driver = self.service.lock();
        if stopping() {
            return Err(Answer::Error(-32603, STOPPING.into()));
        }
        while matches!(self.lines.fill_waiting(self.stream.as_fd()), Ok(count) if count > 0) {}
        if wire::hung_up(self.stream.as_fd()) {
            return Err(Answer::Departed);
        }
        if self.canceled(id) {
            return Err(Answer::Canceled);
        }
        Ok(driver)
    }

    fn canceled(&self, id: &str) -> bool {
        #[derive(Deserialize)]
        struct Canceled<'a> {
            #[serde(borrow, rename = "requestId")]
            id: &'a RawValue,
        }
        self.lines.waiting(CANCELED.as_bytes()).any(|line| {
            serde_json::from_slice::<Request>(line).is_ok_and(|note| {
                note.method.as_deref() == Some(CANCELED)
                    && note
                        .params
                        .and_then(|params| serde_json::from_str::<Canceled>(params.get()).ok())
                        .is_some_and(|canceled| canceled.id.get() == id)
            })
        })
    }

    fn tools(&mut self, id: &str) -> Answer<'a> {
        if let Some(tools) = self.service.tools.get() {
            return Answer::Result(tools.as_str().into());
        }
        let mut driver = match self.driver(id) {
            Ok(driver) => driver,
            Err(answer) => return answer,
        };
        // Another client can have filled the cache during the wait.
        if let Some(tools) = self.service.tools.get() {
            return Answer::Result(tools.as_str().into());
        }
        match driver.tools() {
            Ok(reply) if reply.failed => Answer::Driver(reply),
            Ok(reply) => {
                let tools = self.service.tools.get_or_init(|| tool_list(reply.body()));
                Answer::Result(tools.as_str().into())
            }
            Err(error) => Answer::Error(-32603, error),
        }
    }

    fn status(&mut self, id: &str) -> Answer<'a> {
        let mut driver = match self.driver(id) {
            Ok(driver) => driver,
            Err(answer) => return answer,
        };
        let text = match driver.status() {
            Ok(Some(reply)) if reply.failed => return Answer::Driver(reply),
            Ok(Some(reply)) => reply.text(),
            Ok(None) => "No Safari session is open.".into(),
            Err(error) => return Answer::tool_error(&error),
        };
        let status = json!({
            "content": [{"type": "text", "text": text}],
            "profile": driver.profile(),
            "leftovers": driver.leftovers(),
        });
        Answer::Result(status.to_string().into())
    }

    /// Turns this connection into one that does file work for the service.
    fn help(&self, stays: bool) {
        let Ok(stream) = self.stream.try_clone() else {
            return;
        };
        self.service.helpers.add(stream, stays);
        // An earlier session can still wait for a client with file access.
        self.service.lock().clean();
    }

    /// The tools that this service adds to those of Safari.
    fn profile_tool(
        &mut self,
        driver: &mut Driver,
        name: &str,
        arguments: &str,
    ) -> Result<String, String> {
        #[derive(Default, Deserialize)]
        struct Wanted {
            #[serde(default)]
            action: String,
            #[serde(default)]
            name: String,
            #[serde(default)]
            reason: String,
        }
        let wanted: Wanted = serde_json::from_str(arguments).unwrap_or_default();
        let name = match name {
            "profiles" => PROFILE_ACTIONS
                .iter()
                .find(|(action, _)| *action == wanted.action)
                .map(|(_, name)| *name)
                .ok_or("The action is list, create, open, close or delete.")?,
            name => name,
        };
        match name {
            "list_profiles" => return Ok(driver.profiles.list(driver.profile()).to_string()),
            "delete_profile" => {
                if driver.profile() == Some(&wanted.name) {
                    return Err("This profile is open. Use the action close first.".into());
                }
                driver.discard(&wanted.name)?;
                return Ok(format!("Deleted the profile `{}`.", wanted.name));
            }
            _ => driver.admit(&self.token())?,
        }
        if name == "close_profile" {
            let closed = driver.close_profile()?;
            (self.tab, self.profile) = (None, None);
            return Ok(format!("Saved and closed the profile `{closed}`."));
        }
        if name == "create_profile" {
            driver.profiles.create(&wanted.name, &wanted.reason)?;
        }
        let tab = driver.open_profile(&wanted.name, &self.token());
        if tab.is_err() && name == "create_profile" {
            let _ = driver.profiles.delete(&wanted.name);
        }
        let tab = tab?;
        self.generation = driver.generation;
        self.profile = Some(wanted.name);
        self.tab = Some(tab.clone());
        Ok(json!({"profile": self.profile, "handle": tab}).to_string())
    }

    fn call(&mut self, id: &str, params: &str) -> Answer<'a> {
        let Ok(call) = serde_json::from_str::<Call>(params) else {
            return Answer::Error(-32602, "A tool call needs a name".into());
        };
        let arguments = call.arguments.map_or("{}", RawValue::get);
        if !arguments.starts_with('{') {
            return Answer::Error(-32602, "Tool arguments must be an object".into());
        }
        let mut driver = match self.driver(id) {
            Ok(driver) => driver,
            Err(answer) => return answer,
        };
        let deadline = Instant::now() + self.service.busy_wait;
        // An agent that has to try again needs more calls than one that waits here.
        let taken = |error: &String| error.starts_with(TAKEN) && Instant::now() < deadline;
        if call.name == "profiles" || PROFILE_ACTIONS.iter().any(|(_, name)| *name == call.name) {
            let mut result = self.profile_tool(&mut driver, &call.name, arguments);
            while result.as_ref().is_err_and(taken) {
                drop(driver);
                thread::sleep(BUSY_PAUSE);
                driver = match self.driver(id) {
                    Ok(driver) => driver,
                    Err(answer) => return answer,
                };
                result = self.profile_tool(&mut driver, &call.name, arguments);
            }
            if let Some(tab) = &self.tab {
                driver.touch(tab, &self.token());
            }
            return match result {
                Ok(text) => Answer::Result(
                    json!({"content": [{"type": "text", "text": text}]})
                        .to_string()
                        .into(),
                ),
                Err(error) => Answer::tool_error(&error),
            };
        }
        let mut result = self.run_tool(&mut driver, &call.name, arguments);
        while result.as_ref().is_err_and(taken) {
            drop(driver);
            thread::sleep(BUSY_PAUSE);
            driver = match self.driver(id) {
                Ok(driver) => driver,
                Err(answer) => return answer,
            };
            result = self.run_tool(&mut driver, &call.name, arguments);
        }
        if let Some(tab) = &self.tab {
            driver.touch(tab, &self.token());
        }
        match result {
            Ok(reply) if call.name == "navigate_to_url" && is_empty_page(&reply) => {
                drop(driver);
                self.filled_page(id, reply)
            }
            Ok(reply) => {
                if call.name == "get_page_content" && !arguments.contains("savePath") {
                    self.reading = arguments.into();
                }
                Answer::Driver(reply)
            }
            Err(error) => {
                if !driver.ready() {
                    self.tab = None;
                }
                Answer::tool_error(&error)
            }
        }
    }

    /// Reads an empty page again until it shows something. Other clients can work during the pauses.
    fn filled_page(&mut self, id: &str, empty: Reply) -> Answer<'a> {
        for _ in 0..EMPTY_RETRIES {
            thread::sleep(EMPTY_PAUSE);
            let mut driver = match self.driver(id) {
                Ok(driver) => driver,
                Err(answer) => return answer,
            };
            // Safari also uses the options of the latest get_page_content call for navigations.
            let reading = self.reading.clone();
            match self.run_tool(&mut driver, "get_page_content", &reading) {
                Ok(reply) if is_empty_page(&reply) => {}
                Ok(reply) if !reply.failed => return Answer::Driver(reply),
                _ => break,
            }
        }
        Answer::Driver(empty)
    }

    fn token(&self) -> Weak<()> {
        Arc::downgrade(&self.alive)
    }

    fn run_tool(
        &mut self,
        driver: &mut Driver,
        name: &str,
        arguments: &str,
    ) -> Result<Reply, String> {
        driver.admit(&self.token())?;
        if self.profile.as_deref() != driver.profile()
            && let Some(name) = self.profile.take()
        {
            self.tab = None;
            return Err(format!(
                "The profile `{name}` is closed. Its sign-ins are kept. Use the profiles action open to use it again; this call did not run."
            ));
        }
        driver.ensure()?;
        if self.generation != driver.generation {
            self.generation = driver.generation;
            if self.tab.take().is_some() {
                return Err(LOST.into());
            }
        }
        let target: Target = serde_json::from_str(arguments).unwrap_or_default();
        if name == "create_tab" {
            return self.create_tab(driver, arguments);
        }
        let mut arguments = Cow::Borrowed(arguments);
        let mut target = target;
        if name == "close_tab" && target.handle.is_none() {
            let Some(tab) = self.tab.clone() else {
                return Err("You have no open tab.".into());
            };
            arguments = json!({ "handle": tab }).to_string().into();
            target.handle = Some(tab.into());
        }
        if name == "navigate_to_url"
            && let Some(wanted) = target
                .tab_uuid
                .as_deref()
                .filter(|wanted| !wanted.is_empty())
        {
            let wanted = match wanted.starts_with("page-") {
                true => wanted.to_owned(),
                false => format!("page-{wanted}"),
            };
            let reply = driver.tab_tool("switch_tab", &wanted)?;
            if reply.failed {
                return Ok(reply);
            }
            self.tab = Some(wanted);
            let mut map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&arguments).map_err(|error| error.to_string())?;
            map.remove("tab_uuid");
            arguments = serde_json::Value::from(map).to_string().into();
        } else if !TAB_FREE.contains(&name) {
            self.focus(driver)?;
        }
        let mut reply = driver.tool(name, &arguments)?;
        if name == "screenshot" && reply.failed && reply.body().contains("Failed to write") {
            // Safari's sandbox cannot write to every folder, but always to its own.
            let mut map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&arguments).unwrap_or_default();
            if map.remove("savePath").is_some() {
                reply = driver.tool(name, &serde_json::Value::from(map).to_string())?;
            }
        }
        if !reply.failed
            && let Some(handle) = target.handle
        {
            if name == "switch_tab" {
                self.tab = Some(handle.into_owned());
            } else if name == "close_tab" {
                driver.forget(&handle);
                self.tab.take_if(|tab| *tab == handle);
            }
        }
        Ok(reply)
    }

    /// Makes this client's tab current. The driver itself rejects a closed tab, so one command both
    /// checks and selects it, and the next command can never reach another client's tab.
    fn focus(&mut self, driver: &mut Driver) -> Result<(), String> {
        if self.tab.is_none() {
            let reply = self.create_tab(driver, "{}")?;
            if reply.failed {
                return Err(format!("Could not open a tab: {}", reply.text()));
            }
        }
        let Some(tab) = &self.tab else {
            return Err("Could not identify the new tab. Call list_tabs, then switch_tab.".into());
        };
        let reply = driver.tab_tool("switch_tab", tab)?;
        if !reply.failed {
            return Ok(());
        }
        if driver.handles()?.contains(tab) {
            return Err(format!("Could not switch to your tab: {}", reply.text()));
        }
        driver.forget(tab);
        self.tab = None;
        Err(CLOSED.into())
    }

    fn create_tab(&mut self, driver: &mut Driver, arguments: &str) -> Result<Reply, String> {
        let reply = driver.tool("create_tab", arguments)?;
        if reply.failed {
            return Ok(reply);
        }
        self.tab = serde_json::from_str::<TabInfo>(&reply.text())
            .ok()
            .map(|tab| tab.handle);
        Ok(reply)
    }
}

fn greeting(params: &str) -> String {
    #[derive(Default, Deserialize)]
    struct Hello<'a> {
        #[serde(borrow, rename = "protocolVersion")]
        version: Option<Cow<'a, str>>,
    }
    let hello: Hello = serde_json::from_str(params).unwrap_or_default();
    let version = VERSIONS
        .into_iter()
        .find(|version| hello.version.as_deref() == Some(version))
        .unwrap_or(VERSIONS[VERSIONS.len() - 1]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "safari-shared-mcp", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
    .to_string()
}

/// Corrects statements in Safari's descriptions that make calls fail, and adds the profile tool.
fn tool_list(list: &str) -> String {
    const CORRECTIONS: [(&str, &str); 6] = [
        (
            "Close a browser tab by its handle.",
            "Close a browser tab. Without a handle, this closes your own tab.",
        ),
        // Safari 27 does not define `$uid` in scripts.
        (
            " Use `$uid(N)` to reference DOM elements by their UID from get_page_content output (e.g. `return $uid(42).href`).",
            "",
        ),
        (" Supports $uid(N) macros.", ""),
        (
            "Returns the UUID and info of the new tab.",
            "Returns its handle.",
        ),
        (" and `evaluate_javascript` (`$uid(42)`)", ""),
        (
            "When omitted, `text` is treated as a find-in-page search;",
            "Required for `type`. When omitted, `text` is treated as a find-in-page search;",
        ),
    ];
    let mut list = list.to_owned();
    for (wrong, right) in CORRECTIONS {
        list = list.replace(wrong, right);
    }
    let Ok(mut result) = serde_json::from_str::<serde_json::Value>(&list) else {
        return list;
    };
    if let Some(tools) = result["tools"].as_array_mut() {
        for tool in tools.iter_mut().filter(|tool| tool["name"] == "close_tab") {
            tool["inputSchema"]["required"] = json!([]);
        }
        tools.push(json!({
            "name": "profiles",
            "description": "Named sessions that keep their sign-ins for a later day, such as for a daily check. Not for work that ends today. Call `list` first. `create` (name, reason) and `open` (name) end the current session and return a new tab. They need other agents to have no tabs open, and keep them out until you `close`, which saves the profile. `delete` removes one for good.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": PROFILE_ACTIONS.map(|(action, _)| action)},
                    "name": {"type": "string", "description": "Lowercase letters, digits and hyphens."},
                    "reason": {"type": "string", "description": "Which later work needs the sign-in."},
                },
                "required": ["action"],
            },
        }));
    }
    result.to_string()
}

/// Whether a navigation returned before the page showed anything, as many script-driven sites do.
fn is_empty_page(reply: &Reply) -> bool {
    #[derive(Deserialize)]
    struct Page {
        content: String,
        url: String,
    }
    !reply.failed
        && serde_json::from_str::<Page>(&reply.text())
            .is_ok_and(|page| page.url.starts_with("http") && page.content.trim().len() <= 40)
}
