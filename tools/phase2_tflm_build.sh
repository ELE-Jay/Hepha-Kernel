#!/usr/bin/env bash
# Build the three native controls against the previously archived TFLM object.
set -euo pipefail
base=$(cd "$1" && pwd)
os=$2
out=$3
src=$(cd "$(dirname "$0")/../firmware/baselines/dual_tflm" && pwd)
pilot=$(cd "$base/../../../.." && pwd)
arm="$base/vendor/gcc-arm-none-eabi-7-2018-q2-update/bin"
tflm="$base/build/f4-cross-v1/tflm-runtime"
original="$base/tools/f4-rtthread-v1"
export PATH="$arm:$PATH"
mkdir -p "$out/application"
app="$out/application"
cp "$src"/{window_jobs.c,native_port.inc} "$app/"
cp "$original/model_replay.h" "$app/"
case "$os" in
    freertos|rtthread)
        cp "$original"/{window_kernel.h,trace.h,ram_tflm.ld} "$app/"
        # The native adapter now lives with the common application and supplies the same hook.
        sed 's@"$here/window_rtthread.c" @@' "$original/cross_build.sh" > "$app/cross_build.sh"
        bash "$app/cross_build.sh" "$base" "$os" tflm-layers "$out"
        ;;
    zephyr)
        zref="$base/tools/f4-zephyr-v1/tools/stm32_iot_workloads/f4_swd/zephyr"
        cp "$zref"/{prj.conf,black_f407zg_pro.overlay} "$app/"
        sed 's@\.\./window_jobs.c window_zephyr.c@window_jobs.c@' "$zref/CMakeLists.txt" > "$app/CMakeLists.txt"
        workspace="$pilot/zephyr-v3.7.0-work"
        modules="$base/vendor/zephyr-arm-modules"
        export ZEPHYR_BASE="$workspace/zephyr" ZEPHYR_TOOLCHAIN_VARIANT=gnuarmemb
        export GNUARMEMB_TOOLCHAIN_PATH="$(dirname "$arm")"
        export PATH="$pilot/idf-tools/tools/cmake/3.30.2/bin:$workspace/pyenv/bin:$PATH"
        arm-none-eabi-objcopy --rename-section .model_workspace=.ccm_noinit.tflm \
            --rename-section .har_arena=.noinit.har_arena "$tflm/model_tflm_layers.o" "$out/model_tflm.o"
        cmake -GNinja -S "$app" -B "$out/build" \
            -DBOARD=black_f407zg_pro -DZEPHYR_MODULES="$modules/cmsis;$modules/hal_stm32" \
            -DPYTHON_EXECUTABLE="$workspace/pyenv/bin/python" \
            -DDTC_OVERLAY_FILE="$app/black_f407zg_pro.overlay" \
            -DF407_COMMON="$pilot/audit-workspace/firmware/common" -DINPUTS="$base/build/f4-recorded-v1" \
            -DTFLM="$tflm" -DTFLM_OBJECT="$out/model_tflm.o"
        cmake --build "$out/build" -j4
        cp "$out/build/zephyr/zephyr.elf" "$out/workload.elf"
        cp "$out/build/zephyr/.config" "$out/zephyr.config"
        arm-none-eabi-nm -S -n "$out/workload.elf" > "$out/symbols.txt"
        ;;
    *) echo "Unsupported native reference" >&2; exit 2 ;;
esac
arm-none-eabi-readelf -lW "$out/workload.elf" > "$out/load-segments.txt"
sha256sum "$tflm"/{tflm.a,model_tflm_layers.o,har.tflite,asc.tflite} \
    "$base"/build/f4-recorded-v1/{window_inputs.h,recorded-inputs.bin} "$app"/* \
    > "$out/inference-binding.txt"
