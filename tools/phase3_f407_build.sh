#!/usr/bin/env bash
# Build the matched native image workload using the frozen Phase II RTOS ports.
set -euo pipefail
base=$(cd "$1" && pwd)
os=$2
out=$3
export HEPHA_PHASE2_EXIT_DIR=$4
export MATCHED_WINDOWS=${MATCHED_WINDOWS:-18}
export MATCHED_MEMORY=${MATCHED_MEMORY:-0}
root=$(cd "$(dirname "$0")/.." && pwd)
pilot=$(cd "$base/../../../.." && pwd)
arm="$base/vendor/gcc-arm-none-eabi-7-2018-q2-update/bin"
port="$pilot/audit-workspace/firmware"
original="$base/tools/f4-rtthread-v1"
export PATH="$arm:$PATH"
mkdir -p "$out/application"
app="$out/application"
cp "$root/firmware/baselines/mixed_image/"{window_jobs.c,flash_image.ld} "$app/"
cp "$root/firmware/baselines/dual_tflm/native_port.inc" "$app/"
export HEPHA_MATCHED_MODEL="$out/model.a"
rustc --edition=2024 --target thumbv7em-none-eabihf --crate-type staticlib \
    -C opt-level=3 -C panic=abort -C lto=fat -C codegen-units=1 \
    "$root/firmware/baselines/mixed_image/model_ffi.rs" -o "$HEPHA_MATCHED_MODEL"

case "$os" in
    freertos|rtthread)
        cp "$original/"{window_kernel.h,trace.h,model_replay.h} "$app/"
        if [[ "$os" = freertos ]]; then
            sed -E 's/(#define configMAX_PRIORITIES[[:space:]]+)[0-9]+/\18/' \
                "$port/bsp/stm32f407zg_user/freertos/src/FreeRTOSConfig.h" > "$out/FreeRTOSConfig.h"
        fi
        python3 - "$original/cross_build.sh" "$app/cross_build.sh" <<'PY'
from pathlib import Path
import sys
source = Path(sys.argv[1]).read_text()
source = source.replace('"$here/window_rtthread.c" ', '')
source = source.replace('-DIOTOSBENCH_FREERTOS_HEAP_SIZE=12288', '-DIOTOSBENCH_FREERTOS_HEAP_SIZE=32768')
source = source.replace('case "$engine" in\n', '''case "$engine" in
    phase3)
        flags+=(-DF4_MATCHED_IMAGE "-DMATCHED_WINDOWS=$MATCHED_WINDOWS")
        if [[ $MATCHED_MEMORY == 1 ]]; then flags+=(-DF4_MATCHED_MEMORY); fi
        libs+=("$HEPHA_MATCHED_MODEL")
        script="$here/flash_image.ld"
        ;;
''', 1)
source = source.replace('objcopy -j .vectors -j .text -O binary', 'objcopy -O binary')
source = '\n'.join(line for line in source.splitlines() if ' -o "$out/ccm-init.bin"' not in line)
source = source.replace('arm-none-eabi-objcopy -j .rodata -j .ARM.exidx -j .data -O binary "$out/workload.elf" "$out/ccm-init.bin"\n', '')
source = source.replace('sha256sum workload.bin ccm-init.bin ', 'sha256sum workload.bin ')
assert 'phase3)' in source and '-j .vectors' not in source
Path(sys.argv[2]).write_text(source+"\n")
PY
        bash "$app/cross_build.sh" "$base" "$os" phase3 "$out"
        ;;
    zephyr)
        zref="$base/tools/f4-zephyr-v1/tools/stm32_iot_workloads/f4_swd/zephyr"
        cp "$zref/black_f407zg_pro.overlay" "$app/"
        sed -e 's/CONFIG_XIP=n/CONFIG_XIP=y/' -e 's/CONFIG_ISR_STACK_SIZE=2048/CONFIG_ISR_STACK_SIZE=8192/' \
            "$zref/prj.conf" > "$app/prj.conf"
        if [[ $MATCHED_MEMORY == 1 ]]; then
            printf '\nCONFIG_INIT_STACKS=y\nCONFIG_THREAD_STACK_INFO=y\n' >> "$app/prj.conf"
        fi
        cat > "$app/CMakeLists.txt" <<'CMAKE'
cmake_minimum_required(VERSION 3.20.0)
find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(hepha_matched_f407)
target_compile_definitions(app PRIVATE F4_ZEPHYR F4_WINDOW_REPLAY F4_MATCHED_IMAGE MATCHED_WINDOWS=$ENV{MATCHED_WINDOWS})
if("$ENV{MATCHED_MEMORY}" STREQUAL "1")
    target_compile_definitions(app PRIVATE F4_MATCHED_MEMORY)
endif()
target_include_directories(app PRIVATE "${F407_COMMON}")
target_sources(app PRIVATE window_jobs.c)
target_link_libraries(app PRIVATE "$ENV{HEPHA_MATCHED_MODEL}" m gcc)
CMAKE
        workspace="$pilot/zephyr-v3.7.0-work"
        modules="$base/vendor/zephyr-arm-modules"
        export ZEPHYR_BASE="$workspace/zephyr" ZEPHYR_TOOLCHAIN_VARIANT=gnuarmemb
        export GNUARMEMB_TOOLCHAIN_PATH="$(dirname "$arm")"
        export PATH="$pilot/idf-tools/tools/cmake/3.30.2/bin:$workspace/pyenv/bin:$PATH"
        cmake -GNinja -S "$app" -B "$out/build" \
            -DBOARD=black_f407zg_pro -DZEPHYR_MODULES="$modules/cmsis;$modules/hal_stm32" \
            -DPYTHON_EXECUTABLE="$workspace/pyenv/bin/python" \
            -DDTC_OVERLAY_FILE="$app/black_f407zg_pro.overlay" -DF407_COMMON="$port/common"
        cmake --build "$out/build" -j4
        cp "$out/build/zephyr/zephyr.elf" "$out/workload.elf"
        cp "$out/build/zephyr/.config" "$out/zephyr.config"
        arm-none-eabi-objcopy -O binary "$out/workload.elf" "$out/workload.bin"
        arm-none-eabi-nm -S -n "$out/workload.elf" > "$out/symbols.txt"
        ;;
    *) printf 'Unsupported OS %s\n' "$os" >&2; exit 2 ;;
esac
arm-none-eabi-readelf -lW "$out/workload.elf" > "$out/load-segments.txt"
sha256sum "$HEPHA_MATCHED_MODEL" "$HEPHA_PHASE2_EXIT_DIR/"{assets.json,phase2-images.bin,mnist-weights.bin,mnist-exit-head.bin,phase2-margin.bin} \
    > "$out/inference-binding.txt"
