# STM32F407 Rust Wasm and MeldRT validation

Hepha ran its Rust Wasm interpreter at 84 MHz with a 1 kHz kernel tick.
Firmware SHA-256 `7a20c7c9b8ee1b3ad3812e0aa447cece92ccd4fd7401ba45dfde68e323517b16`.
The model Wasm bytes match the previous board image.

Three independent resets each passed five native kernel checks and twelve
Wasm checks, including memory bounds, import and start rejection, fuel
exhaustion, and state cleanup. All 96 inference and UART jobs passed the
prediction and transmission checks. Replay reproduced the MeldRT handoffs
from the recorded deadlines and runtime cost estimates.

| Inference | Dispatch | Both deadlines met | UART completion (ms) | Inference completion (ms) |
| --- | --- | ---: | ---: | ---: |
| Native | Fixed priority | 15/24 | 2.370 | 1.627 |
| Native | MeldRT | 24/24 | 0.771 | 2.389 |
| Rust Wasm | Fixed priority | 15/24 | 328.298 | 327.556 |
| Rust Wasm | MeldRT | 24/24 | 5.734 | 325.790 |

The medians use the nine jobs with a second inference stage in each mode.
The deadline counts cover all 24 jobs per mode. For the same model under
fixed priority, the previous WAMR image reported 146.273 ms median inference
completion for the long branch. The current Rust interpreter takes 327.556 ms
for that branch. [Previous results](stm32f407-hepha.md)

Five interpreter tests, thirty original MeldRT tests, and four scheduler
tests passed on the host. All eight model inputs and their refinements matched
the independent oracle in a host check. The native-only image cross-built.
Offline replay preserved the three earlier capture formats, and the board's
original flash matched its pre-test digest on readback.
