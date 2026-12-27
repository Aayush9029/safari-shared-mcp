# Performance and verification

## Run it locally

Use stable Rust on macOS. The tests and default benchmark use a private Unix socket, a synthetic Safari driver and disposable tabs. They do not open Safari or need a LaunchAgent.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --locked --release --example harness -- bench --clients 8 --samples 2000 --delay-us 2000
```

The harness measures startup, ping, page calls, large replies and contention. Only the final multi-client workload adds the specified delay to each driver command. Set `--delay-us 0` to measure throughput without that delay. The harness checks each client's tab throughout the run.

## Release measurements

These measurements describe the bridge. Actual websites also spend time in Safari, the network and page scripts. Safari can take considerably longer to switch between tabs than to reselect the current one.

The same optimized arm64 harness ran on two Macs. These are medians from a single run of the command above, with service resident memory sampled after the last large reply.

| Workload | Samples | MacBook Pro · M4 Pro | Mac mini · M5 Pro |
| --- | ---: | ---: | ---: |
| New service through tool discovery | 20 | 6.30 ms | 6.92 ms |
| New client through tool discovery, service running | 100 | 1.41 ms | 1.04 ms |
| Ping | 2,000 | 10.9 µs | 10.3 µs |
| Page action with tab selection | 2,000 | 28.8 µs | 32.8 µs |
| 256 KiB response | 300 | 282 µs | 270 µs |
| 8 MiB response | 30 | 7.77 ms | 6.62 ms |
| Service memory after large replies | 1 | 4.77 MiB | 4.63 MiB |

Eight clients completed 1,600 page actions per Mac with a 2 ms delay per driver command. Each action sent two commands, one to select its tab and one to perform the operation. The harness detected no calls reaching the wrong tab.

## Comparison with the previous Python bridge

A separate test used the same Python client and simulated driver with each bridge. Its client starts a subprocess, connects to an already-running service and completes MCP initialization. This includes the time the test client spends encoding and decoding messages and uses a different fixture from the Rust harness. The earlier Python implementation is outside this repository.

Five trials alternated which bridge ran first. Each trial measured 13 client starts, seven batches of 200 alternating calls and five batches of ten 256 KiB responses. The table reports the median of the five trial medians. Memory is the summed resident size of the service and two connected bridges after the workloads, excluding the simulated driver and test client. Shared pages can appear in more than one process.

| Workload | M4 Pro · Python | M4 Pro · Rust | M5 Pro · Python | M5 Pro · Rust |
| --- | ---: | ---: | ---: | ---: |
| Client initialization | 69.32 ms | 2.60 ms | 55.53 ms | 2.23 ms |
| Alternating clients | 141 µs | 55 µs | 120 µs | 52 µs |
| 256 KiB response | 1.38 ms | 0.69 ms | 1.29 ms | 0.65 ms |
| Aggregate resident memory | 55.2 MiB | 7.1 MiB | 53.6 MiB | 6.7 MiB |

## What made a difference

- Enlarging the Unix socket buffers reduced the time to return an 8 MiB reply. The service reuses small buffers and releases large ones.
- macOS kept large freed allocations resident after repeated large replies. Disabling the large-block cache in the service process reduced retained memory. The service removes that setting before starting the Safari driver.
- Combining small writes and skipping readiness checks between reads showed no consistent benefit. The service keeps the readiness checks and selects the client's tab before each page action.
- Safari runs each call in the tab where it started, also when another client selects a different tab before the call ends. A page that does not answer therefore blocks only its own tab. The service matches late answers to their calls, and never repeats a timed-out action automatically.
- A connected client releases its oversized input buffer after each request. Tests cover an action canceled behind an in-flight call and multiple queued actions from a disconnected client.
- On shutdown the service stops accepting connections before it waits for the browser. A new client retries the launch request while the old service exits.

## Live checks

On both Macs, two concurrent MCP clients discovered Safari's 17 tools. They used separate blank tabs, read distinct page markers 40 times and transferred a 256 KiB result. Four more clients then tested automatic tab creation, 36 concurrent reads, handling of a closed tab and an explicit handoff. Both tests closed their tabs and left the Safari profile directory counts unchanged.

## Session data and profiles

Safari creates a data folder with the first tab of an automation session and never deletes it. It also has no option to open an earlier folder. To restore a profile, the service pauses the network process of its own Safari, opens the first tab, copies the saved data into the new folder and lets the process continue. The process then reads the restored data. Opening a profile took about 1.2 seconds on an M5 Pro, and closing one 0.3 seconds.

A live check used a local page that sets a persistent `HttpOnly` cookie, a session cookie, local storage and IndexedDB. All but the session cookie came back after the profile was closed, after the service restarted and after the service was killed. A normal session saw none of them. No session folder was left at the end.

To repeat checks against the real Safari beside an installed service, stop the shared session first. Then run `live-serve <folder>` and `live-bridge <folder>` from the harness.

## Problems in real use

About 745 calls by Claude and Codex agents on two Macs showed few errors, but 16 of 64 navigations returned an empty page, because the site had not drawn itself yet. Agents then needed one or two more calls. The service now reads such a page again. One page read never returned, and the service then refused all clients for minutes. Reads now end after 30 seconds and affect only that tab. The tool list and server instructions became 1,800 characters shorter.
