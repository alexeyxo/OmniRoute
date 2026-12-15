# OmniRoute v3.8.56 local HTTP benchmark

## Stage 5 stability and recovery

Use a locked release build on an idle host. These tests run a separate Rust process with a disposable database, synthetic credentials and loopback providers. Keep Node 22.22 or later and k6 on PATH, or set `K6_BIN` to the k6 executable. The resource sampler uses `ps` and either Linux procfs or `lsof` on macOS.

### Short checks

```sh
cargo build --release --locked --bin omniroute
node --test k6/overnight.test.mjs
node k6/run.mjs overnight-pilot
node k6/run.mjs recovery-timeout
RUST_BINARY=target/release/omniroute node --import tsx tests/integration/rust-proxy-rotation.mjs --load
```

The pilot runs two five-second windows with 32 clients. It then waits for idle measurements, kills only its own router child with SIGKILL between requests and starts the same binary on the same database. It checks that a new set of requests succeeds with the existing session, key and provider. It checks committed data across a process crash. Power loss and interruption inside a specific SQLite write are outside this test.

The [recovery test](recovery.mjs) uses a real 120-second read timeout against a silent local provider. It also exercises HTTP 429 and 500 failover within one request, the 429 retry interval, the circuit breaker after repeated 503 errors and the return to the primary. It verifies client cancellation both before response headers and after receipt of SSE text. It checks that the upstream connection closes without replay. A provider disconnect mid-stream must leave the partial response without a success marker. Results go to `target/perf-recovery-timeout.json`. Run `node k6/run.mjs recovery` to skip the two-minute timeout.

The [proxy test](../tests/integration/rust-proxy-rotation.mjs) needs the repository's Node dependencies. Its optional load step sends 32 waves of 32 parallel requests through two loopback HTTP proxies with provider pacing disabled for this fixture. It checks both responses, the routing cursor, successful proxy logs and the absence of direct requests.

### Manual overnight run

Choose **one** duration from `2h`, `3h`, `4h`, `5h` or `6h`. No long run starts from the pilot. For example, on macOS with k6 on PATH, run the following command when ready.

```sh
caffeinate -i node k6/run.mjs overnight 6h
```

On Linux omit `caffeinate -i`. Allow extra time for k6 startup between windows and final database checks. Keep the host awake. Leave room for SQLite growth above the 30 GiB free-space guard on the temporary volume. The guard stops the run if a sample shows 30 GiB or less. The test removes only its temporary store on normal exit or handled interruption. Each run prints a unique `target/perf-overnight-*/report.json` path. Completed windows are saved by atomic replacement. Check `status` for `passed`, `interrupted` or `failed`. A stale `running` or `restarting` report is incomplete.

The overnight profile repeats one-minute windows with the same process and store until the final restart. Each client cycles through unique chat prompts, SSE and authenticated settings reads with a 200 ms pause. Checks cover response bodies, dropped iterations, upstream counts, six database tables, the persistent cache, token sums, foreign keys and SQLite integrity. The disposable cache TTL is 12 hours so expiry cannot obscure the eviction count.

Each synthetic call has eight input tokens and two output tokens at $3 and $13 per million tokens respectively. The runner verifies 50 microdollars per call in `native_cost`, `native_route_events`, `request_cost_ledger` and `domain_cost_history` before the crash, after reopening the database and after the recovery probe. These checks include warmup and smoke requests. The measured request count excludes them.

Review `trend` for the difference between the first and last five windows of CPU, mean RSS, end-of-window descriptor count and SQLite plus WAL size. The pilot uses one window per group. The report includes sampled peaks, per-operation p95 and p99, available disk space, idle resources, table sizes where available and a macOS `leaks` result when supported. The sampler runs about every five seconds during the long test and every half second in the pilot. A detected leaked block fails the run. An unavailable scan does not certify leak freedom. Resource trends need interpretation, especially when the router is retaining new history.

[Short-run evidence](stability-results.json) on 15 December 2026 covers the pilot, provider recovery and proxy rotation. Long-term resource stability remains unverified.

## SQLite retention under load

Run `cargo build --release --locked --bin omniroute` and `node k6/run.mjs retention` with Node 22.22 and k6 on the path. This starts a Rust server with a disposable database and a loopback provider. The fixture adds 50,000 expired conversations, turns, call logs and priced usage records each. Three consecutive 20-second windows use 32 clients with a 200 ms pause between operations. The first scheduled cleanup starts 30 seconds after server startup.

