# Hepha Kernel

Hepha is a Rust RTOS for STM32F407 and classic ESP32. The kernel provides preemptive
priority scheduling, round-robin dispatch among equal priorities, counting
semaphores, mailboxes, task notifications, and timed waits on Cortex-M4F.
The ESP32 port uses the same scheduler with Xtensa context switches,
task notifications and interrupt-driven UART. The dual-core replay exercises
separate affinity queues, per-core ticks and cross-core wakeups.
[ESP32 build and replay](firmware/esp32/README.md)

On STM32F407, Hepha's Rust kernel associates inference progress and deadlines
with its own task state. At an engine boundary, it checks the ready peer and
projects CPU and USART completion before offering a bounded handoff. The
two-stage classifier measures this path with DMA and USART interrupts.
The sensor replay uses the archived TensorFlow Lite Micro HAR and ASC
models. An additional two-thread configuration reports real operator
returns to the kernel under the same UART workload.
[Kernel architecture](docs/HEPHA_RUST_ARCHITECTURE.md) ·
[Experiment protocol](docs/EXPERIMENT_PROTOCOL.md)

Phase II runs genuine early-exit image and audio models, resumable
image tiles on STM32F407, and cross-core continuation ownership on
classic ESP32. The [Phase II report](PHASE2_FINAL_REPORT.md) contains
the same-board three-RTOS comparison, measured time and allocation
costs, and the limits of the demonstrated policies.

Phase III adds same-model native RTOS comparisons, deadline-aware ESP32
placement, protected STM32 inference with physical I/O, and board resource
measurements. The [Phase III report](PHASE3_FINAL_REPORT.md) includes the
matched comparisons and recorded regressions. The
[experiment protocol](docs/PHASE3_EXPERIMENT_PROTOCOL.md) provides the
build, capture and offline replay commands.

## Wasm execution

The [model](firmware/model.rs) is written in Rust. Hepha builds the same
implementation for native STM32 execution and compiles it to `.wasm` with
`rustc --target wasm32v1-none`. The [Rust Wasm interpreter](firmware/src/wasm)
validates and executes the module on the board.

The supported profile includes i32 arithmetic, direct calls, structured
branches, globals, and one fixed 64 KiB linear memory. The runtime limits
module size to 8 KiB, call depth to 16, and fuel to 500,000 instructions per
call. It denies host imports and automatic start code. A trap retires that
instance, and loading a module clears its workspace. The calling API accepts
up to two i32 arguments and returns one i32 result.

## Build

Use Rust 1.85.1 with the `thumbv7em-none-eabihf` and `wasm32v1-none`
targets, Arm GNU binutils, and Python 3.

```sh
git clone https://github.com/ELE-Jay/Hepha-Kernel.git
cd Hepha-Kernel
rustup target add thumbv7em-none-eabihf wasm32v1-none --toolchain 1.85.1
export RUSTUP_TOOLCHAIN=1.85.1

arm_bin=$(dirname "$(command -v arm-none-eabi-objcopy)")
sh firmware/guest/build.sh build/guests
python3 firmware/build.py --arm-bin "$arm_bin" --guest-dir build/guests --output build/board
```

For a native-only image, omit the guest build and `--guest-dir`. Cargo uses
the dependency versions in [the lockfile](firmware/Cargo.lock).

## Verify

Run the interpreter, inference lifecycle, MeldRT, and scheduler unit tests
from the project root.

```sh
mkdir -p build
for source in firmware/src/wasm/mod.rs firmware/src/kernel/inference.rs \
    firmware/src/kernel/meldrt.rs firmware/src/kernel/scheduler.rs
do
    rustc --edition 2024 --test "$source" -o build/host-test && build/host-test || exit
done
```

Connect a dedicated STM32F407 with 1 MiB of flash through ST-LINK/V2 and
install OpenOCD. Capture checks the target, saves its existing flash,
runs the test image, and restores and verifies the original firmware.
USART2 TX is on PA2. Its transmit-complete event defines the communication
endpoint.

```sh
python3 tools/capture.py --record-reference --output runs/reference
python3 tools/capture.py --build build/board --output runs/f407 \
    --board-reference runs/reference/protocol.json
python3 tools/capture.py --replay --build build/board --output runs/f407
```

Each reset checks native kernel behavior, DMA and UART completion, a
scheduled MPU-protected inference task, and Wasm admission, isolation, and
recovery. The workload tests native and Wasm inference with both fixed-priority
dispatch and MeldRT. [Task isolation API and hardware tests](docs/user-task-isolation.md)
[Hardware and model replay results](results/meldrt-port.md)

Hepha also builds standalone visual and acoustic replays from the original
MeldRT test inputs and model coefficients. The fixed graphs execute in Rust
on the same kernel. The replay checks predictions against the archived
NNoM and TensorFlow Lite Micro runs. [Prepare and verify the original fixtures](docs/meldrt-integration.md#original-tinyml-fixtures)

Use `firmware/build.py --coordination` for the native stage-aware experiment.
The default image above provides the earlier native and Wasm replay.
The [research report](FINAL_PROGRESS_REPORT.md) and
[OS and engine matrix](docs/OS_ENGINE_MATRIX.md) document the shared-input
RTOS comparisons, dual-core and serial replays, and task isolation measurements.
