#!/usr/bin/env bash
# Offline replay on the evidence host. This entry point never opens a device.
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s PHASE3_ARCHIVE PHASE2_ARCHIVE\n' "$0" >&2
    exit 2
fi

archive=$1
phase2=$2
tools=$(cd "$(dirname "$0")" && pwd)
images="$phase2/results/phase2/early_exit/mnist-v2-fixtures"
speech="$phase2/results/phase2/early_exit/speech-v1-fixtures"

cortex() {
    local run=$1 build=$2
    shift 2
    (cd "$build" && sha256sum --check --quiet SHA256SUMS)
    python3 -B "$tools/phase2_exit_capture.py" --replay --assets "$images" \
        --build "$build" --source "$build/source.tar.gz" --output "$run" "$@"
}

esp() {
    local run=$1 build=$2
    shift 2
    (cd "$build" && sha256sum --check --quiet SHA256SUMS)
    python3 -B "$tools/esp32_capture.py" --replay --phase2-images "$images" \
        --phase2-speech "$speech" --build "$build" --output "$run" "$@"
}

cortex "$archive/f407-hepha-formal-v2" "$archive/f407-hepha-formal-build-v1" --formal
cortex "$archive/f407-zephyr-formal-v2" "$archive/f407-zephyr-formal-build-v1" --native Zephyr
cortex "$archive/f407-freertos-formal-v2" "$archive/f407-freertos-formal-build-v1" --native FreeRTOS
cortex "$archive/f407-rtthread-formal-v2" "$archive/f407-rtthread-formal-build-v1" --native RT-Thread \
    --reuse-run "$archive/f407-rtthread-formal-v1" \
    --reuse-recovery "$archive/f407-formal-original-recovery-v1/restored.json"
cortex "$archive/protected-smoke-v2" "$archive/protected-build-v2" --protected
cortex "$archive/f407-fine-smoke-v1" "$archive/f407-fine-build-v1" --fine
esp "$archive/esp-native-batch-v1" "$archive/esp-native-batch-build-v1" --phase3-native
esp "$archive/esp-hepha-batch-v1" "$archive/esp-hepha-batch-build-v1" --phase3-batch
esp "$archive/esp-lookahead-smoke-v2" "$archive/esp-lookahead-build-v2" --phase2-migrate

for pair in freertos:FreeRTOS zephyr:Zephyr rtthread:RT-Thread; do
    arm=${pair%:*}
    if [[ -f "$archive/f407-$arm-memory-v1/verified.json" ]]; then
        cortex "$archive/f407-$arm-memory-v1" "$archive/f407-$arm-memory-build-v1" --native "${pair#*:}"
    fi
done

for run in f407-hepha-endurance-v1 f407-ipc-v1 esp-placement-v3 esp-native-handoff-v1 esp-overload-v1 \
        esp-hepha-w7-v2 esp-native-w7-v1 esp-runtime-endurance-v2 esp-late-target-v2; do
    if [[ ! -f "$archive/$run/verified.json" ]]; then
        printf 'No verified result for %s\n' "$run" >&2
        continue
    fi
    case "$run" in
        f407-hepha-endurance-v1)
            cortex "$archive/$run" "$archive/f407-hepha-sustain-build-v1" --sustain ;;
        f407-ipc-v1)
            cortex "$archive/$run" "$archive/f407-ipc-build-v1" --protected ;;
        esp-placement-v3)
            esp "$archive/$run" "$archive/esp-placement-build-v3" --phase3-placement-holdout ;;
        esp-runtime-endurance-v2)
            esp "$archive/$run" "$archive/esp-runtime-endurance-build-v2" --phase3-runtime-endurance ;;
        esp-hepha-w7-v2)
            esp "$archive/$run" "$archive/esp-hepha-w7-build-v2" --phase3-w7 ;;
        esp-native-w7-v1)
            esp "$archive/$run" "$archive/esp-native-w7-build-v1" --phase3-native-w7 ;;
        esp-overload-v1)
            esp "$archive/$run" "$archive/esp-overload-build-v1" --phase3-overload ;;
        esp-late-target-v2)
            esp "$archive/$run" "$archive/esp-late-target-build-v2" --phase3-late-target ;;
        esp-native-handoff-v1)
            esp "$archive/$run" "$archive/esp-native-handoff-build-v1" --phase3-native-handoff ;;
    esac
done

python3 -B "$tools/phase3_metrics.py" "$archive" "$phase2"
python3 -B "$tools/plot_phase3_traces.py" "$archive" "$phase2"
