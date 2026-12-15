#!/bin/sh
# Rust cloud-build & local-test dev loop driver.
# POSIX sh (dash) compatible; `set -u` is required by the repo's shell lint.
set -eu

ROOT=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
cd "$ROOT"

REPO=${GH_REPO:-AngelSnow1129/RustCode}
BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo dev)
LOG_DIR="$ROOT/.local-logs"
mkdir -p "$LOG_DIR"

case "${1:-}" in
  precheck)
    # Local gate. CI runs the same checks; never push before this passes.
    echo "[precheck] cargo fmt --all -- --check"
    cargo fmt --all -- --check
    echo "[precheck] cargo clippy --workspace --all-targets -- -D warnings"
    cargo clippy --workspace --all-targets -- -D warnings
    echo "[precheck] cargo check --workspace --all-targets"
    cargo check --workspace --all-targets
    echo "[precheck] OK"
    ;;

  watch)
    run_id=$(gh run list --repo "$REPO" --branch "$BRANCH" --limit 1 \
      --json databaseId --jq '.[0].databaseId')
    if [ -z "$run_id" ] || [ "$run_id" = "null" ]; then
      echo "[watch] no GitHub Actions run found for branch $BRANCH" >&2
      exit 1
    fi
    echo "[watch] run $run_id ($BRANCH)"
    log="$LOG_DIR/watch_${run_id}.log"
    set +e
    gh run watch "$run_id" --repo "$REPO" --exit-status --interval 10 2>&1 | tee "$log"
    code=$?
    set -e
    if [ "$code" -ne 0 ]; then
      echo "[watch] FAILED (exit $code). Structured failure tail:" >&2
      gh run view "$run_id" --repo "$REPO" --log-failed 2>/dev/null | tail -200 >&2
      echo "[watch] full log: $log" >&2
      exit "$code"
    fi
    echo "[watch] OK"
    ;;

  fetch_run)
    artifact=${2:-dev-latest}
    bin_name=${3:-rustcode}
    timeout_s=${4:-60}
    shift 4 2>/dev/null || true
    run_id=$(gh run list --repo "$REPO" --workflow build-loop.yml \
      --branch "$BRANCH" --status success --limit 1 \
      --json databaseId --jq '.[0].databaseId')
    if [ -z "$run_id" ] || [ "$run_id" = "null" ]; then
      echo "[fetch_run] no successful build-loop run found for branch $BRANCH" >&2
      exit 1
    fi
    out_dir="$LOG_DIR/artifacts/$artifact"
    # Re-runs must not fail on a leftover binary from a previous artifact.
    rm -rf "$out_dir"
    mkdir -p "$out_dir"
    echo "[fetch_run] downloading artifact '$artifact' from run $run_id"
    gh run download "$run_id" --repo "$REPO" -n "$artifact" -D "$out_dir"
    bin_path=$(find "$out_dir" -type f -name "$bin_name" | head -1)
    if [ -z "$bin_path" ]; then
      echo "[fetch_run] binary '$bin_name' not found in $out_dir" >&2
      exit 1
    fi
    chmod +x "$bin_path"
    log="$LOG_DIR/run_$(date +%Y%m%d_%H%M%S).log"
    started=$(date +%s)
    set +e
    RUST_LOG=debug RUST_BACKTRACE=1 timeout "$timeout_s" "$bin_path" "$@" >"$log" 2>&1
    code=$?
    set -e
    elapsed=$(( $(date +%s) - started ))
    echo "[fetch_run] exit=$code elapsed=${elapsed}s log=$log"
    echo "[fetch_run] error summary:"
    grep -iE 'PANIC|ERROR|error:|failed' "$log" | tail -20 || true
    echo "[fetch_run] log tail:"
    tail -40 "$log"
    exit "$code"
    ;;

  *)
    echo "usage: $0 {precheck|watch|fetch_run <artifact> <bin> <timeout> [args...]}" >&2
    exit 2
    ;;
esac
