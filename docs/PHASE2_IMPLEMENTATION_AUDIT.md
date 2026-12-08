# Hepha Phase II implementation audit

The starting revision is `6278b44f4b559dd7cb0fe3df8dc006661acb8dee`.
The Phase I archive, its source archive and the MeldRT freeze are bound in
`phase1-baseline.json` on leon. New runs are indexed in the Phase II
directory. The historical boards, workloads and verdicts keep their
original identities.

| Capability | Source at the starting revision | Phase II requirement |
| --- | --- | --- |
| Native Rust threads | `firmware/src/kernel/scheduler.rs` maintains eight slots, priority order, timed waits, notifications and a bounded voluntary handoff. `arch.rs` restores the selected Cortex-M context. | Continue to use this scheduler for every dispatch. |
| Inference jobs | `coordination.rs` stores a generation-bound Ticket, release/deadline, dependency, stage, observed duration, predicted CPU work and pending UART bytes. `begin`, `checkpoint`, `snapshot` and `finish` enforce the current job's sequencing. | Represent completion, legal exits, suspension, cancellation and timeout explicitly. Retire active state when its owner exits. |
| Early output | `co_schedule.rs` uses a labelled branch in a two-stage test. `mnist.rs`, `acoustic.rs` and the TFLM replay run their original complete models. | Add a trained classification head at an intermediate activation. Bind its calibrated margin gate and verify the emitted output. |
| Checkpoint and resume | `sensor_stages.rs` observes real TFLM operator returns. PendSV can resume the same thread and live interpreter. The adapter permits handoff after an operator. | For a resumable engine, make the cursor and intermediate activations explicit and validate their owner and generation before resuming. |
| Long uninterruptible computation | The first relevant ASC TFLM operator took about 18.7 ms in the archived two-thread experiment. | Keep the same TFLM operator stream for the native RTOS comparison. Test bounded sub-operator slices on an engine that can materialize its progress. |
| UART and DMA | `uart_dma.rs` records DMA completion and USART transmission completion. The historical sensor workload intentionally uses 50 Hz polling UART. | Preserve the original endpoint and release policy for each appropriate comparison. |
| ESP32 | `firmware/esp32/src/smp_port.rs` owns one run queue and CCOUNT timer per core, fixed affinity, cross-core notifications and a shared LACT clock. | Carry a legal inference continuation to an eligible core with a single owner and an explicit transfer record. |
| Isolation | `user.rs` keeps MPU domains and mailbox grants privileged. The last experiment replays hardware permission checks and measures a normal prediction RPC. | Keep those services intact. Checkpoint control remains privileged until a defined isolated adapter grants the transition. |
| Runtime resources | Phase I archives image sections and reserved stacks, plus bounded trace and timing records. | Observe dynamic allocation peaks and stack high-water separately. Record energy only when a meter and measured supply path are present. |

The available test hardware on leon includes the STM32 ST-LINK and an
ESP32 USB-UART. The Phase I processor identities and firmware receipts
provide the board guards. Replays and builds use leon storage.
