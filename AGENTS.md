# safari-shared-mcp

This macOS command shares a single Safari automation session among local MCP clients. Keep stdio strictly newline-delimited JSON-RPC, with diagnostics on stderr. Keep browser state, cookies, tab titles and page contents out of logs and benchmarks.

Only the stdio client touches Safari's container (`src/files.rs`), because macOS denies it to launchd services. Delete only session folders that the service recorded as its own. Never read or change the user's own Safari profiles, history or bookmarks. Named profiles hold live sign-ins, so keep them out of logs, tests and benchmarks.

Use stable Rust. Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`. Use a private temporary socket and a fake driver for automated tests. Run live checks only on tabs the test creates. Keep regular Safari windows and other clients’ tabs intact.

Benchmark repeatable workloads in release mode. Report the workload, sample counts and medians. Compare against a baseline with the same settings. Never publish local paths, accounts, live browsing data or secrets.
