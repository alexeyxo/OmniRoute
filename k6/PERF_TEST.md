# Rust request latency and SQLite concurrency

## SQLite write cost and multicore throughput on 15 December 2026

Against `387f4eff21`, Rust handled **58.0–69.6% more mixed requests per second** at 32–128 clients with **32.1–37.3% less CPU time per thousand requests**. The new build used about 2.45–2.48 logical cores at those levels. Median sampled peak RSS rose by about 1–1.5 MiB. Throughput increased in all 15 matched pairs. At one client it rose 43.2% and CPU time per thousand requests fell 30.8%.

The 30 measured windows completed 865,180 HTTP requests, including 576,925 upstream calls. Both binaries passed response and accounting checks for all 903,833 upstream calls and 452,376 cache writes including warmup. Token totals, foreign keys and SQLite integrity checks passed. There were no failed or dropped iterations. Each per-operation percentile covers at least 3,139 responses in every window.

| Clients | Rust   | Requests/s |         Range | CPU % | Peak MiB | CPU s/1k | Chat p95 | SSE p95 | Settings p95 |
| ------: | :----- | ---------: | ------------: | ----: | -------: | -------: | -------: | ------: | -----------: |
|       1 | before |     1095.0 |  941.8–1111.2 |  99.1 |     71.6 |    0.907 |    1.682 |   1.389 |        0.195 |
|       1 | after  |     1567.8 | 1366.1–1592.9 |  98.0 |     72.5 |    0.628 |    1.074 |   0.896 |        0.166 |
|       8 | before |     2279.4 | 2150.6–2282.8 | 210.0 |     72.8 |    0.924 |    7.654 |   5.427 |        0.497 |
|       8 | after  |     3552.4 | 3141.4–3559.2 | 217.7 |     73.8 |    0.615 |   10.784 |   4.698 |        0.417 |
|      32 | before |     2644.2 | 2570.7–2650.6 | 231.0 |     75.4 |    0.876 |   26.059 |  16.620 |        0.822 |
|      32 | after  |     4253.2 | 4213.8–4263.3 | 247.7 |     76.6 |    0.586 |   23.528 |  18.454 |        0.748 |
|      64 | before |     2708.4 | 2320.8–2735.1 | 232.3 |     78.1 |    0.861 |   50.066 |  31.379 |        0.808 |
|      64 | after  |     4279.0 | 3966.5–4311.5 | 245.9 |     79.2 |    0.584 |   37.452 |  28.048 |        0.997 |
|     128 | before |     2625.7 | 2335.8–2743.5 | 228.7 |     82.5 |    0.881 |  107.099 |  69.924 |        1.015 |
|     128 | after  |     4453.4 | 4218.8–4468.5 | 244.7 |     84.0 |    0.552 |   63.219 |  46.301 |        1.307 |

Each row gives medians across three independent ten-second windows. The range covers all three throughput values. Latencies are complete response p95 in milliseconds, including the last SSE event. CPU and memory are for the Rust process alone. One logical core is 100%. CPU s/1k divides the process CPU seconds by the number of completed requests in thousands. The RSS column is the median sampled peak. Intervals use a 500 ms sampling cadence.

**Latency trade-offs.** At 64 and 128 clients chat p95 fell 25.2% and 41.0%, respectively. At eight clients chat p95 rose by 3.13 ms (+40.9%) and chat and SSE p99 rose by 76.8% and 120.4%. At 32 clients SSE p95 rose by 1.83 ms (+11.0%). Settings p95 rose by 0.189 ms at 64 clients and 0.292 ms at 128 clients. Single-client chat and SSE p99 rose by 35.8% and 39.7% even as both p95 values fell. A combined response percentile can hide these effects.

### Write contention and accounting

In a separate eight-client experiment with the intermediate build, a batch size of one left 27,419 usage rows for 27,420 upstream calls at verification time. The temporary database had already been discarded when the failure was investigated. Three repeats passed. A separate diagnostic run with the default limit logged a locked database while updating cache statistics. The two symptoms could have different causes.

