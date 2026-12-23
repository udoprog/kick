#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -ne 3 ]; then
    echo "usage: $0 <kick-bin> <deb|rpm> <out-dir>" >&2
    exit 1
fi

KICK="$(realpath "$1")"
FORMAT="$2"
OUT_DIR="$(mkdir -p "$3" && realpath "$3")"

SAMPLE="$(mktemp -d)"
trap 'rm -rf "$SAMPLE"' EXIT

mkdir -p "$SAMPLE/src"

cat > "$SAMPLE/Cargo.toml" <<'EOF'
[package]
name = "sample-app"
version = "0.1.0"
edition = "2024"
description = "Sample app for packaging test"
license = "MIT OR Apache-2.0"
EOF

cat > "$SAMPLE/src/main.rs" <<'EOF'
fn main() {
    println!("sample-app ok");
}
EOF

cat > "$SAMPLE/Kick.toml" <<'EOF'
kick = "1.0"

[package]
binaries = true

[[package.files]]
source = "sample.txt"
dest = "usr/share/sample-app/"
mode = "0644"

[[package.files]]
source = "helper.sh"
dest = "usr/share/sample-app/"
mode = "0755"

[[package.files]]
source = "sample.conf"
dest = "etc/sample-app/"
mode = "0640"

[package.deb.depends]
bash = ">= 4.0.0"

[package.rpm.requires]
bash = ">= 4.0.0"
EOF

printf 'hello from sample-app\n' > "$SAMPLE/sample.txt"
printf '#!/bin/sh\necho helper ok\n' > "$SAMPLE/helper.sh"
printf 'enabled = true\n' > "$SAMPLE/sample.conf"
chmod 0644 "$SAMPLE/helper.sh" "$SAMPLE/sample.conf" "$SAMPLE/sample.txt"

cd "$SAMPLE"
git init -q
cargo build --release
"$KICK" "$FORMAT" --version 0.1.0 --output dist
cp dist/*."$FORMAT" "$OUT_DIR/"
ls -la "$OUT_DIR"
