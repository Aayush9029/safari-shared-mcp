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
    time::Duration,
};

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::{
    Config,
    driver::{Driver, LOST, Reply, STOPPING, TabInfo},
    wire::{self, Lines},
};

const TAB_FREE: [&str; 4] = ["list_tabs", "create_tab", "switch_tab", "close_tab"];
const VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const CANCELED: &str = "notifications/cancelled";
const CLOSED: &str = "Your tab was closed. Call list_tabs, then switch_tab or create_tab.";
pub(crate) const STATUS: &str = "safari-shared/status";
const INSTRUCTIONS: &str = "One Safari session that all agents on this Mac share. A sign-in by one agent works for the others. \
You get your own tab at the first page call. Use list_tabs and switch_tab to continue in a tab that is already open. \
Close your tabs when you finish. Do not sign out, and do not close a tab that you did not open. \
Never start safaridriver yourself: Safari allows one automation session, so a second driver blocks every agent. \
Two agents must not work in the same tab at the same time.";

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
    driver: Mutex<Driver>,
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
                let tools = self.service.tools.get_or_init(|| reply.body().into());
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
        match driver.status() {
            Ok(Some(reply)) => Answer::Driver(reply),
            Ok(None) => Answer::Result(
                json!({"content": [{"type": "text", "text": "No Safari session is open."}]})
                    .to_string()
                    .into(),
            ),
            Err(error) => Answer::tool_error(&error),
        }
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
        let result = self.run_tool(&mut driver, &call.name, arguments);
        driver.blame(self.tab.as_ref());
        if let Some(tab) = &self.tab {
            driver.touch(tab, &self.token());
        }
        match result {
            Ok(reply) => Answer::Driver(reply),
            Err(error) => {
                if !driver.ready() {
                    self.tab = None;
                }
                Answer::tool_error(&error)
            }
        }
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
        if name == "browser_dialogs" && driver.blocked_on(self.tab.as_ref()) {
            return driver.tool(name, arguments);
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
        let reply = driver.tool(name, &arguments)?;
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
