# Environment variables

Run commands from the repository root. For a new installation, `sh deploy/init.sh` creates a private `.env` file from the [template](../.env.example). It generates four independent secrets, each containing 32 random bytes encoded as hexadecimal, and refuses to overwrite an existing file.

Store a copy separately from the data archive. Keep `.env` and the expanded output of `docker compose config` private. Use `docker compose config -q` to validate the configuration without printing secrets.

## Required secrets

| Variable | Purpose |
|---|---|
| `INITIAL_PASSWORD` | First sign-in password. Binding outside loopback requires at least 16 bytes. A password stored in the database takes precedence. |
| `JWT_SECRET` | Signs dashboard sessions. Use at least 32 bytes. Changing it can invalidate active sessions. |
| `STORAGE_ENCRYPTION_KEY` | Encrypts stored secrets. Use at least 32 bytes. Supply the original value when importing a database. Losing it makes encrypted data inaccessible. |
| `API_KEY_SECRET` | Used when issuing keys and generating quota references. Keep it during migration. Create a separate client key in the dashboard for API requests. |

Use single quotes around values containing dollar signs in `.env` so Compose treats them literally. Exported shell variables can override file values.

## Compose settings

| Variable | Default | Purpose |
|---|---|---|
| `OMNIROUTE_IMAGE` | `ghcr.io/alexeyxo/omniroute:main` | Image tag, local image name or pinned digest. |
| `OMNIROUTE_PORT` | `20128` | Host port on 127.0.0.1. The internal port is fixed. |
| `OMNIROUTE_VOLUME` | `<project>_state` | Named data volume. Changing the name selects a different store. |
| `COMPOSE_PROJECT_NAME` | Project directory name | Determines Compose resource names. Keep it stable across upgrades. |
| `COMPOSE_FILE` | Compose file discovery | For the HTTPS setup on Linux, use `compose.yaml:deploy/compose.tls.yaml`. |
| `DOMAIN` | Empty | Hostname without a scheme or path. Required by the TLS configuration. |
| `OMNIROUTE_SQLITE_READERS` | `2` | SQLite read connections, up to 16. Writes use one queue. |
| `OMNIROUTE_SQLITE_BATCH_SIZE` | `16` | Maximum batch size for writes, from 1 to 64. |
| `OMNIROUTE_SQLITE_MEMSTATUS` | `0` | Set to `1` to enable global SQLite allocation statistics. |
| `CALL_LOGS_TABLE_MAX_ROWS` | `100000` | Row threshold for background call log cleanup. |
| `OMNIROUTE_DB_MAX_MIB` | `2048` | Target database size in MiB for background cleanup. The file can exceed the target. Monitor WAL, archives and free disk space separately. |
| `OPENROUTER_PROVIDER_STATS_ENABLED` | `false` | Fetch OpenRouter provider statistics in the background. |
| `ARENA_ELO_SYNC_ENABLED` | `false` | Sync Arena ratings in the background. |

## Image defaults and additional settings

The [Dockerfile](../Dockerfile) sets `API_HOST=0.0.0.0`, `API_PORT=20128`, `HOME=/var/lib/omniroute`, `DATA_DIR=/var/lib/omniroute/data` and `OMNIROUTE_UI=/opt/omniroute/dashboard`. With `OMNIROUTE_CONTAINER=1`, the server can listen outside loopback when the required secrets are present. It enforces dashboard authentication and API key checks. The standalone Rust binary defaults to 127.0.0.1. The TLS overlay sets `AUTH_COOKIE_SECURE=true` for session cookies.

Compose passes only explicitly configured variables into the container. The [flag catalog](../backend/schema/flags.json) lists descriptions, types and defaults. Available features depend on the server build. For ordinary flags, saved dashboard values may override environment settings.

To pass additional settings, put a `compose.override.yaml` file next to `compose.yaml`. For example, to set a proxy log retention limit, use the following configuration.

```yaml
services:
  omniroute:
    environment:
      PROXY_LOGS_TABLE_MAX_ROWS: "50000"
```

Apply changes with `docker compose up -d --wait`. If you specify files explicitly, include `-f compose.override.yaml` or add it to `COMPOSE_FILE`. Verify the service with `docker compose ps`.
