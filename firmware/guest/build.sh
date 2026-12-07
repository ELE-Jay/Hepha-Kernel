#!/bin/sh
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=$1
llvm=$2
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
clang="$llvm/clang"
ld="$llvm/wasm-ld"

"$clang" --target=wasm32 -ffreestanding -fno-builtin -O2 -c "$here/../model.c" -o "$output/model.o"
"$clang" --target=wasm32 -ffreestanding -O2 -c "$here/guest_controls.c" -o "$output/controls.o"
"$clang" --target=wasm32 -ffreestanding -O2 -c "$here/guest_import.c" -o "$output/import.o"
"$clang" --target=wasm32 -ffreestanding -O2 -c "$here/guest_counter.c" -o "$output/counter.o"

link_guest() {
    "$ld" --no-entry --strip-all -z stack-size=4096 --initial-memory=65536 --max-memory=65536 "$@"
}
link_guest --export=classify --export=refine --export=guest_load --export=guest_store \
    --export=guest_grow --export=guest_loop "$output/model.o" "$output/controls.o" -o "$output/model.wasm"
link_guest --allow-undefined --export=request_register "$output/import.o" -o "$output/import.wasm"
link_guest --export=add --export=sum3 "$output/counter.o" -o "$output/counter.wasm"
link_guest --export=__post_instantiate "$output/counter.o" -o "$output/startup-hook.wasm"
