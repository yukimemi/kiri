#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
repo=$PWD
output=${1:-$repo/vhs/demo.gif}
mkdir -p -- "$(dirname -- "$output")"
output=$(realpath -m -- "$output")

target_dir=$(realpath -m -- "${CARGO_TARGET_DIR:-$repo/target}")
cargo build --release --locked -p kiri-cli --target-dir "$target_dir"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

export HOME="$work/home"
export XDG_CONFIG_HOME="$HOME/.config"
export XDG_DATA_HOME="$HOME/.local/share"
export XDG_CACHE_HOME="$HOME/.cache"
export XDG_STATE_HOME="$HOME/.local/state"
export LC_ALL=C.UTF-8 TZ=UTC VHS_PUBLISH=false
mkdir -p "$XDG_CONFIG_HOME/kiri" "$work/project"
cp vhs/config.toml "$XDG_CONFIG_HOME/kiri/config.toml"
export PATH="$target_dir/release:$PATH"
while IFS= read -r file; do
  mkdir -p "$work/project/$(dirname -- "$file")"
  printf 'Sample file: %s\n' "$file" > "$work/project/$file"
  touch -t 202401010000 "$work/project/$file"
done < vhs/files.txt

cd "$work/project"
vhs "$repo/vhs/demo.tape" --output "$work/demo.gif"
python3 "$repo/vhs/verify.py" "$work/demo.gif"
cp "$work/demo.gif" "$output"
