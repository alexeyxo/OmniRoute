# Rust chat latency

On 14 December 2026 the two Rust builds completed 171,335 measured requests across three paired trials. All verified replies reached the local provider exactly once. No HTTP errors, failed checks or dropped iterations were recorded. The largest improvement was in conversations with a growing transcript. The measurements cover the router and a local echo provider. They exclude generation time and UI rendering.

## Paired measurements

Each cell is the median of the three windows for that operation and build. Latency is in milliseconds and covers the complete response. The throughput range includes all three windows.

| Scenario | Build | Requests/s | Range | p50 | p95 | p99 |
|---|---|---:|---:|---:|---:|---:|
| Single prompt, 1 client | Baseline | 813.1 | 805.2–824.0 | 0.995 | 2.540 | 5.201 |
| Single prompt, 1 client | Candidate | 918.8 | 918.5–918.8 | 0.848 | 2.461 | 5.344 |
| Single prompt, 8 clients | Baseline | 1,083.0 | 1,073.9–1,089.3 | 5.474 | 10.816 | 11.400 |
| Single prompt, 8 clients | Candidate | 1,240.4 | 1,209.1–1,259.6 | 4.497 | 9.897 | 10.905 |
| 8-turn conversation, 8 clients | Baseline | 601.9 | 597.4–604.7 | 12.047 | 18.344 | 20.158 |
| 8-turn conversation, 8 clients | Candidate | 1,049.3 | 1,043.6–1,076.5 | 4.950 | 11.641 | 12.686 |

The median throughput increased 13.0% with one client, 14.5% with eight single-prompt clients and 74.3% with eight conversation clients. Conversation p95 fell 36.5%. The single-prompt p95 differences and the small increase in one-client p99 are below the 10% practical threshold.

## What slowed the router down

The starting point was [Server Edition 2fcb06ff1a](https://github.com/alexeyxo/OmniRoute/commit/2fcb06ff1aa8c8fe009be58298dc69eaa8e477de). The [historical benchmark](README.md) measured 1,846 single-turn requests/s at eight clients on an earlier build. That build predates conversation tracking and other changes. It is historical context only. The paired baseline below is the version immediately before this change.

### Conversation lookup

**High impact on this workload, high confidence.** After an indexed hash hit, the [tracker](../rust/src/conversations/tracker.rs) counted matching hashes for up to 500 recent chains even when only one chain contained any probe. Continuing an existing conversation reliably exercises this path. The new lookup reads at most four matching nodes. Zero matches skip ranking. If the complete set fits in three rows and all belong to the same conversation, the server verifies the fingerprint and the same 500-row window before checking the actual transcript. All other cases retain the original ranking. The [unit test](../rust/src/conversations/tracker.rs) covers the cutoff, another fingerprint, ambiguous matches and repeated hashes.

An isolated in-memory check with Python SQLite 3.45.3 used 15,000 conversations in one fingerprint bucket with one unique hash each. Each comparison alternated the old and new query three times, 150 lookups per sample. A unique match on the newest chain took 258 µs before and 3.7 µs after. The oldest eligible chain took 283 µs and 77 µs. A miss took 2.3 µs and 3.1 µs, while three different matches took 430 µs and 436 µs. All five result sets agreed, including a match just outside the window. This isolates SQL behavior and uses a different SQLite build from the Rust service.

### Database contention

**Medium impact, high confidence for the queue and medium for the individual savings.** The [native SQLite worker](../rust/src/db.rs) processes requests serially. In a separate timed build with eight clients, 20,000 uncached chat completions generated nine worker visits each. Mean waits per visit were 0.57–0.75 ms. Mean execution times included 329 µs for usage, 228 µs for recording a conversation, 168 µs for saving the response cache and 88 µs for loading the router configuration. Around 274 µs of the usage step was spent committing. These are overlapping client waits and serialized worker times. They cannot be added to the measured p95.

The server now reuses SQLite statements for [configuration](../rust/src/dashboard.rs), [egress](../rust/src/egress.rs), [rates](../rust/src/billing.rs), [usage](../rust/src/usage.rs), [cache](../rust/src/cache.rs) and conversation operations. The connection holds up to 64 compiled statements. Each call binds the current parameters and reads current rows. Access checks, encryption, cache behavior, transaction boundaries, journaling and synchronization settings are unchanged. The paired timing measures the combined change.

### Experiments that did not ship

- Increasing the WAL auto-checkpoint interval to 8,000 pages in the diagnostic build reduced the frequency of long commits but increased the worst observed usage job from 6.7 to 22.1 ms. The default interval was retained.
- A separate passive checkpoint worker and a higher fallback threshold increased eight-client single-turn p95 from 11.0 to 15.9 ms in a preliminary comparison. Neither change is included. The queue and synchronous persistence remain potential sources of latency.
- Disabling tracking temporarily increased eight-client throughput to 1,526 requests/s in one diagnostic run. That run started with a fresh database and overlapped briefly with compilation. It is evidence of a cost, not a quantitative estimate of the gain. Tracking stayed enabled for every paired trial.

## Separate finding about provider delays

**High impact when automatic pacing was disabled in settings, high confidence.** The paired throughput trials above used the SQL change in `eddcdbe12a` with the temporary connection's limiter explicitly disabled. They did not exercise the dashboard's automatic protection switch. The [expanded history check](../tests/integration/rust-rtk-chat.mjs) hit the default minute reservoir and exceeded its 20-second deadline. On that build, disabling automatic protection through the dashboard left the limiter active. Both the runtime and status endpoint ignored the global switch. A separate fix now consults [the same policy](../rust/src/pace.rs) for dispatch and reporting. Its provider category list is generated from TypeScript.

On two release binaries, a local synthetic provider recorded the gaps between four sequential requests per setting. Before the policy fix, automatic protection off still produced gaps of 351.63, 352.53 and 351.18 ms. After the fix, the gaps were 5.96, 5.50 and 2.62 ms. Switching it back on produced 352.67, 351.76 and 351.55 ms. These small samples verify that the switch works. They do not estimate steady-state capacity. The [regression test](../tests/integration/rust-rtk-chat.mjs) checks the live gate and the saved setting across a restart. Explicitly enabled protection and default throttling remain in place. This check cannot establish which setting is active on a user's running instance.

## Reproduction and limits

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
