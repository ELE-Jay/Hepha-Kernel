# STM32F407 Rust model validation

The native workload and the Wasm module use the same Rust model functions.
Rust 1.85.1 compiled the guest for `wasm32v1-none`. The model module is
522 bytes, with SHA-256 `25f1aa1ecdda6ca2d5b9b573f470e2ec7ceba8b7221ad431b1438bc638b29155`.
Firmware SHA-256 `9f7c43db43a7f973b475c92a77acce33722e89e297a2e779e63268755b212340`.

The host check compared both model stages on all eight inputs against the
independent oracle. Three board resets each passed five kernel checks and
twelve Wasm checks. All 96 inference and UART jobs passed validation, and
the original flash matched its pre-test digest on readback.

| Inference | Dispatch | Both deadlines met | UART completion (ms) | Inference completion (ms) |
| --- | --- | ---: | ---: | ---: |
| Native Rust | Fixed priority | 15/24 | 1.119 | 0.368 |
| Native Rust | MeldRT | 24/24 | 0.754 | 1.133 |
| Rust model in Wasm | Fixed priority | 15/24 | 325.769 | 325.027 |
| Rust model in Wasm | MeldRT | 24/24 | 5.690 | 326.065 |

Completion times are medians over the nine jobs with a second inference
stage per mode. Deadline counts cover all 24 jobs per mode. The native-only
image also cross-built, and offline replay verified this capture and the
[earlier interpreter result](stm32f407-rust-wasm.md).
