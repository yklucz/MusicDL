#!/usr/bin/env bash
set -euo pipefail
binary="$1"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/profile"
export MUSICDL_SKIP_PATH=1
if [[ "$binary" == *.exe ]]; then
  export LOCALAPPDATA="$(cygpath -w "$stage/appdata")"
  export MUSICDL_HOME="$(cygpath -w "$stage/profile")"
  export MUSICDL_BIN_DIR="$(cygpath -w "$stage/bin")"
  launcher="$stage/bin/musicdl.cmd"
  install_root="$stage/appdata/MusicDL/release"
  launch() { MSYS2_ARG_CONV_EXCL='*' cmd.exe /d /c "$(cygpath -w "$launcher")" "$@"; }
else
  export HOME="$stage/home"
  mkdir "$HOME"
  export MUSICDL_HOME="$stage/profile"
  export MUSICDL_BIN_DIR="$stage/bin"
  launcher="$stage/bin/musicdl"
  install_root="$HOME/.local/share/musicdl"
  launch() { "$launcher" "$@"; }
fi
current="$install_root/.tools/musicdl/current"
ffmpeg -version
ffprobe -version
version="$("$binary" --version | tr -d '\r')"
"$binary" setup --release --no-system
test "$(launch --version | tr -d '\r')" = "$version"
launch config set concurrency 2
cp "$stage/profile/config.json" "$stage/before.json"
"$binary" setup --release --no-system
cmp "$stage/before.json" "$stage/profile/config.json"
test "$(tr -d '\r\n' < "$current")" = "$version"
test "$(launch --version | tr -d '\r')" = "$version"
launch update --help
doctor="$(launch doctor)"
printf '%s\n' "$doctor"
grep -F "MusicDL $version" <<< "$doctor"
pinned="$(sed -n 's/^const YTDLP: &str = "\([^"]*\)";$/\1/p' rust/musicdl-setup/src/install.rs)"
test -n "$pinned"
grep -F "ytdlp: $pinned" <<< "$doctor"
launch uninstall --help
if launch uninstall --purge </dev/null; then
  echo 'Purge proceeded without interactive confirmation.' >&2
  exit 1
fi
test "$(launch --version | tr -d '\r')" = "$version"
launch uninstall </dev/null
for _ in {1..120}; do
  if [[ ! -e "$launcher" && ! -e "$install_root" ]]; then break; fi
  sleep 1
done
test ! -e "$launcher"
test ! -e "$install_root"
cmp "$stage/before.json" "$stage/profile/config.json"
