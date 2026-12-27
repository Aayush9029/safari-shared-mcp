//! Synthetic Safari driver, private service, and benchmark. Nothing here touches Safari.
//!
//! cargo run --release --example harness -- bench [--samples N] [--delay-us N] [--clients N]
//! cargo run --release --example harness -- bench --client "<stdio command>"   (service already running)

use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use safari_shared_mcp::{Config, bridge, service};
use serde_json::{Value, json};

pub fn main() {
    let words: Vec<_> = env::args().skip(1).collect();
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let result = match words.as_slice() {
        ["driver", options @ ..] => {
            driver(options);
            Ok(())
        }
        // The command name and arguments imitate an automation browser process.
        ["--network"] => {
            network();
            Ok(())
        }
        ["--automation"] => {
            unsafe { libc::alarm(120) };
            if env::args()
                .next()
                .is_some_and(|name| name.ends_with("SlowBrowser"))
            {
                quit_slowly();
            }
            hold_folders();
            thread::sleep(Duration::from_secs(120));
            Ok(())
        }
        ["serve", folder, options @ ..] => {
            // Ends a service that a killed test run left behind. Zero means no limit.
            unsafe { libc::alarm(number(options, "--lifetime", 0) as u32) };
            service::serve(config(folder, options))
        }
        ["bridge", folder, options @ ..] => bridge::run(&config(folder, options)),
        // The real Safari with a private service folder, for checks beside an installed service.
        ["live-serve", folder] => live(folder).and_then(service::serve),
        ["live-bridge", folder] => live(folder).and_then(|config| bridge::run(&config)),
        ["assist", folder, options @ ..] => {
            unsafe { libc::alarm(120) };
            bridge::help(&config(folder, options), true).map_err(|error| error.to_string())
        }
        ["live-assist", folder] => live(folder)
            .and_then(|config| bridge::help(&config, true).map_err(|error| error.to_string())),
        ["bench", options @ ..] => {
            bench(options);
            Ok(())
        }
        _ => Err("usage: harness bench | serve <folder> | bridge <folder> | driver".into()),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

/// Session folders whose data the network process has read, or that the browser has open.
fn folders(container: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(container).into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).collect()
}

/// Imitates the part of Safari that keeps files of its session open, and starts the network process.
fn hold_folders() {
    let Some(container) = env::var_os("SSM_CONTAINER").map(PathBuf::from) else {
        return;
    };
    let program = env::current_exe().unwrap();
    let network = PathBuf::from(format!("{}-net", program.display()));
    let mut child = Command::new(network).arg("--network").spawn().unwrap();
    let mut held = Vec::new();
    loop {
        for folder in folders(&container) {
            let marker = folder.join("SearchHistory/held");
            if folder.join("SearchHistory").exists() && !marker.exists() {
                held.push(fs::File::create(marker).unwrap());
            }
        }
        let _ = child.try_wait();
        thread::sleep(Duration::from_millis(5));
    }
}

/// Imitates WebKit's network process: it reads the cookies of a new folder one time.
fn network() {
    let container = PathBuf::from(env::var_os("SSM_CONTAINER").unwrap());
    let browser = std::os::unix::process::parent_id();
    unsafe { libc::alarm(120) };
    while std::os::unix::process::parent_id() == browser {
        for folder in folders(&container) {
            let loaded = folder.join("SearchHistory/loaded");
            if folder.join("SearchHistory").exists() && !loaded.exists() {
                let jar = fs::read_to_string(folder.join("Cookies/jar")).unwrap_or_default();
                let _ = fs::write(loaded, jar);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn parent(pid: i32) -> i32 {
    let output = Command::new("/bin/ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output();
    let text = String::from_utf8_lossy(&output.unwrap().stdout)
        .trim()
        .to_owned();
    text.parse().unwrap_or(-1)
}

/// Imitates a browser that needs a second to quit.
fn quit_slowly() {
    unsafe {
        let mut signals = 0;
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        libc::sigprocmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        fs::write(env::current_exe().unwrap().with_extension("ready"), "").unwrap();
        libc::sigwait(&signals, &mut 0);
    }
    thread::sleep(Duration::from_secs(1));
    std::process::exit(0);
}

fn live(folder: &str) -> Result<Config, String> {
    let idle = Duration::from_secs(8);
    Ok(Config {
        folder: folder.into(),
        starter: None,
        assistant: vec![
            env::current_exe().unwrap().into(),
            "live-assist".into(),
            folder.into(),
        ],
        idle_end: idle,
        sweep_every: Duration::from_secs(1),
        ..Config::system()?
    })
}

fn option<'a>(options: &[&'a str], name: &str) -> Option<&'a str> {
    let index = options.iter().position(|word| *word == name)?;
    options.get(index + 1).copied()
}

fn number(options: &[&str], name: &str, default: u64) -> u64 {
    option(options, name).map_or(default, |text| text.parse().expect("a number"))
}

fn config(folder: &str, options: &[&str]) -> Config {
    let program = env::current_exe().unwrap().to_string_lossy().into_owned();
    let assistant = [&program, "assist", folder].map(OsString::from);
    let assistant = assistant
        .into_iter()
        .chain(options.iter().map(OsString::from));
    let assistant = assistant.collect();
    let mut driver = vec![program, "driver".into()];
    driver.extend(options.iter().map(|word| word.to_string()));
    let suffix = option(options, "--browser")
        .and_then(|path| path.rfind('/').map(|index| path[index..].to_owned()))
        .unwrap_or_else(|| "/no-browser".into());
    let milliseconds = |name, default| Duration::from_millis(number(options, name, default));
    Config {
        folder: folder.into(),
        driver,
        network: format!("{suffix}-net"),
        browser: suffix,
        owner: parent,
        assistant,
        container: option(options, "--container").map_or_else(
            || PathBuf::from(folder).join("SafariAutomation"),
            PathBuf::from,
        ),
        idle_end: milliseconds("--idle-ms", 3_600_000),
        forgotten_end: milliseconds("--forgotten-ms", 3_600_000),
        profile_end: milliseconds("--profile-ms", 3_600_000),
        starter: option(options, "--start").map(|program| vec![program.into()]),
        call_timeout: milliseconds("--timeout-ms", 10_000),
        read_timeout: milliseconds("--read-ms", 10_000),
        stale_tab: milliseconds("--stale-ms", 3_600_000),
        sweep_every: milliseconds("--sweep-ms", 300_000),
        busy_wait: milliseconds("--wait-ms", 0),
    }
}

/// Newline-delimited MCP like `safaridriver --mcp`. `evaluate_javascript` expressions select faults.
fn driver(options: &[&str]) {
    let delay = Duration::from_micros(number(options, "--delay-us", 0));
    let log = option(options, "--log").map(PathBuf::from);
    let browser = option(options, "--browser");
    let refuse = option(options, "--refuse").is_some_and(|path| Path::new(path).exists());
    let note = |text: &str| {
        if let Some(path) = &log {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            writeln!(file, "{text}").unwrap();
        }
    };
    note("start");
    let mut output = BufWriter::new(io::stdout().lock());
    let mut open: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut created = 0;
    let mut add = |open: &mut Vec<String>| {
        created += 1;
        let tab = format!("page-00000000-0000-0000-0000-{created:012X}");
        open.push(tab.clone());
        tab
    };
    let mut commands = 0;
    let container = option(options, "--container").map(PathBuf::from);
    let mut jar: Option<PathBuf> = None;
    let mut session = false;
    let mut empty_reads = 0;
    let mut held: Vec<Value> = Vec::new();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let message: Value = serde_json::from_str(&line).unwrap();
        let Some(id) = message.get("id") else {
            continue;
        };
        let mut reply = |result: Value| {
            let line = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
            output.write_all(line.as_bytes()).unwrap();
            output.write_all(b"\n").unwrap();
            output.flush().unwrap();
        };
        match message["method"].as_str().unwrap() {
            "initialize" => {
                reply(
                    json!({"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}),
                );
                continue;
            }
            "tools/list" => {
                let tools: Vec<_> = (0..17)
                    .map(|index| json!({"name": format!("tool_{index}"), "description": "d".repeat(300), "inputSchema": {"type": "object"}}))
                    .collect();
                reply(json!({"tools": tools}));
                continue;
            }
            _ => {}
        }
        commands += 1;
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        let name = message["params"]["name"].as_str().unwrap();
        let arguments = &message["params"]["arguments"];
        let expression = arguments["expression"].as_str().unwrap_or_default();
        note(&format!("{name} {expression}"));
        if !session {
            if refuse {
                reply(
                    json!({"isError": true, "content": [{"type": "text", "text": "Could not create a session"}]}),
                );
                continue;
            }
            session = true;
            if container.is_none() {
                current = add(&mut open);
            }
            if let Some(program) = browser {
                // Like Safari, the browser outlives its driver.
                #[allow(clippy::zombie_processes)]
                let _ = Command::new(program)
                    .arg("--automation")
                    .envs(container.iter().map(|path| ("SSM_CONTAINER", path)))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
            }
        }
        // Held calls stay unanswered until a dialog closes. Their answers then follow in the same write.
        if expression == "hold" || arguments["action"] == "hold" {
            held.push(id.clone());
            continue;
        }
        // From now on, Safari itself does not answer.
        if expression == "wedge" {
            thread::sleep(Duration::from_secs(120));
        }
        if arguments["action"] == "dismiss" {
            for id in std::iter::once(id.clone()).chain(held.drain(..)) {
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "Dismissed"}]}});
                writeln!(output, "{reply}").unwrap();
            }
            output.flush().unwrap();
            continue;
        }
        let handle = arguments["handle"].as_str().unwrap_or_default();
        let exists = open.iter().any(|tab| tab == handle);
        let result = match name {
            "list_tabs" => Ok(json!(
                open.iter()
                    .map(|tab| json!({"handle": tab, "title": "page-FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF", "url": "about:blank"}))
                    .collect::<Vec<_>>()
            )
            .to_string()),
            "create_tab" => {
                if let (Some(container), None) = (&container, &jar) {
                    jar = Some(new_folder(container));
                }
 current = add(&mut open);
 Ok(json!({"handle": current, "url": arguments["url"]}).to_string())
 }
            "switch_tab" if exists => {
                current = handle.into();
                Ok(format!("Switched to tab {handle}"))
            }
            "close_tab" if exists => {
                open.retain(|tab| tab != handle);
                Ok("Closed".into())
            }
            "switch_tab" | "close_tab" => Err("Command failed: no such window".into()),
            // A page that shows its text only after some reads.
            "navigate_to_url" | "get_page_content"
                if empty_reads > 0 || arguments["url"] == "https://slow.example" =>
            {
                empty_reads = if name == "navigate_to_url" { 3 } else { empty_reads - 1 };
                let content = match empty_reads {
                    0 => format!("root and the text that this page shows with {arguments}"),
                    _ => "root".into(),
                };
                Ok(json!({"content": content, "url": "https://slow.example/"}).to_string())
            }
            "screenshot" if arguments["savePath"].is_string() => {
                Err("Failed to write screenshot to a folder".into())
            }
            _ if !open.contains(&current) => Err("Command failed: no such window".into()),
            _ => match expression.split_once(':').unwrap_or((expression, "")) {
                ("jar", "") => {
                    let folder = jar.as_ref().unwrap();
                    Ok(fs::read_to_string(folder.join("SearchHistory/loaded")).unwrap())
                }
                ("jar", value) => {
                    let folder = jar.as_ref().unwrap();
                    fs::write(folder.join("Cookies/jar"), value).unwrap();
                    fs::write(folder.join("SearchHistory/loaded"), value).unwrap();
                    Ok(String::new())
                }
                ("crash", _) => std::process::exit(1),
                ("ended", _) => Err("The browser session ended".into()),
                ("commands", _) => Ok(commands.to_string()),
                ("bytes", count) => Ok("x".repeat(count.parse().unwrap())),
                ("sleep", time) => {
                    thread::sleep(Duration::from_millis(time.parse().unwrap()));
                    Ok(current.clone())
                }
                _ => Ok(current.clone()),
            },
        };
        let failed = result.is_err();
        let text = result.unwrap_or_else(|error: String| error);
        reply(json!({"isError": failed, "content": [{"type": "text", "text": text}]}));
    }
    note("stop");
}

