# Hepha Kernel

Hepha Kernel runs a RusT-thread kernel and an optional WebAssembly Micro Runtime (WAMR) on STM32F407. A model checkpoint lets the Rust scheduler dispatch a ready UART sender before a second inference stage, while preserving the precedence of higher-priority threads.

The Cortex-M4F port runs at 84 MHz with a 1 kHz tick. RusT-thread provides thread management, ready queues, timers and semaphore IPC. Hepha adds floating-point context preservation in PendSV, a separate kernel heap in CCM, and a fix to complete semaphore wakeups before the associated context switch. Inference and UART transmission run in separate threads.

WAMR runs as a classic interpreter in the inference thread. The guest gets one 64 KiB linear memory and no host imports. A separate 24 KiB pool holds WAMR runtime allocations. The host exchanges scalar arguments and results with the guest. Each call has an instruction limit, and a trap discards its instance. The Rust kernel, Cortex-M assembly and native WAMR runtime remain trusted.

Three independent board resets passed 96 inference and UART jobs and eight runtime isolation checks per reset. The [STM32F407 results](results/stm32f407.md) include communication and inference timing under both scheduling policies. This version targets STM32F407.

## Build

Use Rust 1.85.1 with the `thumbv7em-none-eabihf` target, Arm GNU Embedded 7-2018-q2-update, Clang and LLD 10, CMake, Ninja and Python 3. The WAMR build uses bare WebAssembly without WASI.

```sh
rustup target add thumbv7em-none-eabihf --toolchain 1.85.1
export RUSTUP_TOOLCHAIN=1.85.1

mkdir -p .deps
git clone --filter=blob:none --sparse https://github.com/OSH-2025/oooooS.git .deps/oooooS
git -C .deps/oooooS sparse-checkout set src/RusT-thread
git -C .deps/oooooS checkout --detach 4c178e11c0e23a8bcf126d355c915a4210046225
git clone --depth 1 --branch WAMR-2.4.6 \
    https://github.com/wasm-micro-runtime/wasm-micro-runtime.git .deps/wamr
test "$(git -C .deps/wamr rev-parse HEAD)" = 0fa421193212b3fb45c7f59ec53662cc2851fcc7

arm_bin=$(dirname "$(command -v arm-none-eabi-gcc)")
llvm_bin=$(dirname "$(command -v clang)")
sh firmware/wamr/build.sh .deps/wamr build/wamr "$llvm_bin" "$arm_bin"
python3 firmware/build.py --upstream .deps/oooooS/src/RusT-thread \
    --arm-bin "$arm_bin" --wamr-lib build/wamr --output build/board
```

For a native-only firmware build, omit the WAMR build command and `--wamr-lib`. The build stages and patches the pinned RusT-thread sources in its output directory. The upstream projects are fetched separately at the revisions above. Their source and license information remain in [RusT-thread](https://github.com/OSH-2025/oooooS/tree/4c178e11c0e23a8bcf126d355c915a4210046225/src/RusT-thread) and [WAMR](https://github.com/wasm-micro-runtime/wasm-micro-runtime/tree/0fa421193212b3fb45c7f59ec53662cc2851fcc7).

## Capture and replay

Connect a dedicated STM32F407 with 1 MiB of flash through ST-LINK/V2 and install OpenOCD. The first command records the chip UID and existing firmware. The capture uses that reference to check the target, backs up flash, verifies the test image, collects results over SWD and restores the original firmware. USART2 TX is on PA2. Its transmit-complete event defines the communication endpoint.

```sh
python3 tools/capture.py --record-reference --output runs/reference
python3 tools/capture.py --build build/board --output runs/f407 \
    --board-reference runs/reference/protocol.json
python3 tools/capture.py --replay --build build/board --output runs/f407
```

Capture replays the eight deterministic inputs with the checkpoint policy disabled and enabled, first natively and then in WAMR. Offline replay checks the firmware hashes, predictions, timestamps, dispatch decisions and isolation controls using the saved capture. The same firmware symbols and witness format support replay of the archived first-board results.