The final writer uses `BEGIN IMMEDIATE` for explicit write batches. It reserves the write lock before any job reads its snapshot, avoiding a subsequent lock upgrade. The limit remains 16 ready operations. The writer never waits to fill a batch. Smaller limits of 4 and 8 gave chat p95 of 12.52 and 11.07 ms in single exploratory windows on the intermediate build. Those results do not establish a benefit from smaller batches.

The harness now verifies cache lookups and saves including evictions, along with usage, cost, call logs, route events, conversations and turns. Every check runs immediately after the window, without a retry. With `OMNIROUTE_SQLITE_BATCH_SIZE=1` and eight clients, three additional correctness runs on the final build accounted for all 70,380 upstream calls and 35,201 cache writes including warmup. Those runs overlapped the API suite and are excluded from the timing comparison. They cannot rule out every intermittent failure.

### Equal arrival rate

At a steady **1,500 requests/s**, CPU time per thousand requests fell **44.2%**. Chat, SSE and settings p95 fell by 56.6%, 54.3% and 42.7%. This comparison holds the arrival rate constant, so both builds processed effectively the same amount of data. The 128 preallocated k6 workers are a concurrency ceiling. The actual number of simultaneous requests varies with response time.

| Rust   | Requests/s | CPU % | Peak MiB | CPU s/1k | Chat p95 | SSE p95 | Settings p95 |
| :----- | ---------: | ----: | -------: | -------: | -------: | ------: | -----------: |
| before |     1499.9 | 161.0 |     75.3 |    1.077 |    3.951 |   2.980 |        0.316 |
| after  |     1500.0 |  89.9 |     75.4 |    0.601 |    1.713 |   1.361 |        0.181 |

Each build ran three ten-second windows after a five-second pilot at the same arrival rate. The scheduler cycled through the three operations at 500 requests/s each. Each operation had 5,000 or 5,001 samples per window. The six windows completed 90,004 requests including 60,004 upstream calls, with zero errors or drops. Database checks covered 90,131 upstream calls and 45,077 cache writes including warmup.

**Interrupted control.** With a ceiling of 64 workers, k6 reported 33 dropped iterations in the third baseline window. The harness rejected that run. The raw file preserves all four completed windows and the failed attempt separately. We repeated the entire fixed-rate comparison with 128 workers for both builds at the same target and retained the zero-drop requirement. The results above use only that complete series.

### Why the write path got faster

**High impact, high confidence for the journal buffer.** The [writer](../rust/src/db/writer.rs) makes one savepoint per job so a failed operation can roll back independently. With 4 KiB pages, sixteen page records plus their headers already exceed the default 64 KiB statement journal buffer. An isolated [startup change](../rust/src/main.rs) raised that buffer to 1 MiB for the native server. Larger journals still spill to disk. The database WAL, synchronous setting and commit acknowledgements are unchanged. The server still has one SQLite writer because only one connection can hold a write transaction on the same file at a time.

At 64 clients two isolated buffer-only runs reached 3,636 and 3,516 requests/s, versus 2,630 in the interleaved control. The extra local index experiment between runs used a separate store. In separate macOS samples, file opens on the writer dropped from 57 stack samples to zero and writer `pwrite` samples fell from 327 to 190. Stack sampling measures time in those calls. It cannot count individual syscalls. The controlled throughput runs did not have a profiler attached.

**Medium impact, medium confidence for the remaining changes.** The following changes were evaluated together in the final comparison. The exploratory numbers describe short diagnostic runs and are excluded from the table.