/// Creates a session folder like Safari does, and waits until the other processes use it.
fn new_folder(container: &Path) -> PathBuf {
    let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64 & 0xFFFF_FFFF_FFFF;
    let id = format!("{:08X}-0000-0000-0000-{time:012X}", std::process::id());
    let folder = container.join(id);
    for name in ["Cookies", "NetworkCache", "SearchHistory"] {
        fs::create_dir_all(folder.join(name)).unwrap();
    }
    fs::write(folder.join("NetworkCache/big"), vec![0; 100_000]).unwrap();
    let marks = ["SearchHistory/held", "SearchHistory/loaded"];
    while !marks.iter().all(|mark| folder.join(mark).exists()) {
        thread::sleep(Duration::from_millis(5));
    }
    folder
}

struct Agent {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    line: Vec<u8>,
}

impl Agent {
    fn open(command: &[String]) -> Self {
        let mut child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the stdio client must start");
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::with_capacity(256 * 1024, child.stdout.take().unwrap()),
            child,
            line: Vec::new(),
        }
    }

    fn send(&mut self, method: &str, params: Value) -> &[u8] {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .unwrap();
        self.line.clear();
        self.output.read_until(b'\n', &mut self.line).unwrap();
        assert!(
            self.line.ends_with(b"\n"),
            "the service closed the connection"
        );
        &self.line
    }

    fn call(&mut self, name: &str, arguments: Value) -> &[u8] {
        let line = self.send("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(memchr::memmem::find(&line[..line.len().min(200)], b"\"error\"").is_none());
        line
    }

    fn evaluate(&mut self, expression: &str) -> String {
        let line = self.call("evaluate_javascript", json!({"expression": expression}));
        let value: Value = serde_json::from_slice(line).unwrap();
        value["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .into()
    }

    fn close(mut self) {
        drop(self.input);
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Samples(Vec<Duration>);

impl Samples {
    fn time<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = work();
        self.0.push(start.elapsed());
        result
    }

    fn report(&mut self, name: &str) {
        self.0.sort();
        let at =
            |part: f64| self.0[((self.0.len() - 1) as f64 * part) as usize].as_secs_f64() * 1e6;
        println!(
            "{name:<34} n={:<6} median {:>10.1} us   p99 {:>10.1} us",
            self.0.len(),
            at(0.5),
            at(0.99)
        );
    }
}

fn bench(options: &[&str]) {
    let samples = number(options, "--samples", 2000) as usize;
    let clients = number(options, "--clients", 8) as usize;
    let delay = number(options, "--delay-us", 2000);
    let external = option(options, "--client");
    let program = env::current_exe().unwrap().to_string_lossy().into_owned();
    let folder = PathBuf::from(format!("/tmp/ssm-bench-{}", std::process::id()));
    let folder_text = folder.to_string_lossy().into_owned();

    let command: Vec<String> = match external {
        Some(text) => text.split_whitespace().map(Into::into).collect(),
        None => vec![program.clone(), "bridge".into(), folder_text.clone()],
    };
    let serve = |delay: u64| {
        external.is_none().then(|| {
            Command::new(&program)
                .args(["serve", &folder_text, "--delay-us", &delay.to_string()])
                .spawn()
                .unwrap()
        })
    };
    let stop = |service: Option<Child>| {
        if let Some(mut service) = service {
            unsafe { libc::kill(service.id() as i32, libc::SIGTERM) };
            service.wait().unwrap();
        }
    };

    let begin = |samples: &mut Samples| {
        samples.time(|| {
            let mut agent = Agent::open(&command);
            agent.send("initialize", json!({"protocolVersion": "2024-11-05"}));
            agent.send("tools/list", json!({}));
            agent
        })
    };

    if external.is_none() {
        let mut cold = Samples::default();
        for _ in 0..20 {
            let mut service = None;
            let agent = cold.time(|| {
                service = serve(0);
                begin(&mut Samples::default())
            });
            agent.close();
            stop(service);
        }
        cold.report("cold service to tool list");
    }

    let service = serve(0);
    let mut warm = Samples::default();
    begin(&mut Samples::default()).close();
    for _ in 0..(samples / 20).max(20) {
        begin(&mut warm).close();
    }
    warm.report("warm client to tool list");

    let mut agent = begin(&mut Samples::default());
    let mut ping = Samples::default();
    for _ in 0..samples {
        ping.time(|| agent.send("ping", json!({})).len());
    }
    ping.report("ping");

    agent.evaluate("tab");
    let mut page = Samples::default();
    let before: u64 = agent.evaluate("commands").parse().unwrap();
    for _ in 0..samples {
        page.time(|| {
            agent
                .call("evaluate_javascript", json!({"expression": "tab"}))
                .len()
        });
    }
    let after: u64 = agent.evaluate("commands").parse().unwrap();
    page.report("page call, no driver delay");
    println!(
        "{:<34} {:.2}",
        "driver commands per page call",
        (after - before) as f64 / (samples + 1) as f64
    );

    let resident = |when: &str| {
        if let Some(service) = &service {
            let output = Command::new("/bin/ps")
                .args(["-o", "rss=", "-p", &service.id().to_string()])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            println!(
                "{:<34} {} KiB",
                format!("service memory {when}"),
                text.trim()
            );
        }
    };
    resident("after small calls");

    let mut medium = Samples::default();
    for _ in 0..300 {
        medium.time(|| agent.evaluate_size(256 << 10));
    }
    medium.report("256 KiB result");
    let mut large = Samples::default();
    for _ in 0..30 {
        large.time(|| agent.evaluate_size(8 << 20));
    }
    large.report("8 MiB result");
    resident("after large calls");
    agent.close();
    stop(service);

    if external.is_none() {
        let service = serve(delay);
        workflow(&command, clients, samples / 40, delay);
        stop(service);
        let _ = fs::remove_dir_all(&folder);
    } else {
        workflow(
            &command,
            clients,
            samples / 40,
            option(options, "--delay-us").map_or(0, |_| delay),
        );
    }
}

/// Several clients read pages at once, each in its own tab.
fn workflow(command: &[String], clients: usize, rounds: usize, delay: u64) {
    let barrier = Arc::new(Barrier::new(clients + 1));
    let workers: Vec<_> = (0..clients)
        .map(|_| {
            let (command, barrier) = (command.to_vec(), Arc::clone(&barrier));
            thread::spawn(move || {
                let mut agent = Agent::open(&command);
                agent.send("initialize", json!({}));
                let tab = agent.evaluate("tab");
                barrier.wait();
                let mut samples = Samples::default();
                for _ in 0..rounds {
                    samples.time(|| {
                        agent
                            .call("navigate_to_url", json!({"url": "about:blank"}))
                            .len()
                    });
                    samples.time(|| agent.call("get_page_content", json!({})).len());
                    let seen = samples.time(|| agent.evaluate("tab"));
                    assert_eq!(seen, tab, "a call reached another client's tab");
                    samples.time(|| agent.call("page_info", json!({})).len());
                }
                agent.close();
                samples.0
            })
        })
        .collect();
    barrier.wait();
    let start = Instant::now();
    let mut all = Samples::default();
    let mut slowest = HashMap::new();
    for (index, worker) in workers.into_iter().enumerate() {
        let samples = worker.join().unwrap();
        slowest.insert(index, samples.iter().sum::<Duration>());
        all.0.extend(samples);
    }
    let elapsed = start.elapsed().as_secs_f64();
    all.report(&format!("{clients} clients, {delay} us per command"));
    println!(
        "{:<34} {:.0} calls/s",
        "  throughput",
        all.0.len() as f64 / elapsed
    );
    let (low, high) = (
        slowest.values().min().unwrap(),
        slowest.values().max().unwrap(),
    );
    println!(
        "{:<34} {:.2}",
        "  slowest / fastest client",
        high.as_secs_f64() / low.as_secs_f64()
    );
}

impl Agent {
    fn evaluate_size(&mut self, bytes: usize) {
        let line = self.call(
            "evaluate_javascript",
            json!({"expression": format!("bytes:{bytes}")}),
        );
        assert!(line.len() > bytes);
    }
}
