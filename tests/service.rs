//! Behavior of the whole service against the synthetic driver in `examples/harness.rs`.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[path = "../examples/harness.rs"]
mod synthetic;

macro_rules! tests {
    ($($name:ident,)*) => { &[$((stringify!($name), $name as fn())),*] };
}

const TESTS: &[(&str, fn())] = tests![
    protocol_answers_without_a_browser_and_keeps_client_ids,
    concurrent_clients_stay_in_their_own_tabs,
    closed_and_chosen_tabs_never_fall_through_to_another_tab,
    large_results_arrive_whole,
    a_lost_session_reports_once_and_never_replays,
    a_frozen_page_blocks_only_its_own_tab,
    waiting_calls_of_departed_or_canceling_clients_do_not_run,
    unused_tabs_close_and_used_ones_stay,
    known_failures_of_safari_do_not_reach_the_client,
    only_the_owned_browser_closes_on_shutdown_and_after_a_crash,
    a_blocked_session_fails_after_one_retry_and_recovers_later,
    a_second_service_leaves_the_first_alone,
    the_stdio_client_delivers_answers_after_end_of_input,
    a_closed_dialog_frees_the_call_that_it_blocked,
    a_safari_that_does_not_answer_is_replaced,
    pipelined_calls_stop_with_a_cancellation_or_a_disconnect,
    a_connected_client_does_not_keep_a_large_request,
    queued_calls_do_not_run_during_shutdown,
    a_client_that_arrives_during_shutdown_gets_the_next_service,
    an_unused_session_leaves_no_data,
    a_profile_keeps_its_data_across_sessions_and_services,
    a_crashed_service_saves_the_profile_and_cleans_up_later,
    a_profile_keeps_other_clients_out,
    calls_wait_until_safari_is_free,
    data_waits_for_a_client_with_file_access,
    data_goes_after_the_last_client_has_left,
];

/// Runs the tests whose names contain any given word, or acts as a synthetic process.
fn main() {
    let words: Vec<_> = std::env::args().skip(1).collect();
    let role = words.first().map(String::as_str);
    if let Some("driver" | "serve" | "bridge" | "assist" | "--automation" | "--network") = role {
        return synthetic::main();
    }
    let filters: Vec<_> = words.iter().filter(|word| !word.starts_with('-')).collect();
    let chosen = |name: &str| filters.is_empty() || filters.iter().any(|word| name.contains(*word));
    let running: Vec<_> = TESTS
        .iter()
        .filter(|(name, _)| chosen(name))
        .map(|(name, test)| {
            let thread = thread::Builder::new().name(name.to_string());
            (name, thread.spawn(test).unwrap())
        })
        .collect();
    let total = running.len();
    let mut failed = 0;
    for (name, test) in running {
        let passed = test.join().is_ok();
        failed += usize::from(!passed);
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
    }
    println!("\ntest result: {} passed; {failed} failed", total - failed);
    std::process::exit(i32::from(failed > 0));
}

