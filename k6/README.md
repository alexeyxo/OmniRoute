# OmniRoute v3.8.56 local HTTP benchmark

The requested profile measures chat completions, streamed chat and reading dashboard settings with one and eight concurrent clients. [The recorded data](results-v3.8.56.json) contains request counts, failures, upstream calls, throughput, latency and mean response length. Each row is one measured window.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | TS p95 ms | Rust p95 ms |
|---|---:|---:|---:|---:|---:|---:|
| Chat | 1 | 124.3 | 1,305.5 | 10.50× | 10.194 | 0.799 |
| Chat | 8 | 125.4 | 2,227.2 | 17.76× | 72.034 | 5.345 |
| SSE | 1 | 82.3 | 1,932.2 | 23.48× | 15.478 | 0.485 |
| SSE | 8 | 87.7 | 3,386.9 | 38.62× | 106.479 | 4.817 |
| Settings | 1 | 1,134.5 | 6,169.0 | 5.44× | 1.287 | 0.110 |
| Settings | 8 | 1,504.3 | 26,450.4 | 17.58× | 6.657 | 0.338 |

All 890,654 measured requests passed. Each of the 185,467 chat and SSE requests reached the loopback provider exactly once. No settings request reached it. The comparison uses the local Next.js production build based on release v3.8.56 with the earlier batch and team fixes, and the Rust release binary at `beb979cd`. The TypeScript build preceded the unrelated history-reset date fix. The machine was an Apple M3 Pro running macOS arm64, Node 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0.

## What the numbers measure

- Each process runs alone with a fresh temporary HOME, DATA_DIR, SQLite database, generated login and a single synthetic OpenAI-compatible connection. The client uses a dashboard cookie. The script first warms up with the default throttling, then disables and verifies the limiter for that mock connection only.
- TypeScript runs first, followed by Rust. Each server has six consecutive 20-second constant-VU windows, two minutes of measured traffic. Each window has a separate short warm-up. Clients issue one request per iteration with no think time, redirects or retries. The client timeout is five seconds.
- The provider immediately echoes a unique prompt. k6 verifies the chat reply or all SSE text plus the terminal marker. Latency measures the complete HTTP response, including receipt of the last event. This experiment does not measure time to first token or include a remote model's generation time.
- The settings check validates the machine identifier, process port, password state, revision, login, selected dashboard defaults, no password in the body and the cache policy. The independent settings test compares 103 fields. An earlier run with an incomplete settings payload is excluded.
- The implementations perform different work. In this run settings responses were 3,990 vs 3,812 characters, chat about 413 vs 269 and SSE about 765 vs 621. The JSON field `meanBytes` uses the k6 string length, which coincides with bytes for ASCII. The Next.js server adds initialization metadata and the Rust port has outstanding feature gaps. One run per combination on a shared development machine gives a local comparison, with no confidence interval or general claim about language speed.

## Reproduce from the repository root

Install the project's locked dependencies and use a compatible Node runtime. A local k6 executable must be on PATH or provided in `K6_BIN`. Use a dedicated test checkout. The runner starts its own servers and does not accept an external base URL.

```sh
OMNIROUTE_USE_TURBOPACK=0 NEXT_TELEMETRY_DISABLED=1 npm run build
cargo build --release --locked --bin omniroute
node k6/run.mjs smoke
node k6/run.mjs load
```

The runner writes `target/perf-smoke.json` and `target/perf-load.json`. The smoke and load profiles were run. Optional `stress` and `soak` profiles are longer and were not run. Stress ramps to 32 users over 30 minutes and ramps down in one minute. Soak holds each configured concurrency for 30 minutes. Allow sufficient temporary disk space for the SQLite logs.
