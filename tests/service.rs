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

fn harness() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    test.ancestors().nth(2).unwrap().join("examples/harness")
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

    fn signal(&mut self, number: i32) {
        unsafe { libc::kill(self.child.id() as i32, number) };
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

#[test]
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
        17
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

#[test]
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

#[test]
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

#[test]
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
    let pid = service.child.id().to_string();
    let output = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .unwrap();
    let resident: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap();
    assert!(resident < 40_000, "{resident} KiB stay after large results");
}

#[test]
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

#[test]
fn a_timed_out_call_blocks_other_page_work_until_it_ends() {
    let service = Service::start(&["--timeout-ms", "300"]);
    let (mut slow, mut other) = (service.client(), service.client());
    let tab = slow.evaluate("tab").unwrap();
    other.evaluate("tab").unwrap();
    assert!(
        slow.evaluate("sleep:900")
            .unwrap_err()
            .contains("did not answer")
    );
    assert!(other.evaluate("early").unwrap_err().contains("did not run"));
    thread::sleep(Duration::from_millis(800));
    assert_eq!(
        slow.evaluate("tab").unwrap(),
        tab,
        "the late answer belongs to the old call"
    );
    assert_eq!(service.count("evaluate_javascript early"), 0);
    assert_eq!(service.count("start"), 1);
}

#[test]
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

#[test]
fn old_tabs_of_departed_clients_close_and_others_stay() {
    let service = Service::start(&["--stale-ms", "200", "--sweep-ms", "50"]);
    let (mut gone, mut here) = (service.client(), service.client());
    let old = gone.evaluate("tab").unwrap();
    let kept = here.evaluate("tab").unwrap();
    let shared = here.call("create_tab", json!({})).unwrap();
    gone.call("switch_tab", json!({"handle": kept})).unwrap();
    drop(gone);
    wait_for("the old tab must close", || {
        service.count("close_tab ") == 1
    });
    thread::sleep(Duration::from_millis(400));
    let open = here.call("list_tabs", json!({})).unwrap();
    assert!(!open.contains(&old) && open.contains(&kept));
    assert!(shared.contains(&here.evaluate("tab").unwrap()));
    assert_eq!(service.count("close_tab "), 1);
}

/// Copies of the harness that look like automation browsers with the same executable name.
struct Browser(PathBuf);

impl Browser {
    fn install(folder: &str) -> Self {
        let root = PathBuf::from(format!("/tmp/ssm-app-{}/{folder}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let browser = Self(root);
        fs::copy(harness(), browser.program()).unwrap();
        browser
    }

    fn program(&self) -> String {
        self.0.join("FakeBrowser").to_string_lossy().into_owned()
    }

    fn running(&self) -> usize {
        let output = Command::new("/bin/ps")
            .args(["-xww", "-o", "command="])
            .output()
            .unwrap();
        let expected = format!("{} --automation", self.program());
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.lines().filter(|line| *line == expected).count()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir(self.0.parent().unwrap());
    }
}

#[test]
fn only_the_owned_browser_closes_on_shutdown_and_after_a_crash() {
    let (own, foreign) = (Browser::install("own"), Browser::install("foreign"));

    let mut service = Service::start(&["--browser", &own.program()]);
    service.client().evaluate("tab").unwrap();
    assert_eq!(own.running(), 1);
    let mut bystander = Command::new(foreign.program())
        .arg("--automation")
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

#[test]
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

#[test]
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

#[test]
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

#[test]
fn a_closed_dialog_frees_the_call_that_it_blocked() {
    let service = Service::start(&["--timeout-ms", "300"]);
    let (mut blocked, mut other) = (service.client(), service.client());
    let tab = blocked.evaluate("tab").unwrap();
    other.evaluate("tab").unwrap();
    assert!(blocked.evaluate("hold").is_err());
    let foreign = other.call("browser_dialogs", json!({"action": "dismiss"}));
    assert!(foreign.unwrap_err().contains("did not run"));
    let dismissed = blocked.call("browser_dialogs", json!({"action": "dismiss"}));
    assert_eq!(dismissed.unwrap(), "Dismissed");
    assert!(other.evaluate("tab").is_ok());
    assert_eq!(blocked.evaluate("tab").unwrap(), tab);
    assert_eq!(service.count("start"), 1);
}

#[test]
fn repeated_timeouts_do_not_postpone_recovery() {
    let service = Service::start(&["--timeout-ms", "150", "--stuck-ms", "500"]);
    let mut client = service.client();
    client.evaluate("tab").unwrap();
    assert!(client.evaluate("hold").is_err());
    let recovered = (0..8).any(|_| {
        let error = client.call("browser_dialogs", json!({"action": "hold"}));
        error.unwrap_err().contains("Safari restarted")
    });
    assert!(recovered);
    assert!(client.evaluate("tab").is_ok());
    assert_eq!(service.count("start"), 2);
}
