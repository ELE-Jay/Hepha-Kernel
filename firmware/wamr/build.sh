#!/bin/sh
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
wamr=$(CDPATH= cd -- "$1" && pwd)
output=$2
llvm=$3
arm=$4
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
clang="$llvm/clang"
ld="$llvm/wasm-ld"
arch="-mcpu=cortex-m4 -mthumb -mfpu=fpv4-sp-d16 -mfloat-abi=hard"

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
link_guest --export=add --export=wide "$output/counter.o" -o "$output/counter.wasm"
link_guest --export=__post_instantiate "$output/counter.o" -o "$output/startup-hook.wasm"

cmake -S "$here" -B "$output" -G Ninja \
    -DCMAKE_SYSTEM_NAME=Generic -DCMAKE_SYSTEM_PROCESSOR=arm \
    -DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY -DCMAKE_BUILD_TYPE=MinSizeRel \
    -DCMAKE_C_COMPILER="$arm/arm-none-eabi-gcc" -DCMAKE_C_FLAGS="$arch" \
    -DCMAKE_ASM_FLAGS="$arch" -DWAMR_ROOT_DIR="$wamr"
cmake --build "$output" -- -j2
