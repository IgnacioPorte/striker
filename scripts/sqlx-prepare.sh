#!/usr/bin/env bash
# Regenerates sqlx's offline query data after a query or migration changed, so `cargo clippy` and
# `cargo test` need no database; commit the result.
#
#   scripts/sqlx-prepare.sh            both crates
#   scripts/sqlx-prepare.sh maker      crates/maker/.sqlx: a scratch SQLite database (sqlite3 CLI)
#   scripts/sqlx-prepare.sh striker    crates/striker/.sqlx: a throwaway Postgres in Docker
#
# Each builds a scratch database from the crate's migrations and has sqlx's macros describe every
# query against it.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
container=""
cleanup() {
  if [ -n "$container" ]; then docker rm -f "$container" > /dev/null 2>&1 || true; fi
  rm -rf "$tmp"
}
trap cleanup EXIT
# The same Postgres the harness runs (harness/env.ts).
POSTGRES_IMAGE="postgres:17.11-alpine"

# A clean build of the crate, so every query! macro runs and writes its file.
describe() {
  local crate="$1" dir="$2" url="$3"
  shift 3
  rm -rf "$root/$dir/.sqlx"
  mkdir -p "$root/$dir/.sqlx"
  DATABASE_URL="$url" SQLX_OFFLINE=false \
    SQLX_OFFLINE_DIR="$root/$dir/.sqlx" CARGO_TARGET_DIR="$tmp/target-$crate" \
    cargo check --manifest-path "$root/Cargo.toml" -p "$crate" --all-targets "$@" --quiet
  ls "$root/$dir/.sqlx"
}

maker() {
  for m in "$root"/crates/maker/migrations/*.sql; do
    sqlite3 "$tmp/prepare.sqlite" < "$m"
  done
  describe striker-maker crates/maker "sqlite://$tmp/prepare.sqlite"
}

striker() {
  container="striker-sqlx-prepare-$$"
  docker run -d --rm --name "$container" -e POSTGRES_PASSWORD=prepare -p 127.0.0.1::5432 \
    --tmpfs /var/lib/postgresql/data "$POSTGRES_IMAGE" > /dev/null
  for _ in $(seq 1 60); do
    if docker exec "$container" pg_isready -U postgres -h 127.0.0.1 > /dev/null 2>&1; then break; fi
    sleep 0.5
  done
  for m in "$root"/crates/striker/migrations/*.sql; do
    docker exec -i "$container" psql -q -v ON_ERROR_STOP=1 -U postgres < "$m"
  done
  local port
  port="$(docker port "$container" 5432/tcp | head -n1 | sed 's/.*://')"
  describe striker crates/striker "postgres://postgres:prepare@127.0.0.1:$port/postgres" \
    --features misbehave
}

case "${1:-all}" in
  maker) maker ;;
  striker) striker ;;
  all)
    maker
    striker
    ;;
  *)
    echo "usage: $0 [maker|striker]" >&2
    exit 2
    ;;
esac
