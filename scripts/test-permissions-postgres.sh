#!/bin/sh
# Run the permission tests that need PostgreSQL against a throwaway server.
set -eu

pg_bin=$(pg_config --bindir)
permissions_tmp=$(mktemp -d "${TMPDIR:-/tmp}/myko-permissions.XXXXXX")
cleanup() {
    "$pg_bin/pg_ctl" -D "$permissions_tmp/data" -m immediate -w stop >/dev/null 2>&1 || true
    rm -rf "$permissions_tmp"
}
trap cleanup EXIT HUP INT TERM

mkdir "$permissions_tmp/socket"
"$pg_bin/initdb" -D "$permissions_tmp/data" --username=postgres --auth=trust >"$permissions_tmp/init.log"
"$pg_bin/pg_ctl" -D "$permissions_tmp/data" -l "$permissions_tmp/postgres.log" \
    -o "-F -c listen_addresses= -k $permissions_tmp/socket" -w start
export MYKO_PERMISSIONS_TEST_POSTGRES="postgresql://postgres@localhost/postgres?host=$permissions_tmp/socket"
export RUST_TEST_THREADS=1
cargo test --locked --jobs 4 -p myko-permissions --test shared_postgres "$@" -- --ignored --test-threads=1