- [Schema maintenance](../rust/src/bootstrap.rs) removes three non-unique indexes when a full index with the same leading column exists. A four-index experiment reached 2,967 requests/s compared with 2,703 in an earlier control. The conversation lookup index stayed in the release because its rowid ordering supports tree pagination. Custom unique, compound and partial indexes are preserved.
- [Read scheduling](../rust/src/db/readers.rs) accounts for queued and executing operations, with round-robin ties. Four readers remain the default on this machine. At 64 clients, two, four, six and eight readers gave 4,375, 4,304, 4,353 and 4,209 requests/s in individual exploratory runs. These differences are within the practical threshold. An authenticated [settings GET](../rust/src/native.rs) now reuses the guard's transaction to prepare a masked view for that request. It goes through authorization before dispatch. No view is shared across requests.
- [Checkpoint scheduling](../rust/src/db/checkpoint.rs) considers the first 1,000 WAL frames, then spaces retries by 128 more frames. Reuse of the WAL resets the trigger. The inline fallback still activates at 4,096 frames. The 512-frame experiment reduced checkpoint frequency but one chat p95 reached 53.5 ms versus 49.0 ms in the adjacent control. A shorter interval reduces the backlog per attempt.
- Native `--server` disables global SQLite allocation statistics to reduce allocator contention between connections. Restore them with `OMNIROUTE_SQLITE_MEMSTATUS=1` when SQLite heap statistics or global heap limits are needed. The router uses neither API. The cache size and storage cleanup settings still apply. At 64 clients the off/on/off CPU costs were 0.576, 0.626 and 0.588 seconds per thousand requests. This individual difference falls below 10%, so its isolated benefit is uncertain.

**Diagnostic intervals.** The separate 64-client profiles captured 3,509 asynchronous checkpoint attempts per 5,587 grouped commits on the baseline and 2,109 per 9,751 commits on the intermediate build before the write lock change. Mean time per checkpoint increased from 2.72 to 4.16 ms. The mean queue wait for usage fell from 7.71 to 3.89 ms and the conversation wait fell from 7.90 to 4.32 ms. This leaves a serialized write queue and occasional long commits. These measurements do not isolate the cause of every slow request. Profiling used `OMNIROUTE_SQLITE_PROFILE=1` with macOS `sample` for three seconds at a two-millisecond interval. The raw samples remain local in the ignored build directory.

### Reproduction and limits

Save a locked release build of `387f4eff21` as the baseline. On the candidate checkout with tuning variables unset, run the commands below.

```sh
cargo build --locked --release --bin omniroute
node k6/compare-concurrency.mjs /path/to/baseline/omniroute target/release/omniroute --all-clients
node k6/compare-concurrency.mjs /path/to/baseline/omniroute target/release/omniroute --fixed-rate
RUST_BINARY=target/release/omniroute node tests/integration/rust-sqlite-contention.mjs
OMNIROUTE_SQLITE_BATCH_SIZE=1 CLIENTS=8 node k6/run.mjs concurrency
```

The [recorded measurements](efficiency-results.json) include executable SHA-256 hashes, UTC timestamps, counts and per-operation p95 and p99. Each level alternates build order across three pairs. Each window gets a fresh database, a separate Rust process, a dashboard session and a loopback echo provider. The same smoke test, warmup, five-second pilot and accounting checks as the previous comparison apply. There were no concurrent builds, contract suites or sampling profilers in these timed runs. The test host used macOS 27.0.1, an 11-core Apple M3 Pro, 18 GiB of memory, Node 22.22.2, k6 2.4 and rustc 1.100.1. The 10% practical threshold applies to throughput, CPU cost and p95, with at least 1,000 responses per operation per window. All windows count. Small differences or effects within run-to-run variation are inconclusive. p99 is descriptive.

The client-count sweep uses a local closed-loop workload. Clients send another request after a response, so a faster build also handles more requests during each window. A higher database size at the end of a window can reflect both additional rows and WAL occupancy. This test cannot establish long-term disk growth, production capacity or real model generation latency.

## Mixed concurrency on 15 December 2026

Compared with `936926ea02`, the Rust server handled **32.7%, 37.2% and 41.2% more requests per second** at 32, 64 and 128 clients. All 401,724 measured requests passed. The synthetic upstream received 267,972 measured calls. Both builds passed accounting checks for 416,552 upstream calls including warmup. No checks failed and no iterations were dropped. Each operation had at least 5,909 samples per measured window.

