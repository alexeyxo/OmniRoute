# Performance and recovery benchmarks

Run the tests from the repository root on a dedicated machine. The harness starts isolated processes with disposable SQLite databases, random keys and a local HTTP provider. Keep other builds idle. Record the CPU, RAM, OS, tool versions and output of `git rev-parse HEAD` with each run.

## Run the benchmarks

Install stable Rust, Node.js 22.22.2 with `node:sqlite`, k6 and `ps`. Resource sampling uses procfs on Linux or `lsof` on macOS. To install k6 on macOS, run `brew install k6`. If needed, set `K6_BIN` and `RUST_BINARY` to the executable paths. Use an optimized build for measurements.

```sh
cargo build --release --locked --bin omniroute
k6 version
node benchmarks/k6/run.mjs smoke
node benchmarks/k6/run.mjs paired
node benchmarks/k6/run.mjs first-text
node benchmarks/k6/run.mjs clients
```

| Profile | What it measures |
|---|---|
| `smoke` | 81 requests per server across three operations with one and eight clients |
| `paired` | Three trials for chat, SSE and settings reads. Alternates server order when a reference is available |
| `first-text` | Time to first text and end of stream. A separate Node client reads events as they arrive |
| `clients-pilot`, `clients` | A short pilot and a mixed workload at 1, 8, 32, 64 and 128 clients, including CPU and RSS |
| `concurrency`, `fixed-rate` | Rust throughput under saturation and at a fixed request rate |
| `retention` | Background cleanup of a populated database under load |
| `recovery-timeout` | Recovery, failover on 429, 500 and timeouts, cancellation and accounting checks |
| `overnight-pilot` | Two short measurement windows to verify data collection |

By default the harness runs Rust alone. It writes standard reports to `target/perf-<profile>.json`. Save previous results before repeating a profile. Overnight runs get separate `target/perf-overnight-*` directories.

## Compare TypeScript and Rust

Build the Next.js reference separately from the preserved `rust-port` branch. To reproduce a historical comparison exactly, check out the specified revision for both servers and use its build instructions.

```sh
git clone --depth 1 --branch rust-port https://github.com/alexeyxo/OmniRoute.git ../omniroute-ts
(
  cd ../omniroute-ts
  npm ci
  OMNIROUTE_USE_TURBOPACK=0 NEXT_TELEMETRY_DISABLED=1 npm run build
)
export TS_REFERENCE_SERVER="$PWD/../omniroute-ts/.build/next/standalone/server.js"
node benchmarks/k6/run.mjs smoke
node benchmarks/k6/run.mjs paired
node benchmarks/k6/run.mjs first-text
node benchmarks/k6/run.mjs clients
unset TS_REFERENCE_SERVER
```

A paired `clients` run also produces `target/perf-clients.html`. The two builds run in sequence on the same machine. The harness checks responses and counts requests reaching the provider. Compare error rates, latency and achieved throughput under the same profile.

## Chat, SSE and settings

[Revision 76cf02e5](https://github.com/alexeyxo/OmniRoute/commit/76cf02e5a4f17332f4d8b39ed5f6c802bdd5efd2) · [Raw results](results-76cf02e5.json) · December 15, 2026

The test host was an 11-core Apple M3 Pro with 18 GiB RAM running macOS arm64, Node.js 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0. Each cell reports the median of three 20-second windows. The p95 latency columns measure the full response in milliseconds, including the final SSE event.

| Operation | Clients | TS req/s | Rust req/s | Speedup | TS p95 | Rust p95 |
|---|---:|---:|---:|---:|---:|---:|
| Chat | 1 | 113.8 | 980.1 | 8.61× | 10.827 | 3.061 |
| Chat | 8 | 117.8 | 1,235.8 | 10.49× | 76.545 | 9.921 |
| SSE | 1 | 79.3 | 969.9 | 12.23× | 15.941 | 1.046 |
| SSE | 8 | 88.3 | 1,457.5 | 16.50× | 99.876 | 10.234 |
| Settings | 1 | 1,135.4 | 5,420.1 | 4.77× | 1.567 | 0.131 |
| Settings | 8 | 1,370.2 | 24,480.4 | 17.87× | 7.090 | 0.376 |

All 2,245,313 measured requests completed without errors. The simulated provider replied immediately. These results exclude external inference, VPS network latency and browser rendering. The ratios apply to the two builds tested.

## CPU and memory at a matched request rate

[Raw JSON](clients-b7039110.json) · [Downloadable HTML report](clients-b7039110.html)

Clients sent synchronized requests every 1.5 seconds. Sampling covered the server process and excluded k6 and the simulated provider. CPU usage of 100% represents one logical core. RSS is mean resident memory in MiB.

| Clients | Req/s | TS CPU | Rust CPU | TS RSS | Rust RSS |
|---:|---:|---:|---:|---:|---:|
| 1 | 0.67 | 3.93% | 0.22% | 436.28 | 52.40 |
| 8 | 5.33 | 9.70% | 0.78% | 500.05 | 45.66 |
| 32 | 21.33 | 21.25% | 2.35% | 577.51 | 45.55 |
| 64 | 42.67 | 36.43% | 3.66% | 737.29 | 48.45 |
| 128 | 85.33 | 62.18% | 5.99% | 970.00 | 53.65 |

## Recovery checks

```sh
node --test benchmarks/k6/overnight.test.mjs
node benchmarks/k6/run.mjs overnight-pilot
node benchmarks/k6/run.mjs recovery-timeout
node tests/proxy-rotation.mjs --load
```

For an overnight test, explicitly choose a duration from `2h` through `6h`, for example `node benchmarks/k6/run.mjs overnight 4h`. Reserve space for SQLite, WAL and reports. A short pilot cannot rule out long-term leaks. Saved reports cover [stability](stability-results.json), [retention](retention-results.json) and [Rust concurrency](efficiency-results.json).
