#!/bin/sh
# Accept only trusted archives created by backup.sh.
set -eu
[ "$#" = 1 ] || { echo "Usage: $0 backup.tar.gz" >&2; exit 2; }
exec 3< "$1"
cd "$(dirname "$0")/.."
running=$(docker compose ps --status running -q omniroute)
[ -z "$running" ] || { echo 'Stop omniroute before restoring' >&2; exit 1; }
docker compose run --rm -T --no-deps --entrypoint sh omniroute -ec '
  cd /var/lib/omniroute
  test ! -e data || { echo "Select a fresh OMNIROUTE_VOLUME" >&2; exit 1; }
  dir=$(mktemp -d .restore.XXXXXXXX)
  trap "rm -rf $dir" EXIT
  tar --no-same-owner -xzf - -C "$dir"
  test -s "$dir/data/storage.sqlite"
  mv "$dir/data" data
' <&3
echo "Restored. Check the image and secrets before docker compose up."