The test verifies chat, SSE and settings responses, upstream counts, archived costs and request counts, cascading deletes, page reclamation, SQLite consistency and foreign keys. The report at `target/perf-retention.json` includes p95 and p99 by operation, CPU, RSS and SQLite plus WAL size per window. The final maintenance record measures occupied pages immediately before and after the sweep. These values exclude the WAL. This scenario exercises a backlog of expired records. It does not measure steady-state disk consumption for a new deployment.

[Release run on macOS](retention-results.json) with a local mock provider, 32 clients and no other test suites running. CPU is the percentage of one logical core used by the router. RSS and SQLite plus WAL are end-of-window measurements. Each p95 is in milliseconds.

| Window           | Requests | Failed | CPU % | RSS MiB | SQLite + WAL MiB | Chat p95 | SSE p95 | Settings p95 |
| ---------------- | -------: | -----: | ----: | ------: | ---------------: | -------: | ------: | -----------: |
| Before           |     3136 |      0 | 16.29 |   61.64 |           104.55 |   14.492 |  11.861 |        4.922 |
| Includes cleanup |     3130 |      0 | 23.99 |   55.86 |            16.95 |   17.452 |  14.229 |        7.538 |
| After            |     3131 |      0 | 18.79 |    56.5 |            22.32 |   17.994 |  13.999 |        5.998 |

All 9,397 responses passed validation. During the sweep occupied pages fell from 102.74 to 11.23 MiB (89.1% reduction). All 50,000 archived requests and their aggregate synthetic charge of 6,250 USD were accounted for. New requests continued writing data throughout the test. The middle window includes time outside the cleanup itself.

## Matched CPU and memory comparison