| Clients | Rust   | Requests/s |         Range | CPU % | Peak MiB | CPU s/1k | Chat p95 | SSE p95 | Settings p95 |
| ------: | :----- | ---------: | ------------: | ----: | -------: | -------: | -------: | ------: | -----------: |
|      32 | before |     1912.6 | 1833.4–1950.0 | 104.8 |     71.6 |    0.549 |   29.393 |  24.633 |       11.295 |
|      32 | after  |     2538.8 | 2382.3–2580.7 | 231.5 |     75.2 |    0.914 |   28.298 |  17.677 |        0.817 |
|      64 | before |     1891.2 | 1769.3–1934.5 | 106.1 |     74.0 |    0.563 |   58.168 |  45.409 |       21.311 |
|      64 | after  |     2593.9 | 2366.3–2664.5 | 232.9 |     78.2 |    0.897 |   53.279 |  35.141 |        0.902 |
|     128 | before |     1923.4 | 1917.7–1944.3 | 107.3 |     78.2 |    0.561 |  113.199 |  88.030 |       41.894 |
|     128 | after  |     2716.3 | 2368.6–2769.2 | 231.9 |     83.4 |    0.857 |   98.416 |  66.774 |        0.994 |

Each cell is a median of three measured windows. The range shows the slowest and fastest throughput for that build. Response times are in milliseconds and include the complete SSE body. CPU and RSS cover the Rust process alone, sampled every 500 ms. 100% CPU is one logical core. CPU seconds per thousand requests measures the cost of doing the same amount of work. Peaks are sampled and may miss shorter spikes.

Settings p95 fell by 92.8–97.6%. SSE p95 fell by 22.6–28.2%. Chat p95 improved by 3.7% and 8.4% at 32 and 64 clients, below the reporting threshold. The 128-client median improved by 13.1%, but one of three candidate windows reached 126.8 ms, slower than every baseline window. The throughput improvement was more consistent. All nine candidate windows exceeded their paired baselines.

This trades CPU time and some memory for throughput. The server used about 2.3 of 11 logical cores. CPU seconds per 1,000 requests increased by 52.7–66.5%, and median sampled peak RSS rose by 3.6–5.2 MiB. The main database plus WAL ended at 82–91 MiB on the new build and 54–59 MiB on the baseline. These fixed-duration tests produced different numbers of records and different WAL sizes. They do not measure long-term growth per record.

A separate low-concurrency check ran one pair per level with the baseline first. At one client throughput fell from 1,161.6 to 1,067.1 requests/s (−8.1%) while chat p95 fell from 4.889 to 1.776 ms. At eight clients throughput rose from 1,797.9 to 2,123.8 requests/s (+18.1%) and chat p95 fell from 11.046 to 8.304 ms. These single observations are exploratory. The four windows passed the same response and accounting checks. They are listed under `lowConcurrencyChecks` and excluded from the paired totals. Run `CLIENTS=1 RUST_BINARY=/path/to/build node k6/run.mjs concurrency` and repeat with `CLIENTS=8` for each build.

### Where the time went

