# MeldRT integration in Hepha

The portable policy and its 30 tests come from MeldRT commit
`3c133425edef96f1fa5aa4515d898bc3c12cafca`. The policy is compiled as a Rust
module of the Hepha kernel. Its inputs are values describing work, deadlines,
progress, and pending wire traffic. [Policy source](../firmware/src/kernel/meldrt.rs)

| Mechanism | Integration |
| --- | --- |
| Runtime result and deadline-aware continuation dispatch | The STM32F407 inference thread publishes its observed prefix duration and continuation requirement. The Hepha kernel runs MeldRT's released-checkpoint decision and hands off to the ready UART thread when the decision and native priority rules permit. Capture replays those decisions against the recorded inputs. |
| UART record arbitration | The Rust sender calls the original record-stream policy before transmitting queued frames. Startup checks exercise two real frames with enough slack to send the shorter record first, and a tight deadline that requires sending the earlier record first. [UART path](../firmware/wire.rs) |
| Mailbox, task notification and task finish | Rust mailboxes carry round IDs to inference and UART. The tasks notify the supervisor when they finish a round. The board checks FIFO capacity, priority changes on notification, and rejection of a notification to a finished task. Finished tasks keep their fixed stacks reserved until reset. [Kernel IPC](../firmware/src/kernel/ipc.rs) |
| CPU ordering, branch lookahead and lifecycle checks | The corresponding policy functions and original tests are in the Hepha library. The workload runs the released-checkpoint decision on one inference continuation and one UART task. A workload with multiple model reports and incremental release events would exercise these additional policies. |
| Full NNoM and TFLM campaigns, Zephyr drivers, ESP32 and MPU probes | These experiments use the original MeldRT images and board adapters. The Hepha board image uses a two-stage integer model, its Rust UART path, and the Wasm interpreter's software memory isolation on STM32F407. |

The UART deadline is 1 ms for native inference and 10 ms for interpreted
inference, measured from the round release. The corresponding report budgets
are 6 ms and 1.5 s. At a checkpoint that requires refinement, the report
estimate is 64 times the observed prefix cost. That estimate reflects the 64
classifier calls in refinement. UART service is budgeted at 800 microseconds
for the eight-byte frame. These are workload parameters for this experiment.
