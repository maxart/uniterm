#!/bin/sh
# Exercise the exact candidate executable pair against a published old server.
set -eu
pair=$(CDPATH='' cd -- "${1:?provide the directory containing uniterm and ut}" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) asset=uniterm-macos-arm64; digest=cb48c6d3577cf186a448ac86a1aa6893afd01fba94f3bc07c8807d6ce3016bc3 ;;
    Linux-x86_64) asset=uniterm-linux-x86_64; digest=92dd9e38fb8a20c093839184f62dec0725b1eb33f62611be5b885691110b2990 ;;
    *) echo "unqualified legacy handoff host" >&2; exit 1 ;;
esac
curl -fsSL --retry 3 "https://github.com/maxart/uniterm/releases/download/v1.2.33/$asset" -o "$scratch/$asset"
(cd "$scratch" && printf '%s  %s\n' "$digest" "$asset" | shasum -a 256 -c -)
chmod 755 "$scratch/$asset"
for attempt in 1 2 3; do
    echo "Live upgrade from the published v1.2.33 server $attempt/3"
    if [ "$attempt" = 3 ]; then export UNITERM_TEST_INCIDENT_SCALE=1; fi
    UNITERM_TEST_LEGACY_SERVER="$scratch/$asset" UNITERM_TEST_RELEASE_DIR="$pair" cargo test --locked -p uniterm-cli --test live_server_update public_update_verifies_the_installed_pair_before_switching_engines -- --exact --ignored --nocapture
done
