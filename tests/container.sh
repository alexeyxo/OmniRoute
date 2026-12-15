#!/bin/sh
# Disposable project with an explicitly isolated volume. No external provider.
set -eu
cd "$(dirname "$0")/.."
: "${1:?Usage: tests/container.sh IMAGE}"
export OMNIROUTE_IMAGE="$1"
export COMPOSE_PROJECT_NAME="omniroute-ci-$(openssl rand -hex 6)"
export OMNIROUTE_VOLUME="${COMPOSE_PROJECT_NAME}_state"
export OMNIROUTE_PORT="${TEST_PORT:-45289}"
export INITIAL_PASSWORD=$(openssl rand -hex 32)
export JWT_SECRET=$(openssl rand -hex 32)
export STORAGE_ENCRYPTION_KEY=$(openssl rand -hex 32)
export API_KEY_SECRET=$(openssl rand -hex 32)
tmp=$(mktemp -d)
archive=
cleanup() {
  docker compose down -v
  [ -z "$archive" ] || rm -f "$archive"
  rm -rf "$tmp"
}
trap cleanup EXIT
base="http://127.0.0.1:$OMNIROUTE_PORT"
export DOMAIN=router.example.org
docker compose -f compose.yaml -f deploy/compose.tls.yaml config -q
docker compose up -d --wait --wait-timeout 90
docker compose exec -T omniroute sh -ec '
  test "$(id -u)" = 10001
  ! command -v node
  test -s "$DATA_DIR/storage.sqlite"
  test -s "$OMNIROUTE_UI/index.html"
'
curl -fsS "$base/api/health" >/dev/null
curl -fsS "$base/dashboard" | grep -q '<script'
for path in /api/settings /v1/models; do
  test "$(curl -sS -o /dev/null -w '%{http_code}' "$base$path")" = 401
done
login() {
  printf '{"password":"%s"}' "$INITIAL_PASSWORD" | curl -fsS -c "$tmp/session" \
    -H 'Content-Type: application/json' --data-binary @- "$base/api/auth/login" >/dev/null
}
login
curl -fsS -b "$tmp/session" -H 'Content-Type: application/json' \
  -d '{"name":"ci-restore-probe"}' "$base/api/keys" > /dev/null
if [ "${TEST_BROWSER:-0}" = 1 ]; then node frontend/ui/smoke.mjs; fi
archive=$(sh deploy/backup.sh)
docker compose stop omniroute
if sh deploy/restore.sh "$archive"; then echo 'Overwrote existing data' >&2; exit 1; fi
docker compose down -v
sh deploy/restore.sh "$archive"
docker compose up -d --wait --wait-timeout 90
login
curl -fsS -b "$tmp/session" "$base/api/keys" | grep -q 'ci-restore-probe'
echo "Container, dashboard, authentication and rollback checks passed"
