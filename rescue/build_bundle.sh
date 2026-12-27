#!/bin/sh
set -eu

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo "Usage: $0 <output.tar>" >&2
    exit 2
fi

output="$1"
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)
blake3_dir="$repo_root/3rdparty/BLAKE3/c"
spec_dir="$repo_root/docs/spec"

BLAKE3_FILES="
    blake3.c
    blake3_dispatch.c
    blake3_portable.c
    blake3_sse2.c
    blake3_sse41.c
    blake3_avx2.c
    blake3_avx512.c
    blake3_neon.c
    blake3.h
    blake3_impl.h
"

for required in \
    "$script_dir/neotape_rescue.c" \
    "$script_dir/Makefile" \
    "$script_dir/README.md"
do
    if [ ! -f "$required" ]; then
        echo "build_bundle.sh: missing required file: $required" >&2
        exit 1
    fi
done

for f in $BLAKE3_FILES; do
    if [ ! -f "$blake3_dir/$f" ]; then
        echo "build_bundle.sh: missing required BLAKE3 file: $blake3_dir/$f" >&2
        exit 1
    fi
done

output_dir=$(dirname -- "$output")
mkdir -p "$output_dir"

stage=$(mktemp -d "${TMPDIR:-/tmp}/neotape-bundle.XXXXXX")
tmp_tar="${output}.tmp.$$"
cleanup() {
    rm -rf "$stage" "$tmp_tar"
}
trap cleanup EXIT INT TERM

bundle_root="$stage/neotape-rescue"
mkdir -p "$bundle_root/blake3" "$bundle_root/spec"

cp "$script_dir/neotape_rescue.c" "$bundle_root/neotape_rescue.c"
cp "$script_dir/Makefile" "$bundle_root/Makefile"
cp "$script_dir/README.md" "$bundle_root/README.md"

for f in $BLAKE3_FILES; do
    cp "$blake3_dir/$f" "$bundle_root/blake3/$f"
done

for f in "$spec_dir"/*.md; do
    if [ ! -f "$f" ]; then
        echo "build_bundle.sh: no specification files found in $spec_dir" >&2
        exit 1
    fi
    cp "$f" "$bundle_root/spec/$(basename -- "$f")"
done

tar --format=pax -cf "$tmp_tar" -C "$stage" neotape-rescue
mv "$tmp_tar" "$output"