Open the [interactive HTML report](clients-b7039110.html) from your checkout or download it and open it offline. The [measurements](clients-b7039110.json) were recorded with [b70391105d](https://github.com/alexeyxo/OmniRoute/commit/b70391105d5d76ba4cb767e51ba57c2f777a9a0d) on 15 December 2026 (Moscow time). The TypeScript production build used the unchanged application sources from `76cf02e5a4`. Rust used the release build with the cooldown fix in `256cd670a7`. The hardware and runtime versions are listed below.

Each pair shows **TypeScript / Rust**. CPU is the average percentage of one logical core. RSS is resident memory in MiB. Each 45-second window includes the gaps between bursts. The p95 column covers all three operations combined. The HTML report also shows each operation separately.

| Clients | Requests per server |        CPU % |       Mean RSS |        Peak RSS | CPU seconds per 1,000 requests |         p95 ms | Overruns |
| ------- | ------------------: | -----------: | -------------: | --------------: | -----------------------------: | -------------: | -------: |
| 1       |                  30 |  3.93 / 0.22 | 436.28 / 52.40 |  485.42 / 52.42 |                 59.000 / 3.333 |   39.67 / 6.83 |    0 / 0 |
| 8       |                 240 |  9.70 / 0.78 | 500.05 / 45.66 |  505.92 / 52.55 |                 18.208 / 1.458 | 108.30 / 11.25 |    0 / 0 |
| 32      |                 960 | 21.25 / 2.35 | 577.51 / 45.55 |  688.28 / 53.78 |                  9.969 / 1.104 | 266.43 / 28.20 |    0 / 0 |
| 64      |               1,920 | 36.43 / 3.66 | 737.29 / 48.45 | 1003.91 / 57.08 |                  8.547 / 0.859 | 453.26 / 44.71 |    0 / 0 |
| 128     |               3,840 | 62.18 / 5.99 | 970.00 / 53.65 | 1245.33 / 62.11 |                  7.294 / 0.703 | 758.29 / 73.20 |    0 / 0 |

All 13,980 responses passed their checks. No iterations were dropped, no replies overran the 1.5-second interval and p95 launch lag was at most 6 ms. At 128 clients each server handled 3,840 requests at about 85.3 requests/s. Rust used 5.99% of a core and 53.65 MiB on average, compared with 62.18% and 970.00 MiB for TypeScript. These figures include the server runtime and exclude the separate load generator and echo provider.

Run `node k6/run.mjs clients` after building both servers. Open `target/perf-clients.html` locally to switch between client counts, or read the underlying `target/perf-clients.json`. The short `clients-pilot` profile runs three bursts at eight clients. Regenerate an offline report from a recorded file with `node k6/client-report.mjs path/to/results.json`.

Each server starts a fresh process and database at 1, 8, 32, 64 and 128 virtual users. The order of servers alternates at each step. After warm-up the clients send 30 synchronized bursts at 1.5-second intervals, each user making ten requests per operation. The runner records late responses and p95 launch lag. The work per server is fixed, so this measures resource cost at the same requested pace. The capacity tests below run without pacing.

Only the server PID is measured, excluding the client, the mock provider and separate child processes. CPU is cumulative process time over elapsed time, including idle gaps. CPU seconds per 1,000 requests use the same interval. RSS is sampled approximately every 500 ms and averaged using time-weighted trapezoids. The peak is the largest observed sample. An extra reading follows five seconds of idle time. A single short window per level is sensitive to startup effects, garbage collection and other activity. The CPU clock resolution especially affects small values at one client.

## Rust endurance, capacity and provider recovery

The release binary built from [256cd670a7](https://github.com/alexeyxo/OmniRoute/commit/256cd670a7b5d00c466267bbad4344a5a18f68bc) completed **939,928 mixed requests** in 36 one-minute windows. All replies passed, with no dropped iterations and exactly 626,664 upstream calls. The separate 162-request smoke check passed. See the [minute-level metrics](readiness-256cd670.csv) and [idle memory, database sizes and recovery probes](readiness-256cd670.json). These are local runs with a synthetic provider on an Apple M3 Pro with 18 GiB RAM, macOS 27.0.1, Node 22.22.2, rustc 1.100.1 and k6 2.4.0.

### Capacity without think time

| Order      | Clients | Requests/s |  CPU % | Peak RSS MiB | Chat p95 ms | SSE p95 ms | Settings p95 ms |
| ---------- | ------: | ---------: | -----: | -----------: | ----------: | ---------: | --------------: |
| Ascending  |      32 |    1,905.6 | 101.08 |        72.64 |       29.40 |      25.69 |           11.30 |
| Ascending  |      64 |    1,786.0 |  99.38 |        74.34 |       60.62 |      47.39 |           18.99 |
| Ascending  |     128 |    1,722.0 |  98.12 |        61.58 |      119.03 |      96.37 |           43.36 |
| Descending |     128 |    1,986.6 | 103.42 |        77.02 |      110.40 |      82.81 |           36.99 |
| Descending |      64 |    1,814.1 |  98.55 |        61.73 |       59.76 |      46.23 |           18.46 |
| Descending |      32 |    1,814.2 |  98.17 |        61.89 |       30.73 |      26.98 |           12.00 |

The first step in each order had the highest throughput. Both runs used roughly one core and p95 latency grew with client count. The difference between the two 128-client results shows why a single ascending run cannot isolate the effects of concurrency, database growth or background activity. These values do not establish a maximum sustainable request rate.

### Thirty minutes at 32 clients

The paced run completed 277,789 requests at 151.9–155.0 requests/s per window. Mean CPU was 22.25% of one core. RSS peaked at 75.08 MiB and fell to 59.50 MiB after the idle period. The median end-of-window RSS was 74.28 MiB over the first five minutes and 59.47 MiB over the last five. The corresponding medians of chat p95 were 24.99 and 24.66 ms. Settings p95 rose from 6.50 to 9.20 ms. The machine also ran short harness checks during this endurance trial. The two capacity runs and the matched server comparison ran separately.

All three macOS scans reported zero leaked blocks. Disk use grew throughout the test. The database and WAL measured 21.57 MiB after minute one and 469.21 MiB after minute 30. Conversation tables accounted for 222.62 MiB, call logs for 150.87 MiB and usage history for 69.92 MiB. Each prompt was unique. Check retention and disk capacity before sustained deployment. A short run cannot establish steady-state disk usage.

### Provider recovery

A closed primary port returned 502 on the direct route. Both chat and SSE succeeded on the reserve and returned to the primary after restart. A stream interrupted after partial text terminated without a success marker or replay, and the next stream succeeded.

The original router truncated timestamps to whole seconds. The pre-fix test observed a primary request 1.65 seconds into a two-second Retry-After. After the millisecond fix, the reserve served the probe at 1.654 seconds and the primary served the probe at 2.161 seconds. After 12 consecutive 503 responses, the breaker still bypassed the primary at 29.505 seconds and the primary was back at 30.164 seconds.

### Reproduction

Use a release build, k6 and a local `ps` supporting RSS in KiB and cumulative CPU time. Run the commands separately on an idle host. They use disposable databases and loopback providers, require no external accounts and write summaries under `target/perf-<mode>.json`.

```sh
cargo build --release --locked --bin omniroute
node k6/run.mjs pilot
node k6/run.mjs recovery
node k6/run.mjs capacity
node k6/run.mjs capacity-reverse
node k6/run.mjs endurance
```

The pilot exercises the measurement path for five seconds. Capacity tests 32, 64 and 128 concurrent clients for one minute each without think time. The reverse run repeats these steps at 128, 64 and 32 clients with a fresh database to check for order effects. Endurance uses 32 clients with a 200 ms pause after each response. It runs 30 one-minute k6 windows against the same Rust process and database. The client restarts between windows, so the server keeps its history while client connections are renewed. Each virtual user cycles through chat, SSE and settings, starting at a different offset. The provider immediately echoes each unique prompt. Only the temporary connection has its pacing disabled. Each window checks response contents, failed and dropped requests, and the provider call count.

The [resource monitor](resources.mjs) measures the Rust process alone. CPU is process CPU time divided by wall time, with 100% equal to one logical processor. RSS is sampled at the start, approximately every five seconds and at the end. Peaks can miss short spikes. SQLite size includes the WAL. After the idle sample and leak scan, the runner queries SQLite dbstat for the five largest tables including their indexes when available. Measurement stops if the temporary volume has 30 GiB or less available. On macOS the runner invokes `leaks` after 15 seconds of idle time following the capacity and endurance runs. A clean scan cannot rule out growing reachable caches or other forms of retained memory.

The [recovery probe](recovery.mjs) uses an ordered pair of providers. It checks direct failure, fallback for chat and SSE, a dropped partial stream, restart on the same port, a protected connection with a two-second Retry-After and a breaker that opens after 12 consecutive 503 responses. It checks routing before and after each deadline. The last successful probe time is an upper bound on recovery time.

## Server Edition after contract verification

Both production servers were built from [76cf02e5a4](https://github.com/alexeyxo/OmniRoute/commit/76cf02e5a4f17332f4d8b39ed5f6c802bdd5efd2) and measured on 15 December 2026 (Moscow time). The [raw results](results-76cf02e5.json) separate the smoke check, the three load trials and the first-text probe. The machine was an Apple M3 Pro with 11 cores and 18 GiB RAM running macOS 27.0.1 arm64, Node.js 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0.

### Throughput and complete response time

The table shows the median of three 20-second windows for each metric. Latency cells show TypeScript / Rust in milliseconds. The throughput ratio divides the Rust median by the TypeScript median. SSE includes the final event. The provider replied immediately in these windows.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | p50 (TS / Rust) | p95 (TS / Rust) |  p99 (TS / Rust) |
| --------- | ------: | ---------------: | ---------: | --------: | --------------: | --------------: | ---------------: |
| Chat      |       1 |            113.8 |      980.1 |     8.61× |   8.424 / 0.771 |  10.827 / 3.061 |   13.010 / 5.395 |
| Chat      |       8 |            117.8 |    1,235.8 |    10.49× |  67.233 / 4.437 |  76.545 / 9.921 |  90.388 / 10.470 |
| SSE       |       1 |             79.3 |      969.9 |    12.23× |  11.849 / 0.677 |  15.941 / 1.046 |   18.080 / 7.151 |
| SSE       |       8 |             88.3 |    1,457.5 |    16.50× |  89.895 / 3.324 | 99.876 / 10.234 | 110.404 / 10.983 |
| Settings  |       1 |          1,135.4 |    5,420.1 |     4.77× |   0.714 / 0.115 |   1.567 / 0.131 |    2.157 / 0.174 |
| Settings  |       8 |          1,370.2 |   24,480.4 |    17.87× |   5.772 / 0.235 |   7.090 / 0.376 |    7.783 / 0.544 |

All 2,245,313 measured requests passed with zero HTTP failures, failed response checks or dropped iterations. The synthetic provider handled 302,299 calls, exactly one per chat and SSE request. Settings reads generated none. All 162 separate smoke checks passed. These totals exclude warm-ups and the first-text probe.

With eight clients, chat throughput ranged from 116.1 to 118.8 requests/s on TypeScript and from 1,230.0 to 1,242.1 on Rust. At one client, Rust SSE p99 reached 7.151 ms even though p95 was 1.046 ms. The benchmark does not identify the cause of these slower responses. At eight clients, the median of the three mean response lengths for TypeScript and Rust rounded to 413 and 414 characters for chat, 765 and 766 for SSE, and 3,990 and 4,004 for settings, respectively.

### Time to the first text event

All 2,700 streams delivered the first nonempty text at least 30 ms before `[DONE]` with a 60 ms pause at the provider. The table gives the median of three per-trial percentiles, in milliseconds. Each backend served 150 streams with one client and 1,200 with eight. These measurements include the local Node client. They exclude remote inference and UI rendering.

| Clients | Server     | First text p50 | First text p95 | End marker p95 | Median gap |
| ------: | ---------- | -------------: | -------------: | -------------: | ---------: |
|       1 | TypeScript |         17.756 |         24.026 |         88.578 |     65.099 |
|       1 | Rust       |          5.451 |          7.222 |         68.852 |     61.620 |
|       8 | TypeScript |         32.257 |         48.996 |        111.194 |     63.885 |
|       8 | Rust       |          9.569 |         15.615 |         78.061 |     62.611 |

## Chat latency

The [Rust chat investigation](PERF_TEST.md) compares single requests and eight-turn conversations before and after the database changes. Use `node k6/run.mjs chat` for the focused Rust trial. The historical Server Edition results below predate those changes.

## Previous Server Edition run

[Results for 33243e915d](results-server-edition.json) compare the Rust release binary with the Next.js production server built from `c86aea9475`. The TypeScript backend was unchanged. Both servers ran on an Apple M3 Pro with macOS arm64, Node.js 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0. Each row covers one 20-second run per server with a local provider that immediately echoes the prompt.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | TS p95 ms | Rust p95 ms |
| --------- | ------: | ---------------: | ---------: | --------: | --------: | ----------: |
| Chat      |       1 |            110.0 |      762.5 |     6.93× |    11.721 |       3.388 |
| Chat      |       8 |             99.3 |    1,013.3 |    10.21× |    96.057 |      11.655 |
| SSE       |       1 |             72.3 |      777.5 |    10.75× |    17.492 |       1.384 |
| SSE       |       8 |             80.4 |    1,183.3 |    14.72× |   106.901 |      11.938 |
| Settings  |       1 |            913.9 |    5,202.2 |     5.69× |     1.929 |       0.152 |
| Settings  |       8 |          1,141.9 |   22,285.9 |    19.52× |     8.667 |       0.424 |

All 672,891 measured requests and all 162 smoke requests passed the response checks. The mock received 81,996 measured requests. This measures local HTTP throughput with a dashboard session. SSE latency includes the final event. Remote model generation, time to first token, WebSockets and per-key accounting are outside the measurement. See [the server scope](../rust/README.md) for feature differences.

### Effect of indexing conversation history

The [first Server Edition run](results-c2d8dc2e96.json) used the same protocol before the SQLite lookup change. With 8 clients, Rust handled 198.0 chat requests/s and 131.8 streamed requests/s. That build sorted the full matching conversation history before checking the most recent 500 entries. The optimized version indexes the history by fingerprint and recency and checks for a matching turn hash first. Conversation tracking stayed enabled throughout. Unique prompts favor the new lookup. Repeated turns with a shared prefix still require candidate verification. The two runs used fresh databases and were recorded separately.

## Previous benchmark

[Results for 6728f789](results-6728f789.json) cover chat completions, streamed chat and reading dashboard settings with one and eight concurrent clients. Each row represents one 20-second window. Earlier snapshots are available for [73719613](results-v3.8.56.json) and [beb979cd](results-beb979cd.json). That run disabled Arena ELO and OpenRouter provider statistics sync on both servers.

| Operation | Clients | TypeScript req/s | Rust req/s | Rust / TS | TS p95 ms | Rust p95 ms |
| --------- | ------: | ---------------: | ---------: | --------: | --------: | ----------: |
| Chat      |       1 |            105.0 |    1,142.0 |    10.88× |    14.855 |       1.772 |
| Chat      |       8 |            112.1 |    1,846.4 |    16.48× |   105.524 |       6.364 |
| SSE       |       1 |             74.7 |    1,540.0 |    20.60× |    20.444 |       0.896 |
| SSE       |       8 |             83.6 |    2,731.5 |    32.69× |   145.114 |       5.427 |
| Settings  |       1 |          1,011.0 |    5,616.4 |     5.56× |     1.848 |       0.133 |
| Settings  |       8 |          1,255.3 |   24,971.3 |    19.89× |     8.315 |       0.400 |

All 809,833 measured requests passed. The loopback provider handled exactly 152,734 requests, one for each chat and SSE call. Settings reads never reached the provider. The 162 smoke requests passed separately. The TypeScript production build used `058161c2` and the Rust release binary used `6728f789` on the rust-port branch based on v3.8.56. The TypeScript backend was unchanged between those revisions. The test machine was an Apple M3 Pro running macOS arm64, Node 22.22.2, Next.js 16.4.6, rustc 1.100.1 and k6 2.4.0.

## What the numbers measure

- Each process runs alone with a fresh temporary HOME, DATA_DIR, SQLite database, generated login and a single synthetic OpenAI-compatible connection. The client uses a dashboard cookie. The script first warms up with the default throttling, then disables and verifies the limiter for that mock connection only.
- In a single `load` run TypeScript runs first, followed by Rust. The `paired` command repeats that profile three times, reversing server order on the second trial. Each server has six consecutive 20-second constant-VU windows, two minutes of measured traffic. Each window has a separate short warm-up. Clients issue one request per iteration with no think time, redirects or retries. The client timeout is five seconds.
- The provider immediately echoes a unique prompt. k6 verifies the chat reply or all SSE text plus the terminal marker. Latency measures the complete HTTP response, including receipt of the last event. This experiment does not measure time to first token or include a remote model's generation time.
- The settings check validates the machine identifier, process port, password state, revision, login, selected dashboard defaults, no password in the body and the cache policy. The independent settings test compares 103 fields. An earlier run with an incomplete settings payload is excluded.
- In the previous benchmark at one client, TypeScript and Rust returned approximately 3,990 vs 3,812 characters for settings, 413 vs 270 for chat and 765 vs 622 for SSE. The benchmark uses a dashboard session and does not exercise authenticated per-key token budgets or Qdrant. The JSON field `meanBytes` uses the k6 string length, which coincides with bytes for ASCII. The Next.js server adds initialization metadata and the Rust port has outstanding feature gaps. The shared development machine and short windows limit these results to a local comparison. Even three trials do not establish a general speed ratio between languages.

## Reproduce from the repository root

Install the project's locked dependencies and use a compatible Node runtime. A local k6 executable must be on PATH or provided in `K6_BIN`. Use a dedicated test checkout. The runner starts its own servers and does not accept an external base URL.

```sh
OMNIROUTE_USE_TURBOPACK=0 NEXT_TELEMETRY_DISABLED=1 npm run build
cargo build --release --locked --bin omniroute
node k6/run.mjs smoke
node k6/run.mjs paired
node k6/run.mjs first-text
```

The runner writes `target/perf-smoke.json`, `target/perf-paired.json` and `target/perf-first-text.json`. For a single four-minute comparison use `node k6/run.mjs load`, which writes `target/perf-load.json`. A paired run takes about 12 minutes plus startup and warm-up. Each server starts from a fresh database in each trial.

The [first-text probe](first-text.mjs) uses a Node client because k6/http returns the complete body. The provider sends `ok-`, waits 60 ms and then sends the unique prompt, the stop event and `[DONE]`. A client times the first complete SSE event containing nonempty text and the terminal marker from the start of the same request. It verifies the full echo and measures 50 requests per client per trial after warm-up. The `early` count records arrivals at least 30 ms before the terminal marker. This probe runs separately from throughput tests and includes client-side parsing. The regular k6 provider adds no delay. Compare the two servers within each experiment. The different clients, pacing and sample sizes make subtracting the first-text results from the k6 times misleading.

Optional `stress` and `soak` profiles are longer and were not run. Stress ramps to 32 users over 30 minutes and ramps down in one minute. Soak holds each configured concurrency for 30 minutes. Allow sufficient temporary disk space for the SQLite logs.
