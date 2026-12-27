use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::AsFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{self, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    Config,
    files::{self, Work},
    service::{HELP, STATUS},
    wire,
};

/// Covers a slow shutdown of the previous service and launchd's 10-second restart throttle.
const START_LIMIT: Duration = Duration::from_secs(25);
const START_AGAIN: Duration = Duration::from_millis(500);

fn start(command: &[String]) -> bool {
    Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn connect(config: &Config) -> Result<UnixStream, String> {
    let path = config.socket();
    if let Ok(stream) = UnixStream::connect(&path) {
        return Ok(stream);
    }
    let starter = config.starter.as_deref();
    if starter.is_some_and(|command| !start(command)) {
        return Err("The shared Safari service is not installed or did not start. Run `safari-shared-mcp install`.".into());
    }
    let deadline = Instant::now() + START_LIMIT;
    let mut started = Instant::now();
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
        // launchd ignores a start request while the previous service still shuts down.
        if let Some(command) = starter
            && started.elapsed() >= START_AGAIN
        {
            start(command);
            started = Instant::now();
        }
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

/// Does file work for the service, with the access of the app that started this client.
pub fn help(config: &Config, stay: bool) -> io::Result<()> {
    let stream = UnixStream::connect(config.socket())?;
    (&stream).write_all(
        format!("{{\"id\":1,\"method\":\"{HELP}\",\"params\":{{\"stay\":{stay}}}}}\n").as_bytes(),
    )?;
    for line in BufReader::new(&stream).lines() {
        let Ok(work) = serde_json::from_str(&line?) else {
            // An older service does not know the request.
            break;
        };
        if matches!(work, Work::Stay) {
            assist(config)?;
        }
        let answer = files::perform(&config.container, work);
        (&stream).write_all(format!("{answer}\n").as_bytes())?;
    }
    Ok(())
}

/// The client's app stops its children when it is done, so the assistant leaves their process group.
fn assist(config: &Config) -> io::Result<()> {
    let Some((program, arguments)) = config.assistant.split_first() else {
        return Ok(());
    };
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    thread::spawn(move || child.wait());
    Ok(())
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
    let helper = config.clone();
    thread::spawn(move || help(&helper, false));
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
        _ => {
            let mut lines = describe(&text.join("\n"), tabs);
            if let Some(profile) = reply["result"]["profile"].as_str() {
                lines += &format!("\nProfile: {profile}");
            }
            if let Some(count) = reply["result"]["leftovers"].as_u64().filter(|it| *it > 0) {
                lines += &format!("\nEnded sessions that wait for cleanup: {count}");
            }
            Ok(lines)
        }
    }
}

fn describe(text: &str, details: bool) -> String {
    #[derive(serde::Deserialize)]
    struct Tab {
        handle: String,
        active: Option<bool>,
        title: Option<String>,
        url: Option<String>,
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
        lines.extend(tabs.iter().map(|tab| {
            let marker = if tab.active == Some(true) { '*' } else { ' ' };
            let mut line = format!("{marker} {}", tab.handle);
            for detail in [&tab.title, &tab.url].into_iter().flatten() {
                if !detail.is_empty() {
                    // Debug formatting escapes control characters that a page could send to the terminal.
                    line += &format!(" {detail:?}");
                }
            }
            line
        }));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_shows_only_the_details_that_safari_gives() {
        let tabs = r#"[{"active":false,"handle":"page-A","url":""},{"active":true,"handle":"page-B","url":"https://example.com/"},{"handle":"page-C","title":"a\u001bb"}]"#;
        let summary = "Service: running\nSafari session: open\nTabs: 3";
        assert_eq!(describe(tabs, false), summary);
        assert_eq!(
            describe(tabs, true),
            format!(
                "{summary}\n  page-A\n* page-B \"https://example.com/\"\n  page-C \"a\\u{{1b}}b\""
            )
        );
    }
}
