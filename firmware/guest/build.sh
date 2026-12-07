#!/bin/sh
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=$1
rustc=${RUSTC:-rustc}
mkdir -p "$output"

compile_guest() {
    "$rustc" --edition 2024 --target wasm32v1-none --crate-type cdylib \
        --check-cfg 'cfg(startup_hook)' \
        -C opt-level=s -C lto=fat -C codegen-units=1 -C panic=abort -C strip=symbols \
        -C link-arg=-zstack-size=4096 -C link-arg=--initial-memory=65536 \
        -C link-arg=--max-memory=65536 "$@"
}

compile_guest "$here/model.rs" -o "$output/model.wasm"
compile_guest "$here/import.rs" -o "$output/import.wasm"
compile_guest "$here/counter.rs" -o "$output/counter.wasm"
compile_guest "$here/counter.rs" --cfg startup_hook -o "$output/startup-hook.wasm"
