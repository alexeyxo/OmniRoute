# OmniRoute v3.8.56 local HTTP benchmark

The requested profile measures chat completions, streamed chat and reading dashboard settings with one and eight concurrent clients. [The recorded data](results-v3.8.56.json) contains request counts, failures, upstream calls, throughput, latency and mean response length. Each row is one measured window. The [previous run](results-beb979cd.json) predates the calendar budgets, context measurement and admission queue. Both runs use the same profile.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | TS p95 ms | Rust p95 ms |
|---|---:|---:|---:|---:|---:|---:|
| Chat | 1 | 121.9 | 1,206.5 | 9.89× | 10.403 | 0.888 |
| Chat | 8 | 126.2 | 2,054.2 | 16.27× | 72.274 | 5.954 |
| SSE | 1 | 82.3 | 1,783.8 | 21.67× | 16.095 | 0.534 |
| SSE | 8 | 86.7 | 3,164.4 | 36.52× | 103.411 | 5.260 |
| Settings | 1 | 1,172.2 | 6,123.6 | 5.22× | 1.395 | 0.111 |
| Settings | 8 | 1,484.6 | 28,257.4 | 19.03× | 6.505 | 0.307 |

All 913,324 measured requests passed. Each of the 172,552 chat and SSE requests reached the loopback provider exactly once. No settings request reached it. The comparison uses the local Next.js production build based on release v3.8.56 with the earlier batch and team fixes, and the Rust release binary at `73719613`. The TypeScript build preceded the unrelated history-reset date fix. The machine was an Apple M3 Pro running macOS arm64, Node 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0.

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
