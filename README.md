# Hepha Kernel

Hepha Kernel is a single-core Rust RTOS for the STM32F407. Its
[core source](firmware/src/kernel) builds directly as the `hepha_kernel`
library. The board application runs inference and UART transmission in
separate threads and can give the sender a dispatch opportunity before an
optional second inference stage.

The kernel provides preemptive priority scheduling, round-robin dispatch
among equal priorities, counting semaphores with timed waits, tick-based
sleep, and a Cortex-M4F PendSV context switch. Each thread has its own fixed
stack in CCM. The thread table has seven application slots and an idle
slot. An inference checkpoint can defer its calling thread until the
selected ready thread blocks, yields, or consumes two ticks. Higher-priority
work can still preempt the selected thread.

## Wasm guest execution

[WAMR 2.4.6](firmware/wamr/upstream) is built from the C interpreter sources
included in this checkout. A Rust task loads a module, calls a scalar
export, and unloads the module through [the Rust API](firmware/wasm.rs).
The interpreter gives one guest instance 64 KiB of linear memory, denies
host imports, and meters instructions for each call. A trap closes the
instance. Reloading starts with cleared memory. The native kernel, the
Cortex-M context switch, and the WAMR interpreter are trusted components.

The image size limit is 8 KiB. The interpreter has a 24 KiB allocation
pool and a 4 KiB execution stack. The task can pass up to two 32-bit
integers and receive one 32-bit integer result.

## Build

Use Rust 1.85.1 with the `thumbv7em-none-eabihf` target, Arm GNU Embedded
7-2018-q2-update, Clang and LLD 10, CMake, Ninja, and Python 3.

```sh
git clone https://github.com/ELE-Jay/Hepha-Kernel.git
cd Hepha-Kernel
rustup target add thumbv7em-none-eabihf --toolchain 1.85.1
export RUSTUP_TOOLCHAIN=1.85.1

arm_bin=$(dirname "$(command -v arm-none-eabi-gcc)")
llvm_bin=$(dirname "$(command -v clang)")
sh firmware/wamr/build.sh build/wamr "$llvm_bin" "$arm_bin"
python3 firmware/build.py --arm-bin "$arm_bin" --wamr-lib build/wamr --output build/board
```

For a native-only image, omit the WAMR build and `--wamr-lib`. Cargo uses
the dependency versions in [the lockfile](firmware/Cargo.lock).

## Verify on STM32F407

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

Each reset checks the allocator, timeout and semaphore paths, interrupt
preemption, and floating-point context. The WAMR image also checks guest
admission, isolation, and recovery before timing the inference and UART
tasks. See the [current board results](results/stm32f407-hepha.md) and
[previous board-port results](results/stm32f407-wamr.md).
