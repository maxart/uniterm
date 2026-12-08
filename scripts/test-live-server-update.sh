#!/bin/sh
# Qualify the public updater against an independently linked installation.
# The installed image has a public release stamp. An untagged fixture checkout
# supplies a distinct serving build even when qualifying a real release tag.
set -eu
root=$(git rev-parse --show-toplevel)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
mkdir "$scratch/source" "$scratch/bin"
git -C "$root" archive --output="$scratch/source.tar" HEAD
tar -xf "$scratch/source.tar" -C "$scratch/source"
# Qualify tracked working-tree changes as well, so a release-stamped updater
# can be exercised against a stale server before the change is committed.
git -C "$root" diff --binary HEAD > "$scratch/changes.patch"
if [ -s "$scratch/changes.patch" ]; then
    git -C "$scratch/source" apply "$scratch/changes.patch"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
# The shared Cargo target may contain a stamp from a previous fixture.
touch "$scratch/source/crates/uniterm-proto/build.rs"
(cd "$scratch/source" && cargo build --locked -p uniterm-cli --bins)
(cd "$scratch/source" && cargo test --locked -p uniterm-cli --test live_server_update full_source_hard_limit_serves_inventory_control_and_live_update -- --exact)
for name in uniterm ut; do
    cp "$CARGO_TARGET_DIR/debug/$name" "$scratch/bin/$name"
    strip "$scratch/bin/$name"
    if [ "$(uname -s)" = Darwin ]; then
        codesign --force --sign - "$scratch/bin/$name"
    fi
done
mv "$scratch/source" "$scratch/incumbent"
cd "$scratch/incumbent"
git init -q
git -c user.name=Uniterm -c user.email=fixture@localhost -c commit.gpgsign=false commit -q --allow-empty -m "Untagged serving image"
# The first build ran without Git, so Cargo did not register a ref to watch.
# Invalidate its cached stamp now that the fixture has an untagged commit.
touch crates/uniterm-proto/build.rs
UNITERM_TEST_RELEASE_DIR="$scratch/bin" cargo test --locked -p uniterm-cli --test live_server_update public_update_verifies_the_installed_pair_before_switching_engines -- --exact --ignored --nocapture

# Exercise the actual older sender as well as the independently stamped build.
if [ -n "${UNITERM_QUALIFY_LEGACY_HANDOFF:-}" ]; then
    sh "$root/scripts/test-legacy-live-update.sh" "$scratch/bin"
fi
