#!/bin/sh
# Cargo RUSTC_WRAPPER for scripts/run-cov.sh:
# Instruments workspace crates and test/generated executables with LLVM source
# coverage while leaving third-party registry, git, and vendored dependencies
# uninstrumented. This shrinks test binaries, .profraw output, grcov runtime,
# and per-test coverage-graph exports without changing workspace line coverage.
set -eu

rustc="$1"
shift

src=""
has_instrument=0
for arg in "$@"; do
  case "$arg" in
    -Cinstrument-coverage|instrument-coverage)
      has_instrument=1
      ;;
    -*)
      ;;
    *.rs)
      src="$arg"
      ;;
  esac
done

instrument=0
if [ -n "$src" ] && [ "$has_instrument" -eq 0 ]; then
  case "$src" in
    /*) full="$src" ;;
    *) full="$PWD/$src" ;;
  esac
  case "$full" in
    */registry/src/*|*/git/checkouts/*|*/vendor/*|/nix/store/*)
      instrument=0
      ;;
    *)
      instrument=1
      ;;
  esac
fi

if [ -n "${MF_COVERAGE_INNER_RUSTC_WRAPPER:-}" ]; then
  if [ "$instrument" -eq 1 ]; then
    exec "$MF_COVERAGE_INNER_RUSTC_WRAPPER" "$rustc" "$@" -Cinstrument-coverage
  else
    exec "$MF_COVERAGE_INNER_RUSTC_WRAPPER" "$rustc" "$@"
  fi
fi

if [ "$instrument" -eq 1 ]; then
  exec "$rustc" "$@" -Cinstrument-coverage
else
  exec "$rustc" "$@"
fi
