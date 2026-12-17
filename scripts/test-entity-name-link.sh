#!/bin/sh
# Compile the real integration test with one extra, colliding entity.
# A normal compiler error must not count as a successful link check.
set -eu
log=$(mktemp)
trap 'rm -f "$log"' EXIT
if cargo rustc --locked -p myko --features ci --test wire_same_name_items --profile test -- --cfg myko_link_collision >"$log" 2>&1; then
    echo "The linker accepted a duplicate Myko Client entity" >&2
    exit 1
fi
if ! grep -E '(duplicate symbol|multiple definition|already defined).*__myko_entity_Client|__myko_entity_Client.*(already defined|multiple definition)' "$log"; then
    cat "$log" >&2
    exit 1
fi
