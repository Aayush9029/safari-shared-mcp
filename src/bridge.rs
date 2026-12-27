use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    process::{self, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{Config, service::STATUS, wire};

const START_LIMIT: Duration = Duration::from_secs(15);

fn connect(config: &Config) -> Result<UnixStream, String> {
    let path = config.socket();
    if let Ok(stream) = UnixStream::connect(&path) {
        return Ok(stream);
    }
    if let Some(label) = &config.label {
        let service = format!("gui/{}/{label}", unsafe { libc::getuid() });
        let started = Command::new("/bin/launchctl")
            .args(["kickstart", &service])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !started.is_ok_and(|status| status.success()) {
            return Err("The shared Safari service is not installed or did not start. Run `safari-shared-mcp install`.".into());
        }
    }
    let deadline = Instant::now() + START_LIMIT;
    let mut pause = Duration::from_millis(2);
    loop {
        match UnixStream::connect(&path) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() > deadline => {
                return Err(format!(
                    "The shared Safari service does not answer: {error}"
                ));
            }
            Err(_) => thread::sleep(pause),
        }
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

fn copy(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 256 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => to.write_all(&buffer[..count])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Connects standard input and output to the service. After end of input, pending answers still arrive.
pub fn run(config: &Config) -> Result<(), String> {
    let stream = connect(config)?;
    wire::widen(stream.as_fd());
    // Plain descriptors, because the standard library's locked streams add a line buffer.
    let (Ok(input), Ok(output)) = (
        io::stdin().as_fd().try_clone_to_owned(),
        io::stdout().as_fd().try_clone_to_owned(),
    ) else {
        return Err("Standard input or output is closed.".into());
    };
    let requests = stream.try_clone().map_err(|error| error.to_string())?;
    let finished = Arc::new(AtomicBool::new(false));
    let input_finished = Arc::clone(&finished);
    thread::spawn(move || {
        let _ = copy(std::fs::File::from(input), &requests);
        input_finished.store(true, Ordering::Release);
        let _ = requests.shutdown(std::net::Shutdown::Write);
        // Nobody reads the answers once the client has left, so waiting calls must not run.
        while !wire::hung_up(io::stdout().as_fd()) {
            thread::sleep(Duration::from_millis(250));
        }
        process::exit(0);
    });
    let copied = copy(&stream, std::fs::File::from(output));
    match copied {
        Ok(()) if !finished.load(Ordering::Acquire) => {
            Err("The shared Safari service stopped.".into())
        }
        _ => Ok(()),
    }
}

/// Describes the session. Starts neither the service nor a browser. Page titles and addresses are
/// private, so they appear only with `tabs`.
pub fn status(config: &Config, tabs: bool) -> Result<String, String> {
    let Ok(mut stream) = UnixStream::connect(config.socket()) else {
        return Ok("Service: stopped (starts with the first client)".into());
    };
    let request = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"{STATUS}\"}}\n");
    let mut line = String::new();
    stream
        .write_all(request.as_bytes())
        .and_then(|()| BufReader::new(stream).read_line(&mut line))
        .map_err(|error| error.to_string())?;
    let reply: serde_json::Value = serde_json::from_str(&line)
        .map_err(|_| "The service stopped before it answered.".to_string())?;
    if let Some(error) = reply["error"]["message"].as_str() {
        return Err(error.into());
    }
    let parts = reply["result"]["content"].as_array().into_iter().flatten();
    let text: Vec<_> = parts.filter_map(|part| part["text"].as_str()).collect();
    match reply["result"]["isError"].as_bool() {
        Some(true) => Err(text.join("\n")),
        _ => Ok(describe(&text.join("\n"), tabs)),
    }
}

fn describe(text: &str, details: bool) -> String {
    #[derive(serde::Deserialize)]
    struct Tab {
        handle: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        url: String,
    }
    let Ok(tabs) = serde_json::from_str::<Vec<Tab>>(text) else {
        return "Service: running\nSafari session: none".into();
    };
    let mut lines = vec![
        "Service: running".to_owned(),
        "Safari session: open".into(),
        format!("Tabs: {}", tabs.len()),
    ];
    if details {
        // Debug formatting escapes control characters that a page title could send to the terminal.
        lines.extend(
            tabs.iter()
                .map(|tab| format!("{} {:?} {:?}", tab.handle, tab.title, tab.url)),
        );
    }
    lines.join("\n")
}
