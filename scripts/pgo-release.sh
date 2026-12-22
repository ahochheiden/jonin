#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  scripts/pgo-release.sh instrument
  scripts/pgo-release.sh train [--objdir <path>] [--ninja-path <path>] [--passes <n>]
  scripts/pgo-release.sh optimize
  scripts/pgo-release.sh all [train options]

Steps:
  instrument   Build jonin with -Cprofile-generate, and bench-compare without it
  train        Run bench-compare with the instrumented jonin, and a dry run in --objdir
  optimize     Merge the profiles and build jonin with -Cprofile-use
  all          instrument, train and optimize in one go

Any other run of the instrumented jonin between instrument and optimize adds
to the profile, for example a full build with NINJA set to that binary.

Options:
  --objdir       Configured build directory whose build.ninja the dry run loads
  --ninja-path   Reference ninja binary for bench-compare
  --passes       bench-compare passes (default: 3)
EOF
}

STEP="${1:-}"
[[ $# -gt 0 ]] && shift
OBJDIR=""
NINJA_PATH=""
PASSES="3"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --objdir)
      OBJDIR="${2:-}"
      shift 2
      ;;
    --ninja-path)
      NINJA_PATH="${2:-}"
      shift 2
      ;;
    --passes)
      PASSES="${2:-}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage
      exit 2
      ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if command -v cygpath >/dev/null; then
  REPO_ROOT="$(cygpath -m "$REPO_ROOT")"
fi
cd "$REPO_ROOT"

GEN_DIR="$REPO_ROOT/target/pgo-gen"
BENCH_DIR="$REPO_ROOT/target/pgo-bench"
USE_DIR="$REPO_ROOT/target/pgo-use"
PROFRAW_DIR="$REPO_ROOT/target/pgo-profraw"
PROFDATA="$REPO_ROOT/target/pgo-data/merged.profdata"
EXE=""
if [[ "${OS:-}" == "Windows_NT" ]]; then
  EXE=".exe"
fi

HOST_TRIPLE="$(rustc -vV | awk -F': ' '/^host:/ {print $2}')"
TARGET_RUSTFLAGS="CARGO_TARGET_$(echo "$HOST_TRIPLE" | tr 'a-z-' 'A-Z_')_RUSTFLAGS"

instrument() {
  echo "Building instrumented binaries (-Cprofile-generate)..."
  mkdir -p "$PROFRAW_DIR"
  CARGO_TARGET_DIR="$GEN_DIR" env "$TARGET_RUSTFLAGS=-Cprofile-generate=$PROFRAW_DIR" \
    cargo build --release -p jonin
  CARGO_TARGET_DIR="$BENCH_DIR" cargo build --release -p bench-compare
  rm -f "$PROFRAW_DIR"/*.profraw
  echo "  Instrumented jonin: $GEN_DIR/release/jonin$EXE"
  echo "  Raw profiles: $PROFRAW_DIR"
}

train() {
  local jonin="$GEN_DIR/release/jonin$EXE"
  if [[ ! -f "$jonin" ]]; then
    echo "No instrumented jonin at $jonin, run the instrument step first." >&2
    exit 1
  fi
  echo "Running the profiling workload..."
  local bench_args=(--jonin-path "$jonin" --passes "$PASSES")
  if [[ -n "$NINJA_PATH" ]]; then
    bench_args+=(--ninja-path "$NINJA_PATH")
  fi
  "$BENCH_DIR/release/bench-compare$EXE" "${bench_args[@]}"
  if [[ -n "$OBJDIR" ]]; then
    "$jonin" -C "$OBJDIR" -n > /dev/null
  fi
}

optimize() {
  echo "Merging profile data..."
  local profdata_tool
  profdata_tool="$(rustc --print sysroot)/lib/rustlib/$HOST_TRIPLE/bin/llvm-profdata$EXE"
  if [[ ! -f "$profdata_tool" ]]; then
    echo "llvm-profdata not found at $profdata_tool, add the llvm-tools rustup component." >&2
    exit 1
  fi
  if ! compgen -G "$PROFRAW_DIR/*.profraw" > /dev/null; then
    echo "No raw profiles in $PROFRAW_DIR, run the train step first." >&2
    exit 1
  fi
  mkdir -p "$(dirname "$PROFDATA")"
  "$profdata_tool" merge -o "$PROFDATA" "$PROFRAW_DIR"/*.profraw

  echo "Building the optimized binary (-Cprofile-use)..."
  CARGO_TARGET_DIR="$USE_DIR" env "$TARGET_RUSTFLAGS=-Cprofile-use=$PROFDATA -Cllvm-args=-pgo-warn-missing-function" \
    cargo build --release -p jonin
  echo "  Profile data: $PROFDATA"
  echo "  Optimized jonin: $USE_DIR/release/jonin$EXE"
}

case "$STEP" in
  instrument) instrument ;;
  train) train ;;
  optimize) optimize ;;
  all)
    instrument
    train
    optimize
    ;;
  *)
    usage
    exit 2
    ;;
esac
