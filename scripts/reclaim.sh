#!/usr/bin/env bash
# Reclaim disk space used by Rust builds (docs/design.md §10b).
# Default: conservative (release artifacts, stale incremental cache, sweep).
# --full: `cargo clean` everything under target/ (debug + every target triple);
#         no build/test artifact survives.
set -euo pipefail

full=0
case "${1:-}" in
  --full) full=1 ;;
  "") ;;
  *) echo "usage: reclaim.sh [--full]" >&2; exit 2 ;;
esac

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

if ! command -v cargo >/dev/null 2>&1 && [ -d "$HOME/.cargo/bin" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

target="$root/target"
limit_kib=$((5 * 1024 * 1024))

dir_kib() {
  if [ -d "$1" ]; then du -sk "$1" | cut -f1; else echo 0; fi
}

fmt_kib() {
  awk -v k="$1" 'BEGIN { if (k >= 1048576) printf "%.2f GiB", k / 1048576; else printf "%.2f MiB", k / 1024 }'
}

# 1. Size before.
before=$(dir_kib "$target")
echo "target/ before: $(fmt_kib "$before")"

if [ -d "$target" ]; then
  if [ "$full" -eq 1 ]; then
    cargo clean
    # Temp dirs left by integration tests.
    find "${TMPDIR:-/tmp}" -maxdepth 1 -type d -name 's3ops-test-*' -exec rm -rf {} + 2>/dev/null || true
    after=$(dir_kib "$target")
    echo "target/ after:  $(fmt_kib "$after")"
    echo "freed:          $(fmt_kib $((before - after)))"
    exit 0
  fi

  # 2. Release artifacts are only needed at milestone end.
  cargo clean --release

  # 3. Incremental caches (no .pdb files on Linux/macOS).
  rm -rf "$target/debug/incremental"

  # 4. Artifacts untouched for 3 days, when cargo-sweep is installed.
  if cargo --list | grep -qE '^\s+sweep\b'; then
    cargo sweep --time 3
  fi

  # 5. Still too big: drop everything.
  if [ "$(dir_kib "$target")" -gt "$limit_kib" ]; then
    cargo clean
  fi
fi

# 6. Temp dirs left by integration tests.
find "${TMPDIR:-/tmp}" -maxdepth 1 -type d -name 's3ops-test-*' -exec rm -rf {} + 2>/dev/null || true

# 7. Size after and freed amount.
after=$(dir_kib "$target")
echo "target/ after:  $(fmt_kib "$after")"
echo "freed:          $(fmt_kib $((before - after)))"
