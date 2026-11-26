#!/usr/bin/env bash
# Build with the same dev/debug=0 profile as the local release artifacts.
set -euo pipefail
umask 077
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
task_root=${RELAY_BUILD_ROOT:-$HOME/tmp/relay-local-build}
mkdir -p "$task_root"/{cargo-home,build-target,test-target,temp,test-homes,logs}
export RELAY_BUILD_ROOT="$task_root"
export CARGO_HOME="$task_root/cargo-home" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export TMPDIR="$task_root/temp" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_PROFILE_DEV_DEBUG=0 RUST_MIN_STACK=16777216
export AGENT_RELAY_PROBE_VERSION="${AGENT_RELAY_PROBE_VERSION:-18.16.1+mar.3}"
cd "$repo"
case ${1:-build} in
  build)
    export CARGO_TARGET_DIR="$task_root/build-target" CARGO_INCREMENTAL=1
    exec cargo build --manifest-path crates/relay-node/Cargo.toml --locked --bin agent-relay-node
    ;;
  test)
    shift
    export CARGO_TARGET_DIR="$task_root/test-target" CARGO_INCREMENTAL=0
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="python3 $repo/scripts/local-test-runner.py"
    exec cargo test --manifest-path crates/relay-node/Cargo.toml --locked --no-fail-fast "$@" -- --test-threads=4
    ;;
  *) echo 'usage: bash scripts/build-mar-local.sh [build|test [cargo test options]]' >&2; exit 2 ;;
esac