fn harness() -> PathBuf {
    std::env::current_exe().unwrap()
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

struct Service {
    folder: PathBuf,
    child: Child,
}

impl Service {
    fn start(options: &[&str]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = PathBuf::from(format!("/tmp/ssm-test-{}-{next}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let child = Self::spawn(&folder, options);
        Self { folder, child }
    }

    fn spawn(folder: &Path, options: &[&str]) -> Child {
        let log = folder.join("log");
        let child = Command::new(harness())
            .arg("serve")
            .arg(folder)
            .arg("--log")
            .arg(&log)
            .args(["--lifetime", "120"])
            .args(options)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for("the service must listen", || {
            UnixStream::connect(folder.join("mcp.sock")).is_ok()
        });
        child
    }

    fn client(&self) -> Client {
        let stream = UnixStream::connect(self.folder.join("mcp.sock")).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Client {
            reader: BufReader::new(stream),
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.folder.join("log")).unwrap_or_default()
    }

    fn count(&self, line: &str) -> usize {
        self.log().lines().filter(|logged| *logged == line).count()
    }

    fn resident(&self) -> u64 {
        let pid = self.child.id().to_string();
        let output = Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap()
    }

    fn signal(&mut self, number: i32) {
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe { libc::kill(self.child.id() as i32, number) };
        }
        self.child.wait().unwrap();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.signal(libc::SIGTERM);
        let _ = fs::remove_dir_all(&self.folder);
    }
}

struct Client {
    reader: BufReader<UnixStream>,
}

impl Client {
    fn write(&mut self, text: &str) {
        self.reader.get_mut().write_all(text.as_bytes()).unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn start(&mut self, id: u64, name: &str, arguments: Value) {
        let params = json!({"name": name, "arguments": arguments});
        let request = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params});
        self.write(&format!("{request}\n"));
    }

    /// The text of the result, or `Err` for a tool error.
    fn call(&mut self, name: &str, arguments: Value) -> Result<String, String> {
        self.start(7, name, arguments);
        let reply = self.read();
        assert_eq!(reply["id"], 7);
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        match reply["result"]["isError"] == true {
            true => Err(text),
            false => Ok(text),
        }
    }

    fn evaluate(&mut self, expression: &str) -> Result<String, String> {
        self.call("evaluate_javascript", json!({"expression": expression}))
    }
}

fn protocol_answers_without_a_browser_and_keeps_client_ids() {
    let service = Service::start(&[]);
    let mode = |name: &str| {
        let file = fs::metadata(service.folder.join(name)).unwrap();
        file.permissions().mode() & 0o777
    };
    assert_eq!((mode(""), mode("mcp.sock")), (0o700, 0o600));

    let mut client = service.client();
    client.write("{\"jsonrpc\":\"2.0\",\"id\":\"a\\\"b\",\"method\":\"ping\"}\n");
    assert_eq!(
        client.read(),
        json!({"jsonrpc": "2.0", "id": "a\"b", "result": {}})
    );
    client.write("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n");
    let greeting = client.read();
    assert_eq!(greeting["result"]["protocolVersion"], "2025-06-18");
    assert!(greeting["result"]["instructions"].is_string());
    assert_eq!(service.log(), "", "neither message needs the driver");

    client.write("not json\n\n{\"method\":\"notifications/initialized\"}\n{\"id\":2,\"method\":\"nope\"}\n{\"id\":3,\"method\":\"tools/list\"}\n");
    assert_eq!(client.read()["error"]["code"], -32700);
    assert_eq!(client.read()["error"]["code"], -32601);
    assert_eq!(
        client.read()["result"]["tools"].as_array().unwrap().len(),
        18
    );
    client.write("{\"id\":4,\"method\":\"safari-shared/status\"}\n");
    assert_eq!(
        client.read()["result"]["content"][0]["text"],
        "No Safari session is open."
    );
    assert_eq!(
        service.log(),
        "start\n",
        "listing tools must not open a session"
    );
}

fn concurrent_clients_stay_in_their_own_tabs() {
    let service = Service::start(&[]);
    let tabs: Vec<_> = thread::scope(|scope| {
        let workers: Vec<_> = (0..6)
            .map(|_| {
                scope.spawn(|| {
                    let mut client = service.client();
                    let tab = client.evaluate("tab").unwrap();
                    for _ in 0..50 {
                        assert_eq!(client.evaluate("tab").unwrap(), tab);
                    }
                    tab
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    let mut unique = tabs.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), tabs.len());
    assert_eq!(service.count("start"), 1, "one driver serves everyone");
}

fn closed_and_chosen_tabs_never_fall_through_to_another_tab() {
    let service = Service::start(&[]);
    let (mut first, mut second) = (service.client(), service.client());
    let tab = first.evaluate("tab").unwrap();
    let other = second.evaluate("tab").unwrap();
    second.call("close_tab", json!({"handle": tab})).unwrap();
    assert!(
        first
            .evaluate("probe")
            .unwrap_err()
            .contains("Your tab was closed")
    );
    assert_eq!(service.count("evaluate_javascript probe"), 0);
    assert_ne!(first.evaluate("tab").unwrap(), other);

    let missing = "page-FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF";
    assert!(
        first
            .call("navigate_to_url", json!({"url": "x", "tab_uuid": missing}))
            .is_err()
    );
    assert_eq!(service.count("navigate_to_url "), 0);
    let bare = other.strip_prefix("page-").unwrap();
    let reached = first.call("navigate_to_url", json!({"url": "x", "tab_uuid": bare}));
    assert_eq!(reached.unwrap(), other);

    let url = "https://example.com/01234567-89ab-cdef-0123-456789abcdef";
    let created = first.call("create_tab", json!({"url": url})).unwrap();
    assert!(created.contains(&first.evaluate("tab").unwrap()));
}

fn large_results_arrive_whole() {
    let service = Service::start(&[]);
    let mut client = service.client();
    assert_eq!(client.evaluate("bytes:12000000").unwrap().len(), 12_000_000);
    let long = "y".repeat(2_000_000);
    assert!(
        client
            .call("evaluate_javascript", json!({"expression": long}))
            .is_ok()
    );

    for _ in 0..8 {
        client.evaluate("bytes:8000000").unwrap();
    }
    let resident = service.resident();
    assert!(resident < 40_000, "{resident} KiB stay after large results");
}

fn a_lost_session_reports_once_and_never_replays() {
    let service = Service::start(&[]);
    let (mut first, mut second) = (service.client(), service.client());
    first.evaluate("tab").unwrap();
    second.evaluate("tab").unwrap();

    assert!(
        first
            .evaluate("crash")
            .unwrap_err()
            .contains("may have run")
    );
    assert!(first.evaluate("tab").is_ok());
    assert!(
        second
            .evaluate("probe")
            .unwrap_err()
            .contains("Safari restarted")
    );
    assert!(second.evaluate("tab").is_ok());

    assert!(
        first
            .evaluate("ended")
            .unwrap_err()
            .contains("Safari restarted")
    );
    assert!(first.evaluate("tab").is_ok());
    assert_eq!(service.count("evaluate_javascript crash"), 1);
    assert_eq!(service.count("evaluate_javascript ended"), 1);
    assert_eq!(service.count("evaluate_javascript probe"), 0);
    assert_eq!(service.count("start"), 3);
}

fn waiting_calls_of_departed_or_canceling_clients_do_not_run() {
    let service = Service::start(&[]);
    let (mut busy, mut gone, mut canceling) =
        (service.client(), service.client(), service.client());
    busy.evaluate("tab").unwrap();
    busy.start(1, "evaluate_javascript", json!({"expression": "sleep:500"}));
    wait_for("the slow call must start", || {
        service.count("evaluate_javascript sleep:500") == 1
    });
    gone.start(1, "evaluate_javascript", json!({"expression": "departed"}));
    canceling.start(5, "evaluate_javascript", json!({"expression": "canceled"}));
    thread::sleep(Duration::from_millis(100));
    drop(gone);
    canceling.write("{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":5}}\n");
    canceling.write("{\"id\":6,\"method\":\"ping\"}\n");
    assert_eq!(canceling.read()["id"], 6);
    assert!(canceling.evaluate("tab").is_ok());
    assert_eq!(service.count("evaluate_javascript departed"), 0);
    assert_eq!(service.count("evaluate_javascript canceled"), 0);
}

fn unused_tabs_close_and_used_ones_stay() {
    let service = Service::start(&["--stale-ms", "400", "--sweep-ms", "50"]);
    let (mut gone, mut idle, mut here) = (service.client(), service.client(), service.client());
    gone.evaluate("tab").unwrap();
    let forgotten = idle.evaluate("tab").unwrap();
    let kept = here.evaluate("tab").unwrap();
    drop(gone);
    for _ in 0..12 {
        thread::sleep(Duration::from_millis(50));
        assert_eq!(here.evaluate("tab").unwrap(), kept);
    }
    assert_eq!(service.count("close_tab "), 2);
    assert!(idle.evaluate("probe").unwrap_err().contains("without use"));
    assert_eq!(service.count("evaluate_javascript probe"), 0);
    assert_ne!(idle.evaluate("tab").unwrap(), forgotten);
}

/// Copies of the harness that look like automation browsers with the same executable name.
///
/// The name contains the process ID, so simultaneous test runs never see each other's browsers.
struct Browser(PathBuf, String);

impl Browser {
    fn install(folder: &str, name: &str) -> Self {
        let root = PathBuf::from(format!("/tmp/ssm-app-{}/{folder}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let browser = Self(root, format!("{}-{name}", std::process::id()));
        fs::copy(harness(), browser.program()).unwrap();
        fs::copy(harness(), format!("{}-net", browser.program())).unwrap();
        browser
    }

    fn program(&self) -> String {
        self.0.join(&self.1).to_string_lossy().into_owned()
    }

    fn processes(&self) -> Vec<i32> {
        let output = Command::new("/bin/ps")
            .args(["-xww", "-o", "pid=,command="])
            .output()
            .unwrap();
        let expected = format!("{} --automation", self.program());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim_start().split_once(' '))
            .filter(|(_, command)| *command == expected)
            .map(|(pid, _)| pid.parse().unwrap())
            .collect()
    }

    fn running(&self) -> usize {
        self.processes().len()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        for pid in self.processes() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir(self.0.parent().unwrap());
    }
}

fn only_the_owned_browser_closes_on_shutdown_and_after_a_crash() {
    let (own, foreign) = (
        Browser::install("own", "FakeBrowser"),
        Browser::install("foreign", "FakeBrowser"),
    );

    let mut service = Service::start(&["--browser", &own.program()]);
    service.client().evaluate("tab").unwrap();
    assert_eq!(own.running(), 1);
    let mut bystander = Command::new(foreign.program())
        .arg("--automation")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the other browser must run", || foreign.running() == 1);
    service.signal(libc::SIGKILL);
    assert_eq!(own.running(), 1, "a killed service leaves its browser");
    service.child = Service::spawn(&service.folder, &["--browser", &own.program()]);
    assert_eq!(own.running(), 0, "the next service removes it");

    assert_eq!(foreign.running(), 1);
    bystander.kill().unwrap();
    bystander.wait().unwrap();

    service.client().evaluate("tab").unwrap();
    let mut waiting = service.client();
    waiting.start(
        1,
        "evaluate_javascript",
        json!({"expression": "sleep:60000"}),
    );
    wait_for("the long call must start", || {
        service.count("evaluate_javascript sleep:60000") == 1
    });
    let start = Instant::now();
    service.signal(libc::SIGTERM);
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "a running call must not delay shutdown"
    );
    assert_eq!(own.running(), 0);
    assert!(!service.folder.join("mcp.sock").exists());
}

fn a_blocked_session_fails_after_one_retry_and_recovers_later() {
    let flag = PathBuf::from(format!("/tmp/ssm-refuse-{}", std::process::id()));
    fs::write(&flag, "").unwrap();
    let service = Service::start(&["--refuse", flag.to_str().unwrap()]);
    let mut client = service.client();
    let error = client.evaluate("tab").unwrap_err();
    assert!(error.contains("one automation session"));
    assert_eq!(service.count("start"), 2);
    fs::remove_file(&flag).unwrap();
    assert!(client.evaluate("tab").is_ok());
}

fn a_second_service_leaves_the_first_alone() {
    let service = Service::start(&[]);
    let mut client = service.client();
    let tab = client.evaluate("tab").unwrap();
    let second = Command::new(harness())
        .arg("serve")
        .arg(&service.folder)
        .output()
        .unwrap();
    assert!(!second.status.success());
    assert_eq!(
        service
            .client()
            .call("list_tabs", json!({}))
            .unwrap()
            .matches(&tab)
            .count(),
        1
    );
    assert_eq!(client.evaluate("tab").unwrap(), tab);
}

fn the_stdio_client_delivers_answers_after_end_of_input() {
    let service = Service::start(&[]);
    let mut bridge = Command::new(harness())
        .arg("bridge")
        .arg(&service.folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = bridge.stdin.take().unwrap();
    let call = json!({"id": 1, "method": "tools/call", "params": {"name": "evaluate_javascript", "arguments": {"expression": "sleep:200"}}});
    write!(input, "{call}\n{{\"id\":2,\"method\":\"ping\"}}\n").unwrap();
    drop(input);
    let output = bridge.wait_with_output().unwrap();
    assert!(output.status.success());
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!((&lines[0]["id"], &lines[1]["id"]), (&json!(1), &json!(2)));
}

fn a_closed_dialog_frees_the_call_that_it_blocked() {
    let service = Service::start(&["--timeout-ms", "300"]);
    let (mut blocked, mut other) = (service.client(), service.client());
    let tab = blocked.evaluate("tab").unwrap();
    other.evaluate("tab").unwrap();
    assert!(blocked.evaluate("hold").is_err());
    let dismissed = blocked.call("browser_dialogs", json!({"action": "dismiss"}));
    assert_eq!(dismissed.unwrap(), "Dismissed");
    assert!(other.evaluate("tab").is_ok());
    assert_eq!(blocked.evaluate("tab").unwrap(), tab);
    assert_eq!(service.count("start"), 1);
}

fn evaluate_line(id: u64, expression: &str) -> String {
    let params = json!({"name": "evaluate_javascript", "arguments": {"expression": expression}});
    format!(
        "{}\n",
        json!({"id": id, "method": "tools/call", "params": params})
    )
}

fn pipelined_calls_stop_with_a_cancellation_or_a_disconnect() {
    let service = Service::start(&[]);
    let (mut client, mut gone) = (service.client(), service.client());
    client.evaluate("tab").unwrap();
    let cancel = "{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":2}}\n";
    let pipeline = [
        evaluate_line(1, "sleep:400"),
        evaluate_line(2, "canceled"),
        evaluate_line(3, "kept"),
        cancel.into(),
    ];
    client.write(&pipeline.concat());
    wait_for("the slow call must start", || {
        service.count("evaluate_javascript sleep:400") == 1
    });
    gone.write(&(evaluate_line(1, "departed") + &evaluate_line(2, "departed")));
    thread::sleep(Duration::from_millis(100));
    drop(gone);
    assert_eq!(
        (client.read()["id"].clone(), client.read()["id"].clone()),
        (json!(1), json!(3))
    );
    assert!(client.evaluate("tab").is_ok());
    assert_eq!(service.count("evaluate_javascript kept"), 1);
    assert_eq!(service.count("evaluate_javascript canceled"), 0);
    assert_eq!(service.count("evaluate_javascript departed"), 0);
}

fn a_connected_client_does_not_keep_a_large_request() {
    let service = Service::start(&[]);
    let mut client = service.client();
    client.evaluate("tab").unwrap();
    let before = service.resident();
    client.evaluate(&"y".repeat(20_000_000)).unwrap();
    client.evaluate("tab").unwrap();
    let grown = service.resident().saturating_sub(before);
    assert!(grown < 8_000, "{grown} KiB stay after a large request");
}

fn queued_calls_do_not_run_during_shutdown() {
    let mut service = Service::start(&[]);
    let mut busy = service.client();
    busy.evaluate("tab").unwrap();
    busy.start(
        1,
        "evaluate_javascript",
        json!({"expression": "sleep:5000"}),
    );
    wait_for("the slow call must start", || {
        service.count("evaluate_javascript sleep:5000") == 1
    });
    let mut queued: Vec<_> = (0..8).map(|_| service.client()).collect();
    for client in &mut queued {
        client.start(1, "evaluate_javascript", json!({"expression": "queued"}));
    }
    thread::sleep(Duration::from_millis(100));
    let commands = service.log().lines().count();
    service.signal(libc::SIGTERM);
    assert!(busy.read()["result"]["isError"] == true);
    let log = service.log();
    let later: Vec<_> = log
        .lines()
        .skip(commands)
        .filter(|line| *line != "stop")
        .collect();
    assert!(later.is_empty(), "{later:?}");
}

/// Stops the service that the start command launched, also when the test fails.
struct NextService(PathBuf);

impl Drop for NextService {
    fn drop(&mut self) {
        let Some(pid) = fs::read_to_string(self.0.join("next"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        else {
            return;
        };
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The start command ignores requests while the old service runs, like launchd.
fn a_client_that_arrives_during_shutdown_gets_the_next_service() {
    let browser = Browser::install("slow", "SlowBrowser");
    let mut service = Service::start(&["--browser", &browser.program()]);
    service.client().evaluate("tab").unwrap();
    wait_for("the browser must be ready", || {
        PathBuf::from(browser.program())
            .with_extension("ready")
            .exists()
    });
    let (folder, old) = (service.folder.display().to_string(), service.child.id());
    let next = NextService(service.folder.clone());
    let starter = service.folder.join("start");
    let script = format!(
        "#!/bin/sh\necho >> {folder}/requests\nkill -0 {old} 2>/dev/null && exit 0\n[ -e {folder}/next ] && exit 0\n{} serve {folder} --lifetime 120 </dev/null >/dev/null 2>&1 &\necho $! > {folder}/next\n",
        harness().display()
    );
    fs::write(&starter, script).unwrap();
    fs::set_permissions(&starter, fs::Permissions::from_mode(0o700)).unwrap();

    unsafe { libc::kill(old as i32, libc::SIGTERM) };
    let start = Instant::now();
    wait_for("the socket must close", || {
        !service.folder.join("mcp.sock").exists()
    });
    assert!(
        start.elapsed() < Duration::from_millis(700),
        "clients must not queue at a stopping service"
    );
    let mut bridge = Command::new(harness())
        .args(["bridge", &folder, "--start"])
        .arg(&starter)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    bridge
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"id\":1,\"method\":\"ping\"}\n")
        .unwrap();
    service.child.wait().unwrap();
    let output = bridge.wait_with_output().unwrap();
    drop(next);
    assert_eq!(browser.running(), 0);
    assert!(output.status.success());
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["id"], 1);
    let requests = fs::read_to_string(service.folder.join("requests")).unwrap();
    assert!(requests.lines().count() > 1);
}

/// A service with session folders, and a stdio client that does its file work.
struct Room {
    helper: Option<Child>,
    service: Service,
    browser: Browser,
    container: PathBuf,
}

impl Room {
    fn open(name: &str, options: &[&str]) -> Self {
        let browser = Browser::install(name, &format!("{name}-FakeBrowser"));
        let container = browser.0.join("SafariAutomation");
        fs::create_dir_all(container.join("11111111-1111-1111-1111-111111111111")).unwrap();
        let service = Service::start(&Self::options(&browser, &container, options));
        let mut room = Self {
            helper: None,
            service,
            browser,
            container,
        };
        room.connect_helper();
        room
    }

    fn options<'a>(browser: &Browser, container: &Path, more: &[&'a str]) -> Vec<&'a str> {
        let program = Box::leak(browser.program().into_boxed_str());
        let container = Box::leak(container.display().to_string().into_boxed_str());
        [&["--browser", &*program, "--container", &*container], more].concat()
    }

    fn connect_helper(&mut self) {
        let helper = Command::new(harness())
            .arg("bridge")
            .arg(&self.service.folder)
            .arg("--container")
            .arg(&self.container)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        self.helper = Some(helper.unwrap());
    }

    fn drop_helper(&mut self) {
        if let Some(mut helper) = self.helper.take() {
            let _ = helper.kill();
            let _ = helper.wait();
        }
    }

    fn assistants(&self) -> Vec<i32> {
        let output = Command::new("/bin/ps")
            .args(["-xww", "-o", "pid=,command="])
            .output();
        let role = format!(" assist {} ", self.service.folder.display());
        String::from_utf8_lossy(&output.unwrap().stdout)
            .lines()
            .filter(|line| line.contains(&role))
            .map(|line| {
                line.trim_start()
                    .split(' ')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect()
    }

    fn stop_assistant(&self) {
        wait_for("the assistant must start", || !self.assistants().is_empty());
        for pid in self.assistants() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        wait_for("the assistant must stop", || self.assistants().is_empty());
    }

    fn restart(&mut self, signal: i32) {
        self.service.signal(signal);
        self.drop_helper();
        let options = Self::options(&self.browser, &self.container, &[]);
        self.service.child = Service::spawn(&self.service.folder, &options);
    }

    /// Folders of sessions, without the one that another driver left before the test.
    fn folders(&self) -> usize {
        fs::read_dir(&self.container).unwrap().count() - 1
    }

    fn assert_clean(&self) {
        wait_for("the session folders must go", || self.folders() == 0);
        assert!(
            self.container
                .join("11111111-1111-1111-1111-111111111111")
                .exists()
        );
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.drop_helper();
    }
}

fn an_unused_session_leaves_no_data() {
    let room = Room::open("idle", &["--idle-ms", "400", "--sweep-ms", "50"]);
    let mut client = room.service.client();
    let tab = client.evaluate("tab").unwrap();
    client.evaluate("jar:secret").unwrap();
    thread::sleep(Duration::from_millis(700));
    assert_eq!(
        (room.folders(), room.browser.running()),
        (1, 1),
        "an open tab keeps the session"
    );
    client.call("close_tab", json!({"handle": tab})).unwrap();
    room.assert_clean();
    assert_eq!(room.browser.running(), 0);
    client.evaluate("tab").unwrap();
    assert_eq!(
        client.evaluate("jar").unwrap(),
        "",
        "a new session starts empty"
    );
}

fn a_profile_keeps_its_data_across_sessions_and_services() {
    let mut room = Room::open("keep", &[]);
    let mut client = room.service.client();
    let create = json!({"name": "daily", "reason": "daily check of a test page"});
    assert!(
        client
            .call("create_profile", json!({"name": "daily"}))
            .is_err()
    );
    assert!(
        client
            .call(
                "create_profile",
                json!({"name": "../x", "reason": "daily check of x"})
            )
            .is_err()
    );
    client.call("create_profile", create.clone()).unwrap();
    client.evaluate("jar:first").unwrap();
    client.call("close_profile", json!({})).unwrap();
    room.assert_clean();
    client.evaluate("tab").unwrap();
    assert_eq!(
        client.evaluate("jar").unwrap(),
        "",
        "normal sessions never see a profile"
    );
    assert!(
        client
            .call("create_profile", create)
            .unwrap_err()
            .contains("already exists")
    );

    client
        .call("open_profile", json!({"name": "daily"}))
        .unwrap();
    assert_eq!(client.evaluate("jar").unwrap(), "first");
    client.evaluate("jar:second").unwrap();
    room.restart(libc::SIGTERM);
    room.connect_helper();
    room.assert_clean();
    let mut client = room.service.client();
    client
        .call("open_profile", json!({"name": "daily"}))
        .unwrap();
    assert_eq!(
        client.evaluate("jar").unwrap(),
        "second",
        "a clean stop saves the profile"
    );
    assert!(
        client
            .call("delete_profile", json!({"name": "daily"}))
            .is_err()
    );
    client.call("close_profile", json!({})).unwrap();

    let saved = room.service.folder.join("profiles/daily/data");
    assert!(saved.join("Cookies/jar").exists() && !saved.join("NetworkCache").exists());
    let list = client.call("list_profiles", json!({})).unwrap();
    assert!(list.contains("daily check of a test page") && list.contains("last_used"));
    client
        .call("delete_profile", json!({"name": "daily"}))
        .unwrap();
    assert_eq!(
        client.call("profiles", json!({"action": "list"})).unwrap(),
        "[]"
    );
    assert!(
        client
            .call("open_profile", json!({"name": "daily"}))
            .is_err()
    );
    room.assert_clean();
}

fn a_crashed_service_saves_the_profile_and_cleans_up_later() {
    let mut room = Room::open("crash", &[]);
    let mut client = room.service.client();
    client
        .call(
            "create_profile",
            json!({"name": "daily", "reason": "daily check of a page"}),
        )
        .unwrap();
    client.evaluate("jar:kept").unwrap();
    room.restart(libc::SIGKILL);
    room.connect_helper();
    room.assert_clean();
    let mut client = room.service.client();
    client
        .call("open_profile", json!({"name": "daily"}))
        .unwrap();
    assert_eq!(client.evaluate("jar").unwrap(), "kept");
    client.call("close_profile", json!({})).unwrap();

    client.evaluate("jar:secret").unwrap();
    room.restart(libc::SIGKILL);
    room.connect_helper();
    room.assert_clean();
}

fn a_profile_keeps_other_clients_out() {
    let room = Room::open("share", &["--profile-ms", "600", "--sweep-ms", "50"]);
    let (mut daily, mut other) = (room.service.client(), room.service.client());
    let tab = other.evaluate("tab").unwrap();
    let create = json!({"name": "daily", "reason": "daily check of a page"});
    let refused = daily.call("create_profile", create.clone()).unwrap_err();
    assert!(refused.contains("other agents have tabs open"));
    assert_eq!(daily.call("list_profiles", json!({})).unwrap(), "[]");
    other.call("close_tab", json!({"handle": tab})).unwrap();
    daily.call("create_profile", create).unwrap();
    daily.evaluate("jar:mine").unwrap();
    assert!(
        other
            .evaluate("probe")
            .unwrap_err()
            .contains("another agent has the profile")
    );
    assert!(other.call("close_profile", json!({})).is_err());
    assert_eq!(room.service.count("evaluate_javascript probe"), 0);
    room.assert_clean();
    assert!(daily.evaluate("probe").unwrap_err().contains("is closed"));
    other.evaluate("tab").unwrap();
    assert_eq!(other.evaluate("jar").unwrap(), "");
}

fn data_waits_for_a_client_with_file_access() {
    let mut room = Room::open("wait", &["--idle-ms", "300", "--sweep-ms", "50"]);
    let mut client = room.service.client();
    let tab = client.evaluate("tab").unwrap();
    room.drop_helper();
    room.stop_assistant();
    client.call("close_tab", json!({"handle": tab})).unwrap();
    wait_for("the session must end", || room.browser.running() == 0);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(room.folders(), 1);
    let create = json!({"name": "daily", "reason": "daily check of a page"});
    assert!(
        client
            .call("create_profile", create)
            .unwrap_err()
            .contains("Full Disk Access")
    );
    room.connect_helper();
    room.assert_clean();
}

fn data_goes_after_the_last_client_has_left() {
    let mut room = Room::open(
        "left",
        &["--stale-ms", "100", "--idle-ms", "400", "--sweep-ms", "50"],
    );
    let mut client = room.service.client();
    client.evaluate("jar:secret").unwrap();
    wait_for("the assistant must start", || room.assistants().len() == 1);
    drop(client);
    room.drop_helper();
    room.assert_clean();
    assert_eq!(room.browser.running(), 0);
    wait_for("the assistant must exit", || room.assistants().is_empty());
}

fn known_failures_of_safari_do_not_reach_the_client() {
    let service = Service::start(&[]);
    let mut client = service.client();
    client
        .call("get_page_content", json!({"format": "markdown"}))
        .unwrap();
    let page = client.call("navigate_to_url", json!({"url": "https://slow.example"}));
    let page = page.unwrap();
    assert!(
        page.contains("root and the text") && page.contains("markdown"),
        "{page}"
    );
    assert_eq!(
        service.count("navigate_to_url "),
        1,
        "a navigation is never repeated"
    );
    assert!(
        client
            .call("screenshot", json!({"savePath": "/no/access.png"}))
            .is_ok()
    );
    assert!(client.call("profiles", json!({"action": "nope"})).is_err());
}

fn a_frozen_page_blocks_only_its_own_tab() {
    let service = Service::start(&["--timeout-ms", "200", "--read-ms", "200"]);
    let (mut frozen, mut other) = (service.client(), service.client());
    let tab = frozen.evaluate("tab").unwrap();
    let error = frozen.evaluate("hold").unwrap_err();
    assert!(
        error.contains("may have run") && error.contains(&tab),
        "{error}"
    );
    assert!(other.evaluate("tab").is_ok());
    assert!(
        frozen
            .evaluate("early")
            .unwrap_err()
            .contains("did not run")
    );
    assert_eq!(service.count("evaluate_javascript early"), 0);
    frozen.call("create_tab", json!({})).unwrap();
    assert_ne!(frozen.evaluate("tab").unwrap(), tab);
    frozen.call("close_tab", json!({"handle": tab})).unwrap();
    assert_eq!(service.count("start"), 1);
}

fn a_safari_that_does_not_answer_is_replaced() {
    let service = Service::start(&["--timeout-ms", "200", "--read-ms", "200"]);
    let (mut client, mut other) = (service.client(), service.client());
    client.evaluate("tab").unwrap();
    assert!(client.evaluate("wedge").is_err());
    assert!(
        other
            .evaluate("tab")
            .unwrap_err()
            .contains("Safari restarted")
    );
    assert!(other.evaluate("tab").is_ok());
    assert!(
        client
            .evaluate("tab")
            .unwrap_err()
            .contains("Safari restarted")
    );
    assert!(client.evaluate("tab").is_ok());
    assert_eq!(service.count("start"), 2);
}

fn calls_wait_until_safari_is_free() {
    let room = Room::open("queue", &["--wait-ms", "8000"]);
    let (mut daily, mut other) = (room.service.client(), room.service.client());
    other.evaluate("tab").unwrap();
    let create = json!({"action": "create", "name": "daily", "reason": "daily check of a page"});
    daily.start(7, "profiles", create);
    thread::sleep(Duration::from_millis(400));
    other.call("close_tab", json!({})).unwrap();
    assert!(daily.read()["result"]["isError"] != true);
    other.start(7, "evaluate_javascript", json!({"expression": "after"}));
    thread::sleep(Duration::from_millis(400));
    assert_eq!(room.service.count("evaluate_javascript after"), 0);
    daily.call("profiles", json!({"action": "close"})).unwrap();
    assert!(other.read()["result"]["isError"] != true);
    assert_eq!(room.service.count("evaluate_javascript after"), 1);
}
