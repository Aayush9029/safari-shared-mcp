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
| New service through tool discovery | 20 | 6.31 ms | 14.44 ms |
| New client through tool discovery, service running | 100 | 1.27 ms | 1.07 ms |
| Ping | 2,000 | 13.0 µs | 10.5 µs |
| Page action with tab selection | 2,000 | 30.8 µs | 28.9 µs |
| 256 KiB response | 300 | 270 µs | 261 µs |
| 8 MiB response | 30 | 7.05 ms | 6.98 ms |
| Service memory after large replies | 1 | 4.84 MiB | 4.59 MiB |

Eight clients completed 1,600 page actions per Mac with a 2 ms delay per driver command. Each action sent two commands, one to select its tab and one to perform the operation. The harness detected no calls reaching the wrong tab.

## Comparison with the previous Python bridge

A separate test used the same Python client and simulated driver with each bridge. Its client starts a subprocess, connects to an already-running service and completes MCP initialization. This includes the test client's own startup overhead and uses a different fixture from the Rust harness. The earlier Python implementation is outside this repository.

Five trials alternated which bridge ran first. Each trial measured 13 client starts, seven batches of 200 alternating calls and five batches of ten 256 KiB responses. The table reports the median of the five trial medians. Memory is the summed resident size of the service and two connected bridges after the workloads, excluding the simulated driver and test client. Shared pages can appear in more than one process.

| Workload | M4 Pro · Python | M4 Pro · Rust | M5 Pro · Python | M5 Pro · Rust |
| --- | ---: | ---: | ---: | ---: |
| Client initialization | 65.74 ms | 2.29 ms | 57.67 ms | 2.16 ms |
| Alternating clients | 142 µs | 55 µs | 124 µs | 54 µs |
| 256 KiB response | 1.32 ms | 0.67 ms | 1.31 ms | 0.64 ms |
| Aggregate resident memory | 54.0 MiB | 7.0 MiB | 53.6 MiB | 6.6 MiB |

## What made a difference

- Enlarging the Unix socket buffers reduced the time to return an 8 MiB reply. The service reuses small buffers and releases large ones.
- macOS kept large freed allocations resident after repeated large replies. Disabling the large-block cache in the service process reduced retained memory. The service removes that setting before starting the Safari driver.
- Combining small writes and skipping readiness checks between reads showed no consistent benefit. The service keeps the readiness checks and selects the client's tab before each page action.
- A late response can arrive in the same read as a dialog response. The service drains buffered replies before checking the socket. More timeouts preserve the original recovery deadline. A timed-out action is never replayed automatically.

## Live checks

On both Macs, two concurrent MCP clients discovered Safari's 17 tools. They used separate blank tabs, read distinct page markers 40 times and transferred a 256 KiB result. Four more clients then tested automatic tab creation, 36 concurrent reads, handling of a closed tab and an explicit handoff. Both tests closed their tabs and left the Safari profile directory counts unchanged.