The original [storage queue](https://github.com/alexeyxo/OmniRoute/blob/936926ea027de167dd40e385bb6743be17b507ee/rust/src/db.rs) shared one connection across native requests. In a separate diagnostic run with 64 clients, the usage and conversation jobs occupied 40.6% and 32.1% of measured worker time. Their mean queue delays were 5.98 and 5.22 ms. Rendering settings took about 30 µs on average but waited 3.96 ms to start. The authentication and routing checks incurred additional waits. macOS thread samples included WAL frame writes, fsync and checkpoint work on the writer. Those samples include time blocked in the kernel. The timings distinguish time waiting for a worker from time spent inside the operation. They cannot isolate every SQLite lock wait.

On the new build the mean settings queue wait was 63 µs and the routing snapshot waited 72 µs. The single writer remains busy. Usage and conversation jobs still waited 7.40 and 7.76 ms on average under saturation. The checkpoint thread attempted 3,612 passive checkpoints in the captured intervals, averaging 2.66 ms each. Group commits averaged 0.71 ms. The next CPU experiment should measure the effect of spacing checkpoint retries when the WAL cannot reset. These aggregate timings overlap on multiple threads and include profiler overhead. They cannot be added to predict a client percentile.

Diagnostics used macOS `sample` for three seconds at two-millisecond intervals during a separate 64-client run. The baseline used a timing-only build. A symbolized build identified SQLite functions. The new build enabled the same aggregate storage timings. An earlier variant using inline checkpoints with parallel readers and grouped writes reached 2,100 requests/s with 66.6 ms chat p95 at 64 clients in one exploratory window. That prompted the dedicated checkpoint experiment. The paired results measure the complete change and do not isolate the benefit of each optimization.

### Changes and safeguards

- [Read workers](../rust/src/db/readers.rs) take independent SQLite snapshots on read-only connections. The guard, session checks, routing configuration, settings and the empty proxy configuration check use them. Proxy selection that advances a cursor still uses the writer.
- [Grouped writes](../rust/src/db/writer.rs) share one commit for up to 16 queued operations with individual savepoints. Non-participating operations remain FIFO barriers. The writer never sleeps to fill a batch. It releases results after commit and fails the whole group on commit failure. Cache encryption runs before enqueueing, and expiry lookup uses an index.
- [WAL checkpoints](../rust/src/db/checkpoint.rs) use a dedicated connection starting at 1,000 pages. The writer attempts an inline passive checkpoint at 4,096 pages if the log keeps growing. Long read transactions can still pin older pages. Neither threshold caps disk usage. The journal can occupy more disk during bursts. SQLite synchronous mode is unchanged.
- Maintenance that switches journal mode or replaces data drains and closes the additional connections first. The exclusive guard lives on the writer even if the client disconnects. The scheduler checks whether a vacuum is due before draining.
- [Contention test](../tests/integration/rust-sqlite-contention.mjs) holds an external WAL write lock, queues a mutation and verifies settings before and after the external commit. Rust tests also exercise read-only enforcement, rollback on errors and panics, deferred foreign key failure at commit, and journal changes after background work.

### Reproducing the comparison

Use the locked release profile for both builds. Save the executable from `936926ea02` separately. From the checked-out candidate, run the commands below with the SQLite tuning and diagnostic variables unset.

```sh
cargo build --locked --release --bin omniroute
node k6/compare-concurrency.mjs /path/to/baseline/omniroute target/release/omniroute
RUST_BINARY=target/release/omniroute node tests/integration/rust-sqlite-contention.mjs
```

The [comparison script](compare-concurrency.mjs) alternates build order across trials and concurrency levels. It writes `target/concurrency-pairs.json` with executable hashes, timestamps and per-operation samples. See the [recorded windows](concurrency-results.json). To profile a single window separately, run `BENCH_DEBUG=1 OMNIROUTE_SQLITE_PROFILE=1 CLIENTS=64 node k6/run.mjs concurrency`. The profile aggregates calls, queue microseconds, work microseconds, peak work microseconds and errors by thread and operation. Windows flush on activity about every two seconds. The last partial window may be absent. Raw process samples stay local.

Each process gets a new temporary database, an authenticated dashboard session and a loopback echo provider. The harness warms up with three chat requests, disables only the mock connection's limiter, then runs 24 mixed smoke requests and a five-second pilot before a ten-second measurement. Each closed-loop client rotates through unique non-streaming prompts, SSE prompts and settings reads. The harness checks response contents, upstream counts, six SQLite row counts, token totals, foreign keys and `quick_check` after each run. Accounting includes warmup traffic. Resource statistics cover only the measured window.

Hardware and software match the earlier report below. Measurements ran on a shared development machine without concurrent builds, contract suites or sampling profilers during the paired windows. The practical threshold is 10% with at least 1,000 responses per operation per window. Small changes and those within observed variation are inconclusive. p99 is descriptive. Real provider delays, time to first token, desktop rendering and sustained throughput on a large database are outside this comparison.

## Earlier chat latency study on 14 December 2026

On 14 December 2026 the two Rust builds completed 171,335 measured requests across three paired trials. All verified replies reached the local provider exactly once. No HTTP errors, failed checks or dropped iterations were recorded. The largest improvement was in conversations with a growing transcript. The measurements cover the router and a local echo provider. They exclude generation time and UI rendering.

### Paired measurements

Each cell is the median of the three windows for that operation and build. Latency is in milliseconds and covers the complete response. The throughput range includes all three windows.

| Scenario                       | Build     | Requests/s |           Range |    p50 |    p95 |    p99 |
| ------------------------------ | --------- | ---------: | --------------: | -----: | -----: | -----: |
| Single prompt, 1 client        | Baseline  |      813.1 |     805.2–824.0 |  0.995 |  2.540 |  5.201 |
| Single prompt, 1 client        | Candidate |      918.8 |     918.5–918.8 |  0.848 |  2.461 |  5.344 |
| Single prompt, 8 clients       | Baseline  |    1,083.0 | 1,073.9–1,089.3 |  5.474 | 10.816 | 11.400 |
| Single prompt, 8 clients       | Candidate |    1,240.4 | 1,209.1–1,259.6 |  4.497 |  9.897 | 10.905 |
| 8-turn conversation, 8 clients | Baseline  |      601.9 |     597.4–604.7 | 12.047 | 18.344 | 20.158 |
| 8-turn conversation, 8 clients | Candidate |    1,049.3 | 1,043.6–1,076.5 |  4.950 | 11.641 | 12.686 |

The median throughput increased 13.0% with one client, 14.5% with eight single-prompt clients and 74.3% with eight conversation clients. Conversation p95 fell 36.5%. The single-prompt p95 differences and the small increase in one-client p99 are below the 10% practical threshold.

### What slowed the router down

The starting point was [Server Edition 2fcb06ff1a](https://github.com/alexeyxo/OmniRoute/commit/2fcb06ff1aa8c8fe009be58298dc69eaa8e477de). The [historical benchmark](README.md) measured 1,846 single-turn requests/s at eight clients on an earlier build. That build predates conversation tracking and other changes. It is historical context only. The paired baseline below is the version immediately before this change.

#### Conversation lookup

**High impact on this workload, high confidence.** After an indexed hash hit, the [tracker](../rust/src/conversations/tracker.rs) counted matching hashes for up to 500 recent chains even when only one chain contained any probe. Continuing an existing conversation reliably exercises this path. The new lookup reads at most four matching nodes. Zero matches skip ranking. If the complete set fits in three rows and all belong to the same conversation, the server verifies the fingerprint and the same 500-row window before checking the actual transcript. All other cases retain the original ranking. The [unit test](../rust/src/conversations/tracker.rs) covers the cutoff, another fingerprint, ambiguous matches and repeated hashes.

An isolated in-memory check with Python SQLite 3.45.3 used 15,000 conversations in one fingerprint bucket with one unique hash each. Each comparison alternated the old and new query three times, 150 lookups per sample. A unique match on the newest chain took 258 µs before and 3.7 µs after. The oldest eligible chain took 283 µs and 77 µs. A miss took 2.3 µs and 3.1 µs, while three different matches took 430 µs and 436 µs. All five result sets agreed, including a match just outside the window. This isolates SQL behavior and uses a different SQLite build from the Rust service.

#### Database contention

**Medium impact, high confidence for the queue and medium for the individual savings.** At the time of this study the native SQLite worker processed requests serially. In a separate timed build with eight clients, 20,000 uncached chat completions generated nine worker visits each. Mean waits per visit were 0.57–0.75 ms. Mean execution times included 329 µs for usage, 228 µs for recording a conversation, 168 µs for saving the response cache and 88 µs for loading the router configuration. Around 274 µs of the usage step was spent committing. These are overlapping client waits and serialized worker times. They cannot be added to the measured p95.

The server now reuses SQLite statements for [configuration](../rust/src/dashboard.rs), [egress](../rust/src/egress.rs), [rates](../rust/src/billing.rs), [usage](../rust/src/usage.rs), [cache](../rust/src/cache.rs) and conversation operations. The connection holds up to 64 compiled statements. Each call binds the current parameters and reads current rows. Access checks, encryption, cache behavior, transaction boundaries, journaling and synchronization settings are unchanged. The paired timing measures the combined change.

#### Experiments that did not ship

- Increasing the WAL auto-checkpoint interval to 8,000 pages in the diagnostic build reduced the frequency of long commits but increased the worst observed usage job from 6.7 to 22.1 ms. The default interval was retained.
- A separate passive checkpoint worker and a higher fallback threshold increased eight-client single-turn p95 from 11.0 to 15.9 ms in a preliminary comparison. Neither change is included. The queue and synchronous persistence remain potential sources of latency.
- Disabling tracking temporarily increased eight-client throughput to 1,526 requests/s in one diagnostic run. That run started with a fresh database and overlapped briefly with compilation. It is evidence of a cost, not a quantitative estimate of the gain. Tracking stayed enabled for every paired trial.

### Separate finding about provider delays

**High impact when automatic pacing was disabled in settings, high confidence.** The paired throughput trials above used the SQL change in `eddcdbe12a` with the temporary connection's limiter explicitly disabled. They did not exercise the dashboard's automatic protection switch. The [expanded history check](../tests/integration/rust-rtk-chat.mjs) hit the default minute reservoir and exceeded its 20-second deadline. On that build, disabling automatic protection through the dashboard left the limiter active. Both the runtime and status endpoint ignored the global switch. A separate fix now consults [the same policy](../rust/src/pace.rs) for dispatch and reporting. Its provider category list is generated from TypeScript.

On two release binaries, a local synthetic provider recorded the gaps between four sequential requests per setting. Before the policy fix, automatic protection off still produced gaps of 351.63, 352.53 and 351.18 ms. After the fix, the gaps were 5.96, 5.50 and 2.62 ms. Switching it back on produced 352.67, 351.76 and 351.55 ms. These small samples verify that the switch works. They do not estimate steady-state capacity. The [regression test](../tests/integration/rust-rtk-chat.mjs) checks the live gate and the saved setting across a restart. Explicitly enabled protection and default throttling remain in place. This check cannot establish which setting is active on a user's running instance.

### Reproduction and limits

On an Apple M3 Pro with 11 CPU cores, 18 GiB of RAM and macOS 27.0.1 arm64, both binaries used rustc 1.100.1 and the locked release profile. Node.js 22.22.2 served a synthetic loopback provider. k6 2.4.0 ran locally. Each trial started its own Rust process, database and temporary home. Only the synthetic connection had its rate limiter disabled. The benchmark used dashboard authentication. No external provider accounts were used.

Build the baseline and candidate in separate checkouts and run the following commands in the candidate checkout. The focused benchmark can run without a Next.js production build.

```sh
cargo build --release --locked --bin omniroute
RUST_BINARY=/absolute/path/to/baseline/omniroute node k6/run.mjs chat
cp target/perf-chat.json target/baseline-chat.json
node k6/run.mjs chat
```

The [runner](run.mjs) warms the server, then runs [three consecutive 10-second windows](compare.js) with a short smoke check before each. Each virtual user submits a unique prompt, checks the echoed content and waits for the complete HTTP response. The conversation case resends the previous user and assistant messages, checks the returned conversation ID and resets every eight requests. The client timeout is five seconds. The mock must see one upstream request per measured iteration.

Use three paired trials in the order baseline/candidate, candidate/baseline, baseline/candidate. The [recorded trials](results-chat-latency.json) include UTC times, binary hashes, approximate process peaks sampled every two seconds, requests, rates and percentiles. The reporting threshold is 1,000 responses per window. All windows count. Treat differences below 10% or comparable to run-to-run variation as inconclusive. These short closed-loop trials on a shared development machine measure relative local performance. They cannot establish production capacity or a service-level objective. The standard SSE and settings profiles are separate. No long stress or soak test was run. No Go runtime or pprof is involved in this Rust process.

Raw diagnostic output stays in the local ignored target directory. The committed results contain aggregate metrics only.
