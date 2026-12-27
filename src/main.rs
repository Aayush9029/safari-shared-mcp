use std::{io::Write, process::ExitCode};

use safari_shared_mcp::{Config, bridge, launchd, service};

const HELP: &str = "\
Share one Safari automation session between local MCP clients

Usage: safari-shared-mcp [command]

Without a command, this is a stdio MCP server that connects to the service.

Commands:
  serve                Run the service in the foreground
  status [--tabs]      Print the session state; --tabs lists the tabs and their addresses
  install [--replace]  Install the per-user launchd service
  uninstall            Stop and remove the launchd service

Options:
  -h, --help           Print help
  -V, --version        Print the version
";

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let arguments: Vec<_> = arguments
        .iter()
        .map(|word| word.to_string_lossy())
        .collect();
    let arguments: Vec<_> = arguments.iter().map(|word| &**word).collect();
    let result = match arguments.as_slice() {
        [] => Config::system()
            .and_then(|config| bridge::run(&config))
            .map(|()| None),
        ["serve"] => Config::system().and_then(service::serve).map(|()| None),
        ["status"] | ["status", "--tabs"] => Config::system()
            .and_then(|config| bridge::status(&config, arguments.len() == 2))
            .map(Some),
        // Started by the stdio client, not by users.
        ["assist"] => Config::system()
            .and_then(|config| bridge::help(&config, true).map_err(|error| error.to_string()))
            .map(|()| None),
        ["install"] => launchd::install(false).map(Some),
        ["install", "--replace"] => launchd::install(true).map(Some),
        ["uninstall"] => launchd::uninstall().map(Some),
        ["-h" | "--help" | "help"] => Ok(Some(HELP.trim_end().into())),
        ["-V" | "--version"] => Ok(Some(
            concat!("safari-shared-mcp ", env!("CARGO_PKG_VERSION")).into(),
        )),
        _ => {
            eprint!("Unknown arguments.\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(text) => {
            if let Some(text) = text {
                let _ = writeln!(std::io::stdout(), "{text}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("safari-shared-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}
