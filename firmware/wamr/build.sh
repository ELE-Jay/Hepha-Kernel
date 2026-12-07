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
"$ld" --no-entry --strip-all -z stack-size=4096 --initial-memory=65536 --max-memory=65536 \
    --export=classify --export=refine --export=guest_load --export=guest_store \
    --export=guest_grow --export=guest_loop "$output/model.o" "$output/controls.o" -o "$output/model.wasm"
"$ld" --no-entry --strip-all -z stack-size=4096 --initial-memory=65536 --max-memory=65536 \
    --allow-undefined --export=request_register "$output/import.o" -o "$output/import.wasm"
python3 - "$output" <<'PY'
from pathlib import Path
import sys

out = Path(sys.argv[1])
with (out / "guest_images.h").open("w") as header:
    for name, path in (("model_wasm", out / "model.wasm"),
                       ("import_test_wasm", out / "import.wasm")):
        print("static uint8_t {}[] = {{".format(name), file=header)
        data = path.read_bytes()
        for offset in range(0, len(data), 16):
            print("    " + ", ".join("0x{:02x}".format(x) for x in data[offset:offset + 16])
                  + ",", file=header)
        print("};", file=header)
PY

cmake -S "$here" -B "$output" -G Ninja \
    -DCMAKE_SYSTEM_NAME=Generic -DCMAKE_SYSTEM_PROCESSOR=arm \
    -DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY -DCMAKE_BUILD_TYPE=MinSizeRel \
    -DCMAKE_C_COMPILER="$arm/arm-none-eabi-gcc" -DCMAKE_C_FLAGS="$arch" \
    -DCMAKE_ASM_FLAGS="$arch" -DWAMR_ROOT_DIR="$wamr"
cmake --build "$output" -- -j2
