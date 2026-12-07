# Hepha Kernel

Hepha Kernel runs the [RusT-thread kernel][rust-thread] on STM32F407 and hosts a [WebAssembly Micro Runtime][wamr] (WAMR) interpreter for isolated application code. The inference and UART threads run under RusT-thread. An inference checkpoint lets the Rust scheduler dispatch a ready sender before an optional second model stage.

## Source and board port

| Component | Integration |
| --- | --- |
| [RusT-thread](third_party/rust-thread) | Builds the pinned Rust kernel modules for threads, scheduling, semaphore IPC, timers, and interrupt handling. Hepha supplies STM32F407 startup, Cortex-M4F context switching, a kernel heap in CCM, and the board workload. |
| [WAMR 2.4.6](third_party/wamr) | Builds the classic interpreter and links it into the same firmware. A Rust task can load Wasm bytes, invoke an export, and unload the module through the task-owned API in [firmware/wasm.rs](firmware/wasm.rs). |

Both upstream trees are Git submodules pinned to the revisions used in the STM32F407 build. The [build recipe](firmware/build.py) stages RusT-thread in the build directory and applies the board changes there. This target runs at 84 MHz with a 1 kHz tick and uses the board port's indefinite semaphore wait.

## Guest execution

The interpreter uses software bounds checks and grants a guest one 64 KiB linear memory without host imports. WAMR uses a separate 24 KiB allocation pool and a 4 KiB interpreter stack. The board profile allows one active instance, with an image size limit of 8 KiB and a caller-supplied per-call budget of up to 500,000 Wasm instructions. Admission rejects automatic startup code so guest instructions execute under a call budget. A trap closes the instance, and the next load starts with cleared memory.

The API accepts a byte slice supplied by a Rust task. Guest functions exchange up to two 32-bit integer arguments and one 32-bit integer result. For example, the board checks load and call a separate counter module through this interface.

```rust
fn add_three(module_bytes: &[u8]) -> Result<u32, wasm::Error> {
    let mut runtime = wasm::Runtime::take()?;
    let mut guest = runtime.load(module_bytes)?;
    guest.call(c"add", &[3], 200)
}
```

Safe Rust governs the task-facing API. Guest isolation is enforced by the WAMR interpreter and the restricted host interface. The native kernel, Cortex-M assembly, and WAMR C code are trusted components. The instruction budget limits guest instructions, while wall-clock latency also depends on the executed operations and RTOS scheduling.

## Build

Use Rust 1.85.1 with the `thumbv7em-none-eabihf` target, Arm GNU Embedded 7-2018-q2-update, Clang and LLD 10, CMake, Ninja, and Python 3.

```sh
git clone --recurse-submodules https://github.com/ELE-Jay/Hepha-Kernel.git
cd Hepha-Kernel
rustup target add thumbv7em-none-eabihf --toolchain 1.85.1
export RUSTUP_TOOLCHAIN=1.85.1

arm_bin=$(dirname "$(command -v arm-none-eabi-gcc)")
llvm_bin=$(dirname "$(command -v clang)")
sh firmware/wamr/build.sh third_party/wamr build/wamr "$llvm_bin" "$arm_bin"
python3 firmware/build.py --arm-bin "$arm_bin" --wamr-lib build/wamr --output build/board
```

For an existing checkout, initialize the dependencies with `git submodule update --init --depth 1`. For a native-only firmware build, omit the WAMR build command and `--wamr-lib`.

## Capture and replay

Connect a dedicated STM32F407 with 1 MiB of flash through ST-LINK/V2 and install OpenOCD. The first command records the board's identity and existing flash. Capture uses that reference to check the target, back up flash, verify the test image, collect results over SWD, and restore and verify the original firmware. USART2 TX is on PA2. Its transmit-complete event defines the communication endpoint.

```sh
python3 tools/capture.py --record-reference --output runs/reference
python3 tools/capture.py --build build/board --output runs/f407 \
    --board-reference runs/reference/protocol.json
python3 tools/capture.py --replay --build build/board --output runs/f407
```

Capture checks the kernel's allocator and timer-driven wakeup, then checks WAMR admission, execution, and recovery before the timed workload. The workload runs eight deterministic inputs under each scheduling policy with native inference and with WAMR. The [current STM32F407 results](results/stm32f407-wamr.md) and the [initial firmware results](results/stm32f407.md) record the two firmware versions.

[rust-thread]: https://github.com/OSH-2025/oooooS/tree/4c178e11c0e23a8bcf126d355c915a4210046225/src/RusT-thread
[wamr]: https://github.com/wasm-micro-runtime/wasm-micro-runtime/tree/0fa421193212b3fb45c7f59ec53662cc2851fcc7
