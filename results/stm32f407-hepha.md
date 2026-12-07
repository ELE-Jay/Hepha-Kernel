# STM32F407 in-tree kernel validation

The STM32F407 ran Hepha's in-tree Rust kernel at 84 MHz with a 1 kHz tick
and the bundled WAMR 2.4.6 interpreter. Firmware SHA-256
`5ecc373e72707ceb8db800e03bda3e5929f59900c8269bccce982321a88fa577`.

All three independent resets passed five kernel checks and twelve WAMR checks
per reset. The kernel checks covered CCM allocation and release, semaphore
timeout and token limits, release before a deadline, SysTick preemption of
a running lower-priority thread, and preservation of floating-point registers
across context switches. Four host-side tests also passed, covering priority
wake order, tick rollover, equal-priority rotation, and bounded handoff.

All 96 inference and UART jobs passed the prediction oracle, UART completion,
and dispatch checks. Each median below uses nine jobs that invoked a second
inference stage. UART completion includes transmission of the final stop bit.

| Execution | Scheduling | UART completion (ms) | Inference completion (ms) |
| --- | --- | ---: | ---: |
| Native | Fixed priority | 2.370 | 1.628 |
| Native | Checkpoint | 0.771 | 2.390 |
| WAMR | Fixed priority | 147.015 | 146.273 |
| WAMR | Checkpoint | 2.996 | 146.943 |

The native-only image also cross-built. Offline replay verified the new
capture and both earlier firmware records. Full flash readback after the
capture matched the board's pre-test digest.
