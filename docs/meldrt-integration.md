# MeldRT integration in Hepha

The portable policy and its 30 tests come from MeldRT commit
`3c133425edef96f1fa5aa4515d898bc3c12cafca`. The policy is compiled as a Rust
module of the Hepha kernel. Its inputs are values describing work, deadlines,
progress, and pending wire traffic. [Policy source](../firmware/src/kernel/meldrt.rs)

| Mechanism | Integration |
| --- | --- |
| Runtime result and deadline-aware continuation dispatch | The STM32F407 inference thread publishes its observed prefix duration and continuation requirement. The Hepha kernel runs MeldRT's released-checkpoint decision and hands off to the ready UART thread when the decision and native priority rules permit. Capture replays those decisions against the recorded inputs. |
| CPU ordering, branch lookahead, lifecycle checks and record-wire arbitration | The complete portable policy and its original tests run inside the Hepha source tree. The board workload exercises continuation dispatch with one pending UART frame. Multi-stream arbitration and lookahead are covered by the policy tests. |
| Native dispatch, synchronization and timing | Hepha's own Rust thread scheduler, semaphores and tick-driven timeouts supply these services on STM32F407. |
| Full NNoM and TFLM campaigns, Zephyr drivers and MPU probes | These experiments belong to their original MeldRT images. The current Hepha image validates the policy with two-stage integer inference and real UART transmission on STM32F407. |

The UART deadline is 1 ms for native inference and 10 ms for interpreted
inference, measured from the round release. The corresponding report budgets
are 6 ms and 1.5 s. At a checkpoint that requires refinement, the report
estimate is 64 times the observed prefix cost. That estimate reflects the 64
classifier calls in refinement. UART service is budgeted at 800 microseconds
for the eight-byte frame. These are workload parameters for this experiment.
