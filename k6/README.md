# OmniRoute v3.8.56 local HTTP benchmark

## Chat latency

The [Rust chat investigation](PERF_TEST.md) compares single requests and eight-turn conversations before and after the database changes. Use `node k6/run.mjs chat` for the focused Rust trial. The comparison with TypeScript below predates those changes.

## Server Edition

[Results for 33243e915d](results-server-edition.json) compare the Rust release binary with the Next.js production server built from `c86aea9475`. The TypeScript backend was unchanged. Both servers ran on an Apple M3 Pro with macOS arm64, Node.js 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0. Each row covers one 20-second run per server with a local provider that immediately echoes the prompt.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | TS p95 ms | Rust p95 ms |
|---|---:|---:|---:|---:|---:|---:|
| Chat | 1 | 110.0 | 762.5 | 6.93× | 11.721 | 3.388 |
| Chat | 8 | 99.3 | 1,013.3 | 10.21× | 96.057 | 11.655 |
| SSE | 1 | 72.3 | 777.5 | 10.75× | 17.492 | 1.384 |
| SSE | 8 | 80.4 | 1,183.3 | 14.72× | 106.901 | 11.938 |
| Settings | 1 | 913.9 | 5,202.2 | 5.69× | 1.929 | 0.152 |
| Settings | 8 | 1,141.9 | 22,285.9 | 19.52× | 8.667 | 0.424 |

All 672,891 measured requests and all 162 smoke requests passed the response checks. The mock received 81,996 measured requests. This measures local HTTP throughput with a dashboard session. SSE latency includes the final event. Remote model generation, time to first token, WebSockets and per-key accounting are outside the measurement. See [the server scope](../rust/README.md) for feature differences.

### Effect of indexing conversation history

The [first Server Edition run](results-c2d8dc2e96.json) used the same protocol before the SQLite lookup change. With 8 clients, Rust handled 198.0 chat requests/s and 131.8 streamed requests/s. That build sorted the full matching conversation history before checking the most recent 500 entries. The optimized version indexes the history by fingerprint and recency and checks for a matching turn hash first. Conversation tracking stayed enabled throughout. Unique prompts favor the new lookup. Repeated turns with a shared prefix still require candidate verification. The two runs used fresh databases and were recorded separately.

## Previous benchmark

[Results for 6728f789](results-6728f789.json) cover chat completions, streamed chat and reading dashboard settings with one and eight concurrent clients. Each row represents one 20-second window. Earlier snapshots are available for [73719613](results-v3.8.56.json) and [beb979cd](results-beb979cd.json). That run disabled Arena ELO and OpenRouter provider statistics sync on both servers.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | TS p95 ms | Rust p95 ms |
|---|---:|---:|---:|---:|---:|---:|
| Chat | 1 | 105.0 | 1,142.0 | 10.88× | 14.855 | 1.772 |
| Chat | 8 | 112.1 | 1,846.4 | 16.48× | 105.524 | 6.364 |
| SSE | 1 | 74.7 | 1,540.0 | 20.60× | 20.444 | 0.896 |
| SSE | 8 | 83.6 | 2,731.5 | 32.69× | 145.114 | 5.427 |
| Settings | 1 | 1,011.0 | 5,616.4 | 5.56× | 1.848 | 0.133 |
| Settings | 8 | 1,255.3 | 24,971.3 | 19.89× | 8.315 | 0.400 |

All 809,833 measured requests passed. The loopback provider handled exactly 152,734 requests, one for each chat and SSE call. Settings reads never reached the provider. The 162 smoke requests passed separately. The TypeScript production build used `058161c2` and the Rust release binary used `6728f789` on the rust-port branch based on v3.8.56. The TypeScript backend was unchanged between those revisions. The test machine was an Apple M3 Pro running macOS arm64, Node 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0.

## What the numbers measure

- Each process runs alone with a fresh temporary HOME, DATA_DIR, SQLite database, generated login and a single synthetic OpenAI-compatible connection. The client uses a dashboard cookie. The script first warms up with the default throttling, then disables and verifies the limiter for that mock connection only.
- TypeScript runs first, followed by Rust. Each server has six consecutive 20-second constant-VU windows, two minutes of measured traffic. Each window has a separate short warm-up. Clients issue one request per iteration with no think time, redirects or retries. The client timeout is five seconds.
- The provider immediately echoes a unique prompt. k6 verifies the chat reply or all SSE text plus the terminal marker. Latency measures the complete HTTP response, including receipt of the last event. This experiment does not measure time to first token or include a remote model's generation time.
- The settings check validates the machine identifier, process port, password state, revision, login, selected dashboard defaults, no password in the body and the cache policy. The independent settings test compares 103 fields. An earlier run with an incomplete settings payload is excluded.
- In the previous benchmark at one client, TypeScript and Rust returned approximately 3,990 vs 3,812 characters for settings, 413 vs 270 for chat and 765 vs 622 for SSE. The benchmark uses a dashboard session and does not exercise authenticated per-key token budgets or Qdrant. The JSON field `meanBytes` uses the k6 string length, which coincides with bytes for ASCII. The Next.js server adds initialization metadata and the Rust port has outstanding feature gaps. One run per combination on a shared development machine gives a local comparison, with no confidence interval or general claim about language speed.

## Reproduce from the repository root

Install the project's locked dependencies and use a compatible Node runtime. A local k6 executable must be on PATH or provided in `K6_BIN`. Use a dedicated test checkout. The runner starts its own servers and does not accept an external base URL.

```sh
OMNIROUTE_USE_TURBOPACK=0 NEXT_TELEMETRY_DISABLED=1 npm run build
cargo build --release --locked --bin omniroute
node k6/run.mjs smoke
node k6/run.mjs load
```

The runner writes `target/perf-smoke.json` and `target/perf-load.json`. The smoke and load profiles were run. Optional `stress` and `soak` profiles are longer and were not run. Stress ramps to 32 users over 30 minutes and ramps down in one minute. Soak holds each configured concurrency for 30 minutes. Allow sufficient temporary disk space for the SQLite logs.
