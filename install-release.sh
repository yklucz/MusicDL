#!/usr/bin/env bash
set -euo pipefail

case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-gnu ;;
  *) printf 'Use the PowerShell installer on Windows.\n' >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64|aarch64) cpu=aarch64 ;;
  x86_64|amd64) cpu=x86_64 ;;
  *) printf 'MusicDL needs a native ARM64 or x64 system.\n' >&2; exit 1 ;;
esac
if [[ "$os" == apple-darwin && "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" == 1 ]]; then
  cpu=aarch64
fi
if command -v sha256sum >/dev/null; then
  hash=sha256sum
elif command -v shasum >/dev/null; then
  hash=(shasum -a 256)
else
  printf 'MusicDL setup requires sha256sum or shasum.\n' >&2
  exit 1
fi

name="musicdl-$cpu-$os"
url="https://github.com/yklucz/MusicDL/releases/latest/download/$name"
stage="$(mktemp -d "${TMPDIR:-/tmp}/musicdl-install.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
printf 'Downloading MusicDL for %s…\n' "$cpu-$os"
curl --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 15 --max-time 120 -fLsS "$url.sha256" -o "$stage/sha256"
curl --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 15 --max-time 120 -fLsS "$url" -o "$stage/musicdl"
expected="$(<"$stage/sha256")"
actual="$("${hash[@]}" "$stage/musicdl")"
if [[ ! "$expected" =~ ^[a-f0-9]{64}$ || "$expected" != "${actual%% *}" ]]; then
  printf 'MusicDL checksum verification failed. Rerun the installer to retry.\n' >&2
  exit 1
fi
chmod 700 "$stage/musicdl"
"$stage/musicdl" setup --release "$@"
