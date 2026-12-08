#!/usr/bin/env bash
# Run on the evidence host. All invoked tools run in offline replay mode.
set -euo pipefail

if [[ $# != 4 ]]; then
    printf 'Usage: %s PHASE2_ARCHIVE MELDRT_BASELINE STM32_WORKLOADS ESP_PYTHON\n' "$0" >&2
    exit 2
fi

archive=$1
phase1=$2
baseline=$3
esp_python=$4
phase="$archive/results/phase2"
tools=$(cd "$(dirname "$0")" && pwd)
images="$phase/early_exit/mnist-v2-fixtures"
speech="$phase/early_exit/speech-v1-fixtures"

python3 -B - "$archive/phase1-baseline.json" "$tools" <<'PY'
from pathlib import Path
import sys
sys.path.insert(0, sys.argv[2])
from stm32f4 import read, require, sha
contract = read(Path(sys.argv[1]))
for role in ("index", "source", "freeze"):
    require(sha(Path(contract[role])) == contract[role+"_sha256"], "Phase I "+role+" differs")
print("Phase I evidence and source identities verified")
PY

for repeat in p1 p2 p3; do
    options=()
    case "$repeat" in
        p1) suite=early_exit; run=f407-v1 ;;
        p2) suite=suspend_resume; run=f407-v2
            options=(--resume --reuse-first "$phase/suspend_resume/f407-v1") ;;
        p3) suite=mixed_workloads; run=f407-v1; options=(--unified) ;;
    esac
    python3 -B "$tools/phase2_exit_capture.py" --replay --assets "$images" \
        --build "$phase/$suite/build-$repeat-v1" --output "$phase/$suite/$run" \
        --source "$phase/$suite/$repeat-source-v1.tar.gz" "${options[@]}"
done
scores="$phase/suspend_resume/build-p2-scores-v1"
python3 -B "$tools/phase2_exit_capture.py" --replay --resume --assets "$images" \
    --build "$scores" --source "$scores/source.tar.gz" --output "$phase/suspend_resume/f407-scores-v1"

for os in freertos zephyr rtthread; do
    python3 -B "$tools/phase2_tflm_capture.py" --replay --baseline "$baseline" \
        --freeze "$phase1/meldrt-baseline-freeze.json" --build "$phase/os_comparison/build-$os-v1" \
        --output "$phase/os_comparison/$os-v1"
done
python3 -B "$tools/sensor_capture.py" --replay --baseline "$baseline" \
    --freeze "$phase1/meldrt-baseline-freeze.json" --output "$phase1/p2-sensor-stages-v2"

"$esp_python" -B "$tools/esp32_capture.py" --replay --phase2-sweep \
    --phase2-images "$images" --phase2-speech "$speech" \
    --build "$phase/mixed_workloads/esp-build-v1" --output "$phase/mixed_workloads/esp-v1"
"$esp_python" -B "$tools/esp32_capture.py" --replay --phase2-migrate \
    --phase2-images "$images" --phase2-speech "$speech" \
    --build "$phase/multicore/build-v1" --output "$phase/multicore/esp-v1"

resources="$phase/resources/build-f407-v3"
python3 -B "$tools/phase2_exit_capture.py" --replay --resources --assets "$images" \
    --build "$resources" --source "$resources/source.tar.gz" --output "$phase/resources/f407-v1"
python3 -B "$tools/mpu_capture.py" --replay \
    --build "$phase/resources/build-mpu-v1" --output "$phase/resources/mpu-v1"
