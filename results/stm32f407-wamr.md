# STM32F407 runtime integration check

Measured on December 7, 2026. The STM32F407 ran the pinned RusT-thread port at 84 MHz with a 1 kHz tick and the WAMR 2.4.6 classic interpreter. Firmware SHA-256 `8418a1cb0e43d4e5663aa35627acfba01b07f418618d115cc32244c0d04c6910`.

Three independent resets passed both native kernel checks and all twelve WAMR checks per reset. The native checks allocated and freed an object in the CCM kernel heap and verified a semaphore wakeup from the native SysTick timer path.

| Check | Observed result on each reset |
| --- | --- |
| Inference and memory access | The guest matched the native integer result and could read and write within its linear memory. An access beyond the fixed page trapped, and the host sentinel retained its value. |
| Admission and limits | The host refused imports, automatic startup code, an incompatible export signature, and a zero instruction budget. The guest could not grow its page. A long-running loop reached its instruction budget and trapped. |
| Module lifecycle | The host closed a trapped instance. A subsequent load started with cleared memory and produced the expected inference result. A separate counter module retained state between calls, then started at zero when reloaded. |

All 96 inference and UART jobs passed the independent prediction, transmission, and dispatch checks. The following medians use the nine jobs with a second inference stage in each mode. UART completion includes transmission of the final stop bit.

| Execution | Scheduling | UART completion (ms) | Inference completion (ms) |
| --- | --- | ---: | ---: |
| Native | Fixed priority | 2.403 | 1.631 |
| Native | Checkpoint | 0.778 | 2.398 |
| WAMR | Fixed priority | 145.587 | 144.814 |
| WAMR | Checkpoint | 2.976 | 145.568 |

The native-only firmware also cross-built. Offline replay verified all three resets for the measured WAMR image and the archived initial image. The board's original flash was restored and matched its pre-test digest on full readback.
