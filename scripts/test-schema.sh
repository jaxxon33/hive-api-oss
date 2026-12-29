#!/usr/bin/env bash
# Run tests/schema.rs against a scratch database migrated with the relay's own
# migrations. Do this against each new Block relay release before upgrading.
#
#   PGHOST=127.0.0.1 PGUSER=postgres PGPASSWORD=... \
#     scripts/test-schema.sh /path/to/relay/migrations
#
# The role needs CREATEDB. Each migration runs in its own transaction, as the
# relay's sqlx migrator does. The scratch database is dropped afterwards.
set -euo pipefail

migrations="${1:?usage: $0 <relay migrations dir>}"
: "${PGUSER:?set PGUSER (and PGHOST/PGPASSWORD as needed)}"
host="${PGHOST:-127.0.0.1}"
port="${PGPORT:-5432}"
db="hive_schema_test_$$"

createdb "$db"
trap 'dropdb --if-exists "$db"' EXIT

for file in $(ls "$migrations"/*.sql | sort); do
  psql -v ON_ERROR_STOP=1 -q -1 -d "$db" -f "$file" >/dev/null
done

export DATABASE_URL="postgres://${PGUSER}:${PGPASSWORD:-}@${host}:${port}/${db}"
cargo test --test schema --test startup_schema -- --nocapture
