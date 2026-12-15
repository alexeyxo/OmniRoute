# Operating OmniRoute on a VPS

Run commands from the root of your `main` checkout. Restrict access to `.env` and backups to operators. See [environment variables](environment.md) and [first-time setup](../README.md#quick-start-on-a-vps).

## Build the image

Docker builds the dashboard and server in separate stages. The final image runs Rust as UID 10001. Compose mounts a read-only root filesystem, a named volume for persistent state and a tmpfs for temporary files. Run only one server per data volume.

```sh
docker build --pull -t omniroute:local .
```

Set `OMNIROUTE_IMAGE=omniroute:local` in `.env`. To transfer a local build between machines with the same architecture, run `docker save omniroute:local | gzip > /tmp/omniroute.tar.gz` on the build host. Transfer the archive to the VPS and run `docker load -i /tmp/omniroute.tar.gz`. On a fresh installation, run `docker compose up -d --wait`. For a migration, import the database first.

## Find the initial password after a restart

For an installation created with `sh deploy/init.sh`, the initial password lives in the private `.env` file next to `compose.yaml` on the VPS. Stopping, deleting or recreating the container leaves that file in place. To view only the initial password, run this in a private terminal from the project directory.

```sh
grep '^INITIAL_PASSWORD=' .env
```

If you supplied the password through another environment file or a secret manager, check that source instead. A running container can show the initial value it received with `docker compose exec -T omniroute printenv INITIAL_PASSWORD`. Keep the output private.

If you changed the password in the dashboard, use the new password. The server verifies it against a bcrypt hash stored in the persistent database. Updating `INITIAL_PASSWORD` cannot override an existing hash or reveal the changed password.

When restarting the same installation, reuse the existing file and volume. If `.env` was lost, restore its protected backup before recreating the container. Generating new secrets can make existing encrypted provider credentials unreadable.

## Domain and HTTPS

Point the domain's A record and, if applicable, AAAA record at the VPS. Allow inbound ports 80 and 443 and keep the application port bound to loopback. Set `DOMAIN=router.example.org` in `.env`, replacing the example with your hostname. Caddy handles TLS, forwards streaming responses and stores certificates in separate volumes.

```sh
export COMPOSE_FILE=compose.yaml:deploy/compose.tls.yaml
docker compose config -q
docker compose up -d --wait
docker compose logs --tail=50 caddy
curl -fsS https://router.example.org/api/health
```

On Linux, save `COMPOSE_FILE=compose.yaml:deploy/compose.tls.yaml` in `.env` so subsequent commands, backups and upgrades use the same configuration. Access the dashboard over HTTPS. Verify sign-in, provider connectivity, an authenticated `/v1/models` request and a streaming request to your chosen model.

## Migrate from TypeScript 3.8.56

The importer requires the exact 271-entry migration history from the reference version. It stops if the schema history differs. Rehearse the migration on a copy. Keep the old build, configuration, keys and complete data directory for rollback.

The snapshot includes the SQLite contents, including provider connections, API keys, settings and financial history. Check external files, attachments and separately deployed services independently.

### 1. Create a consistent snapshot

Stop incoming writes and shut down the TypeScript server. On the original host, use `sqlite3` to produce a standalone snapshot that includes committed WAL data. Replace the source path with the actual database path.

```sh
umask 077
sqlite3 -readonly /path/to/storage.sqlite ".backup 'snapshot.sqlite'"
sqlite3 -readonly snapshot.sqlite 'PRAGMA integrity_check;'
```

### 2. Prepare the destination

Check that the result is `ok`. Transfer the snapshot over a secure channel. In the new checkout, run `sh deploy/init.sh` once. Restore the original `STORAGE_ENCRYPTION_KEY`, `API_KEY_SECRET` and `JWT_SECRET` in `.env`. Supply an appropriate `INITIAL_PASSWORD`. Recover the actual values used by the previous installation, including any automatically generated secrets. Check the [minimum lengths](environment.md).

Select a new volume, for example `OMNIROUTE_VOLUME=omniroute_import_01`. Leave the new service stopped until the import succeeds.

### 3. Import the snapshot

Skip the pull step if you built the image locally.

```sh
docker compose pull omniroute
docker compose run --rm -T --no-deps omniroute --import-typescript - < snapshot.sqlite
```

The importer works on a private copy. It saves the old migration history in `typescript_migrations`, checks database integrity and foreign keys, then moves the verified directory into place. It refuses to overwrite an existing `data` directory. Choose a fresh volume if needed.

If decryption fails, check the original storage key. The importer tests encrypted provider and client key fields when present. If no such fields exist, a successful import cannot confirm the encryption key.

### 4. Verify before switching clients

Wait for `Verified TypeScript 3.8.56 import` before starting the service.

```sh
docker compose up -d --wait
docker compose ps
curl -fsS http://127.0.0.1:20128/api/health
```

Compare provider counts, active keys and total costs with the original dashboard. Use an existing client key to request `/v1/models` and make a test call to a provider.

To roll back to TypeScript, stop Rust, restore the previous client endpoint and restart the previous build with its original data directory. Writes made after switching remain in the new volume. There is no automatic reverse synchronization.

## Backup and upgrade

The archive contains sensitive data from `DATA_DIR`. Check available disk space and keep an encrypted copy off the VPS. Save `.env`, Compose files and the exact previous image version separately. The backup script stops the server while it copies the data and restarts it if it was running.

```sh
docker compose images
docker inspect --format '{{.Image}}' "$(docker compose ps -q omniroute)"
docker image inspect --format '{{json .RepoDigests}}' "$(docker compose images -q omniroute)"
sh deploy/backup.sh
```

Before an upgrade, drain incoming requests and leave the server stopped until you start the new version. If the current image is a local build without a registry digest, give its ID a separate tag first with `docker tag <ID> omniroute:previous`. Keep the old image until verification is complete.

```sh
docker compose stop omniroute
sh deploy/backup.sh
```

Record the archive path. Set `OMNIROUTE_IMAGE=ghcr.io/alexeyxo/omniroute@sha256:<digest>` in `.env` using the new digest. Review the Compose file and environment variables for the new version.

```sh
docker compose pull omniroute
docker compose up -d --wait
docker compose logs --tail=50 omniroute
docker stats --no-stream
df -h
```

## Roll back a Rust deployment

Stop the application with `docker compose stop omniroute`. Restore the previous configuration, secrets and `OMNIROUTE_IMAGE`. Choose a **new** volume name such as `OMNIROUTE_VOLUME=omniroute_restore_01` to preserve the upgraded database for investigation. Only use a trusted archive created before the upgrade.

```sh
sh deploy/restore.sh backups/omniroute-YYYYMMDDTHHMMSSZ.tar.gz
docker compose up -d --wait
docker compose ps
```

Check the dashboard, client keys and costs against the snapshot. Keep older binaries away from newer schemas. Avoid `docker compose down -v` during upgrades because it removes project volumes.

## Publishing

[GitHub Actions](../.github/workflows/release.yml) checks pull requests targeting `main`. Pushes to `main` and version tags such as `v1.2.3` run tests, build Linux amd64 and arm64 images and publish a combined manifest to GHCR. Each build also gets a `sha-<full commit SHA>` tag. You can start a run manually from Actions.

For a fork, enable Actions, allow the workflow token to write packages and verify that package visibility permits the intended hosts to pull the image. For private packages, run `docker login ghcr.io` on the VPS with package read access. Publishing an image leaves running VPS containers unchanged.
