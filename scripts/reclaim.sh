#!/usr/bin/env bash
# Reclaim disk space used by Rust builds (docs/design.md §10b).
# Default: conservative (release artifacts, stale incremental cache, sweep).
# --full: `cargo clean` everything under target/ (debug + every target triple);
#         no build/test artifact survives.
# --docker: delete every container, image, volume, network and build-cache entry of the local
#           Docker engine. On Linux/macOS the engine's data dir is on the host filesystem, so
#           pruning does return the space (unlike Kiri's WSL vhdx on Windows, where only
#           recreating the vhdx shrinks it: scripts/kiri_reclaim.ps1).
# --dry-run: report sizes and the plan, change nothing.
set -euo pipefail

full=0
docker_clean=0
dry_run=0
for arg in "$@"; do
  case "$arg" in
    --full) full=1 ;;
    --docker) docker_clean=1 ;;
    --dry-run) dry_run=1 ;;
    -h|--help)
      sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      echo "usage: reclaim.sh [--full] [--docker] [--dry-run]"
      exit 0
      ;;
    *) echo "usage: reclaim.sh [--full] [--docker] [--dry-run]" >&2; exit 2 ;;
  esac
done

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

engine_up() { docker version --format '{{.Server.Version}}' >/dev/null 2>&1; }

# Docker engine: containers first, then everything that becomes unreferenced behind them.
docker_reclaim() {
  if ! command -v docker >/dev/null 2>&1; then
    echo "docker CLI not found; skipping Docker reclaim." >&2
    return 0
  fi
  if ! engine_up; then
    echo "Docker engine not reachable; skipping Docker reclaim." >&2
    return 0
  fi

  echo "docker system df (before prune):"
  docker system df

  # `[ -n "$ids" ] && docker ...` would trip `set -e` when the list is empty, hence if/fi.
  local ids
  ids=$(docker ps -aq)
  if [ -n "$ids" ]; then docker rm -f $ids >/dev/null; fi
  ids=$(docker images -q)
  if [ -n "$ids" ]; then docker rmi -f $ids >/dev/null; fi
  ids=$(docker volume ls -q)
  if [ -n "$ids" ]; then docker volume rm $ids >/dev/null; fi
  # An engine without buildkitd (Kiri) answers "ERROR: driver not running"; the cache is gone with
  # the distro/engine data anyway, so a failure here is not a reason to abort the cleanup.
  docker builder prune -a -f >/dev/null 2>&1 || true
  docker network prune -f >/dev/null
  docker system prune -a --volumes -f >/dev/null

  echo "docker system df (after prune):"
  docker system df

  # The engine's on-disk footprint, so the freed amount is visible on the host.
  local root_dir
  root_dir=$(docker info --format '{{.DockerRootDir}}' 2>/dev/null)
  if [ -n "$root_dir" ] && [ -d "$root_dir" ]; then
    echo "docker root $root_dir: $(fmt_kib "$(du -sk "$root_dir" 2>/dev/null | cut -f1)")"
    df -h "$root_dir" | tail -1 | sed 's/^/filesystem: /'
  elif [ -n "$root_dir" ]; then
    # A WSL-hosted engine (Kiri) reports a path inside its distro: pruning only frees space in the
    # guest there, and the vhdx is reclaimed by scripts/kiri_reclaim.ps1.
    echo "docker root $root_dir is inside the distro, not on this filesystem: see scripts/kiri_reclaim.ps1"
  fi
}

if [ "$dry_run" -eq 1 ]; then
  echo "DryRun: plan only, nothing is deleted."
  echo "target/: $(fmt_kib "$(dir_kib "$target")") -> $(
    if [ "$full" -eq 1 ]; then echo 'cargo clean (everything)';
    else echo 'cargo clean --release, drop debug/incremental, sweep --time 3, clean if > 5 GiB'; fi)"
  if [ "$docker_clean" -eq 1 ] && command -v docker >/dev/null 2>&1 && engine_up; then
    echo "docker: $(docker system df | tr '\n' ' | ')"
  else
    echo 'docker: not requested (add --docker).'
  fi
  exit 0
fi

# 1. Size before.
before=$(dir_kib "$target")
echo "target/ before: $(fmt_kib "$before")"

if [ -d "$target" ]; then
  if [ "$full" -eq 1 ]; then
    # 2. Everything under target/, debug and every target triple.
    cargo clean
  else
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
fi

# 7. Size after and freed amount.
after=$(dir_kib "$target")
echo "target/ after:  $(fmt_kib "$after")"
echo "freed:          $(fmt_kib $((before - after)))"

# 8. Docker engine artifacts.
if [ "$docker_clean" -eq 1 ]; then
  docker_reclaim
fi
