#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
umask 077
command -v openssl >/dev/null
tmp=$(mktemp ./.env.XXXXXX)
trap 'rm -f "$tmp"' EXIT
while IFS= read -r line; do
  case "$line" in
    INITIAL_PASSWORD=|JWT_SECRET=|STORAGE_ENCRYPTION_KEY=|API_KEY_SECRET=)
      secret=$(openssl rand -hex 32)
      printf '%s%s\n' "$line" "$secret" ;;
    *) printf '%s\n' "$line" ;;
  esac
done < .env.example > "$tmp"
ln "$tmp" .env || { echo 'Refusing to replace an existing .env' >&2; exit 1; }
echo 'Created .env. Save a secure copy before starting.'
