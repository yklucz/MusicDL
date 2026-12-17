#!/usr/bin/env bash
set -euo pipefail
musicdl_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
musicdl_read_only=0
for arg in "$@"; do
  case "$arg" in
    --help|-h)
      cat <<'HELP'
MusicDL installer: bash ./install.sh [--check | --dry-run] [--no-system]
--check / --dry-run  Check an existing native build and tools without installing.
--no-system          Allow isolated setup and refuse system package changes.
Setup builds MusicDL with Rust, provisions official media tools and registers musicdl.
A missing system dependency needs the user's approval before package installation.
HELP
      exit 0 ;;
    --check|--dry-run) musicdl_read_only=1 ;;
    --no-system) ;;
    *) printf 'Unknown installer option: %s\nUse --help.\n' "$arg" >&2; exit 2 ;;
  esac
done
case "$(uname -s)" in
  Darwin) musicdl_os=apple-darwin ;;
  Linux) musicdl_os=unknown-linux-gnu ;;
  *) printf 'Use install.sh on macOS/Linux or install.ps1 on Windows.\n' >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64|aarch64) musicdl_cpu=aarch64 ;;
  x86_64|amd64) musicdl_cpu=x86_64 ;;
  *) printf 'MusicDL supports native ARM64 and x64 builds.\n' >&2; exit 1 ;;
esac
if [[ "$musicdl_os" == apple-darwin && "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" == 1 ]]; then
  musicdl_cpu=aarch64
fi
musicdl_target="$musicdl_cpu-$musicdl_os"
musicdl_build="$musicdl_root/target/$musicdl_target/release/musicdl"
if (( musicdl_read_only )); then
  for musicdl_bin in "$musicdl_build" "$musicdl_root/target/release/musicdl" "$musicdl_root/.tools/musicdl/bin/musicdl"; do
    if [[ -x "$musicdl_bin" ]]; then exec "$musicdl_bin" setup --root "$musicdl_root" "$@"; fi
  done
  printf 'A native MusicDL build is missing. Run bash ./install.sh first.\n' >&2
  exit 1
fi
if [[ "$musicdl_os" == apple-darwin ]]; then
  if ! xcode-select -p >/dev/null 2>&1; then
    printf 'Install Apple Command Line Tools with xcode-select --install, then rerun.\n' >&2
    exit 1
  fi
elif ! command -v cc >/dev/null 2>&1; then
  printf 'A C compiler/linker is needed for Rust and bundled SQLite. Install your distribution build tools, then rerun.\n' >&2
  exit 1
fi
musicdl_rust_ok() {
  command -v cargo >/dev/null 2>&1 && command -v rustc >/dev/null 2>&1 &&
    rustc -vV | awk -v target="$musicdl_target" '
      /^host: / { host = $2 }
      /^release: / { split($2, v, "."); compatible = v[1] > 1 || (v[1] == 1 && v[2] >= 97) }
      END { exit !(host == target && compatible) }
    '
}
if ! musicdl_rust_ok && [[ -x "$HOME/.cargo/bin/cargo" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi
if ! musicdl_rust_ok; then
  export CARGO_HOME="$musicdl_root/.tools/cargo"
  export RUSTUP_HOME="$musicdl_root/.tools/rustup"
  export PATH="$CARGO_HOME/bin:$PATH"
  if ! musicdl_rust_ok; then
    if [[ ! -t 0 || ! -t 1 ]]; then
      printf 'Native Rust 1.97+ is required. Run setup interactively to provision it, or use an existing Rust toolchain.\n' >&2
      exit 1
    fi
    printf 'Install the official native Rust toolchain into this checkout under .tools? [y/N] '
    read -r musicdl_reply
    case "$musicdl_reply" in y|Y|yes|YES|Yes) ;; *) exit 1 ;; esac
    musicdl_stage="$(mktemp -d "${TMPDIR:-/tmp}/musicdl-rustup.XXXXXX")"
    trap 'rm -rf -- "$musicdl_stage"' EXIT
    musicdl_url="https://static.rust-lang.org/rustup/dist/$musicdl_target/rustup-init"
    curl --proto '=https' --tlsv1.2 -fLsS "$musicdl_url.sha256" -o "$musicdl_stage/sha256"
    curl --proto '=https' --tlsv1.2 -fLsS "$musicdl_url" -o "$musicdl_stage/rustup-init"
    musicdl_expected="$(awk 'NR == 1 {print $1}' "$musicdl_stage/sha256")"
    if command -v sha256sum >/dev/null 2>&1; then
      musicdl_actual="$(sha256sum "$musicdl_stage/rustup-init" | awk '{print $1}')"
    else
      musicdl_actual="$(shasum -a 256 "$musicdl_stage/rustup-init" | awk '{print $1}')"
    fi
    if [[ ${#musicdl_expected} != 64 || "$musicdl_expected" != "$musicdl_actual" ]]; then
      printf 'Rustup checksum verification failed.\n' >&2
      exit 1
    fi
    chmod 0700 "$musicdl_stage/rustup-init"
    "$musicdl_stage/rustup-init" -y --no-modify-path --profile minimal --default-host "$musicdl_target" --default-toolchain stable
    rm -rf -- "$musicdl_stage"
    trap - EXIT
    if ! musicdl_rust_ok; then
      printf 'The installed toolchain did not pass native Rust version and target checks.\n' >&2
      exit 1
    fi
  fi
fi
printf 'Building MusicDL for %s\n' "$musicdl_target"
cargo build --locked --release --manifest-path "$musicdl_root/Cargo.toml" -p musicdl --target "$musicdl_target" --target-dir "$musicdl_root/target"
exec "$musicdl_build" setup --root "$musicdl_root" "$@"
