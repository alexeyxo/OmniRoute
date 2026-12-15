# OmniRoute · Rust Server

OmniRoute routes requests to language models through a single API. One Rust process handles API calls, serves the existing web dashboard and stores state in SQLite. This build targets small VPS instances. The host needs Docker Engine and Docker Compose v2. Node.js is only needed to build the dashboard or run development tests.

This server edition is a fork of [cheaper-inference/OmniRoute](https://github.com/cheaper-inference/OmniRoute) based on [3.8.56](https://github.com/cheaper-inference/OmniRoute/tree/release/v3.8.56). The default branch is `main`. The [rust-port branch](https://github.com/alexeyxo/OmniRoute/tree/rust-port) preserves the migration history and TypeScript reference server.

The server supports streaming, provider connections, outbound proxy rotation and cost tracking. The image excludes Electron, Agent Bridge, Traffic Inspector and MITM services. Features that depend on locally installed applications or external executables may be unavailable in the container.

## Quick start on a VPS

Install Docker with Compose v2, Git and OpenSSL on Linux. For light traffic, start with 1–2 vCPUs, 1–2 GiB of RAM and enough SSD capacity for the database, logs and backups. Size the VPS against your own traffic. Use a larger machine for source builds.

**Moving from TypeScript?** Follow the [migration guide](docs/operations.md#migrate-from-typescript-3856) before starting the new server. The importer needs a fresh volume.

```sh
git clone --depth 1 --branch main https://github.com/alexeyxo/OmniRoute.git
cd OmniRoute
sh deploy/init.sh
docker compose config -q
docker compose pull
docker compose up -d --wait
curl -fsS http://127.0.0.1:20128/api/health
```

Compose pulls [the public image](https://github.com/alexeyxo/OmniRoute/pkgs/container/omniroute) from GHCR. The `ghcr.io/alexeyxo/omniroute:main` tag supports Linux amd64 and arm64. Pin a tested digest for production. You can also [build the image locally](docs/operations.md#build-the-image).

The host port listens on loopback. From your workstation, open an SSH tunnel to the VPS.

```sh
ssh -N -L 20128:127.0.0.1:20128 user@vps
```

Open the [dashboard](http://127.0.0.1:20128/dashboard). [Look up `INITIAL_PASSWORD`](docs/operations.md#find-the-initial-password-after-a-restart) in the server's `.env` file, sign in, connect a provider and issue a separate API key for your client. Use `http://127.0.0.1:20128/v1` through the tunnel. For a public domain, [configure HTTPS with Caddy](docs/operations.md#domain-and-https).

## Benchmark results

### Throughput

Eight concurrent clients sent requests to a local simulated provider on an Apple M3 Pro. Each result is the median of three trials.

| Operation | TypeScript req/s | Rust req/s | Speedup |
|---|---:|---:|---:|
| Chat | 117.8 | 1,235.8 | **10.49×** |
| SSE through the final event | 88.3 | 1,457.5 | **16.50×** |
| Read settings | 1,370.2 | 24,480.4 | **17.87×** |

### CPU usage

At **128 clients and 85.33 requests/s**, Rust used **90.4% less CPU** and **94.5% less memory** by mean RSS. Each server handled 3,840 requests at this load with no failures.

In this separate test, k6 sent requests at the same rate to both servers. Every client sent one request every 1.5 seconds, cycling through chat, SSE and settings. Each run lasted about 45 seconds. CPU usage of 100% represents one logical core.

| Clients | Req/s | TypeScript CPU | Rust CPU | CPU reduction |
|---:|---:|---:|---:|---:|
| 1 | 0.67 | 3.93% | 0.22% | **94.4%** |
| 8 | 5.33 | 9.70% | 0.78% | **92.0%** |
| 32 | 21.33 | 21.25% | 2.35% | **88.9%** |
| 64 | 42.67 | 36.43% | 3.66% | **90.0%** |
| 128 | 85.33 | 62.18% | 5.99% | **90.4%** |

### Memory usage

Resident set size (RSS) measures physical memory used by the server process. All values are in MiB. The last column compares mean RSS with the TypeScript baseline.

| Clients | TypeScript mean | Rust mean | TypeScript peak | Rust peak | RSS reduction |
|---:|---:|---:|---:|---:|---:|
| 1 | 436.28 | 52.40 | 485.42 | 52.42 | **88.0%** |
| 8 | 500.05 | 45.66 | 505.92 | 52.55 | **90.9%** |
| 32 | 577.51 | 45.55 | 688.28 | 53.78 | **92.1%** |
| 64 | 737.29 | 48.45 | 1,003.91 | 57.08 | **93.4%** |
| 128 | 970.00 | 53.65 | 1,245.33 | 62.11 | **94.5%** |

The measurements exclude the OS, Docker, k6 and the simulated provider. Leave room for host overhead and traffic spikes. Results apply to the specific builds and test machine described in the benchmark guide. External model latency and VPS performance vary.

[Methodology and k6 commands](benchmarks/k6/README.md) · [Raw CPU and RSS data](benchmarks/k6/clients-b7039110.json) · [Offline HTML charts](benchmarks/k6/clients-b7039110.html)

## Repository layout

| Path | Contents |
|---|---|
| [backend/](backend/) | Rust server, SQL migrations, embedded assets and API tests |
| [frontend/](frontend/) | Dashboard, browser libraries and Vite build |
| [deploy/](deploy/) | Secret generation, HTTPS, backup and restore scripts |
| [docs/](docs/) | [Environment variables](docs/environment.md), [upgrades and rollback](docs/operations.md), [Codex CLI](docs/guides/CODEX-CLI-CONFIGURATION.md) |
| [benchmarks/k6/](benchmarks/k6/) | Load tests and original reports |
| [tests/](tests/) | Container and proxy rotation checks |
| [scripts/](scripts/) | Repository checks |
| [.github/workflows/](.github/workflows/) | Tests and image builds for amd64 and arm64 |

The repository root holds the Cargo workspace, Dockerfile, Compose file and environment template. See the [development guide](AGENTS.md), [MIT license](LICENSE) and [third-party notices](THIRD_PARTY_NOTICES.md).
