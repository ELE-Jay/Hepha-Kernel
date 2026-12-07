# Hepha Kernel

Hepha is a single-core Rust RTOS for STM32F407. The kernel provides preemptive
priority scheduling, round-robin dispatch among equal priorities, counting
semaphores, timed waits, and Cortex-M4F context switches. Threads have fixed
stacks in CCM.

Hepha incorporates MeldRT's CPU and communication scheduling policy.
The inference task reports the observed cost of its first stage and whether
the result requires refinement. The kernel checks the projected CPU and UART
completion times against the workload's deadlines, then considers a bounded
handoff to the ready sender. The sender's dispatch still goes through the
kernel's priority checks. [MeldRT integration](docs/meldrt-integration.md)

## Wasm execution

The [Hepha Wasm interpreter](firmware/src/wasm) is written in safe Rust.
Clang and `wasm-ld` compile the C model and test fixtures into `.wasm`
modules. The Rust runtime validates and interprets those modules on the board.
The CPU executes the compiled interpreter instructions. The firmware uses the
interpreter execution mode.

The supported profile includes i32 arithmetic, direct calls, structured
branches, globals, and one fixed 64 KiB linear memory. The runtime limits
module size to 8 KiB, call depth to 16, and fuel to 500,000 instructions per
call. It denies host imports and automatic start code. A trap retires that
instance, and loading a module clears its workspace. The calling API accepts
up to two i32 arguments and returns one i32 result.

## Build

Use Rust 1.85.1 with the `thumbv7em-none-eabihf` target, Arm GNU Embedded
7-2018-q2-update, Clang and LLD 10, and Python 3.

```sh
git clone https://github.com/ELE-Jay/Hepha-Kernel.git
cd Hepha-Kernel
rustup target add thumbv7em-none-eabihf --toolchain 1.85.1
export RUSTUP_TOOLCHAIN=1.85.1

arm_bin=$(dirname "$(command -v arm-none-eabi-gcc)")
llvm_bin=$(dirname "$(command -v clang)")
sh firmware/guest/build.sh build/guests "$llvm_bin"
python3 firmware/build.py --arm-bin "$arm_bin" --guest-dir build/guests --output build/board
```

For a native-only image, omit the guest build and `--guest-dir`. Cargo uses
the dependency versions in [the lockfile](firmware/Cargo.lock).

## Verify

Run the interpreter, MeldRT, and scheduler unit tests from the project root.

```sh
mkdir -p build
for source in firmware/src/wasm/mod.rs firmware/src/kernel/meldrt.rs firmware/src/kernel/scheduler.rs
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

Each reset checks native kernel behavior and Wasm admission, isolation, and
recovery. The workload tests native and Wasm inference with both fixed-priority
dispatch and MeldRT. See the [current board results](results/stm32f407-rust-wasm.md)
and the [prior Hepha board results](results/stm32f407-hepha.md).
