#!/bin/sh
# Archive a quiescent store. Preserve the previous running/stopped state.
set -eu
cd "$(dirname "$0")/.."
umask 077
mkdir -p backups
tmp=$(mktemp backups/.snapshot.XXXXXXXX)
name="backups/omniroute-$(date -u +%Y%m%dT%H%M%SZ).tar.gz"
restart=0
cleanup() {
  rm -f "$tmp"
  if [ "$restart" = 1 ]; then docker compose start omniroute >&2; fi
}
trap cleanup EXIT
running=$(docker compose ps --status running -q omniroute)
if [ -n "$running" ]; then
  docker compose stop omniroute >&2
  restart=1
fi
docker compose run --rm -T --no-deps --entrypoint tar omniroute \
  -C /var/lib/omniroute -czf - data > "$tmp"
tar -tzf "$tmp" > /dev/null
tar -tzf "$tmp" | grep -qx 'data/storage.sqlite'
ln "$tmp" "$name"
printf '%s\n' "$name"
