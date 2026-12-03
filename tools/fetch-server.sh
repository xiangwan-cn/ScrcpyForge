#!/bin/sh
set -eu
version=5.0.1
expected=764eb6f79811d5211fe9df341120882ba9994c7a61b897d7bf3fb662e53bc536
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
target=${SCRCPYFORGE_SERVER_JAR:-"$root/third_party/scrcpy-server-v${version}.jar"}
temporary="$target.tmp.$$"
trap 'rm -f "$temporary"' EXIT HUP INT TERM
mkdir -p "$(dirname -- "$target")"
curl --fail --location --retry 3 "https://github.com/Genymobile/scrcpy/releases/download/v${version}/scrcpy-server-v${version}" --output "$temporary"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$temporary" | cut -d ' ' -f 1)
else
    actual=$(shasum -a 256 "$temporary" | cut -d ' ' -f 1)
fi
if [ "$actual" != "$expected" ]; then
    echo "scrcpy-server checksum mismatch" >&2
    exit 1
fi
mv -f "$temporary" "$target"
trap - EXIT HUP INT TERM
echo "$target"
