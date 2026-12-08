# MeldRT integration in Hepha

The portable policy and its 30 tests come from MeldRT commit
`3c133425edef96f1fa5aa4515d898bc3c12cafca`. The policy is compiled as a Rust
module of the Hepha kernel. Its inputs are values describing work, deadlines,
progress, and pending wire traffic. [Policy source](../firmware/src/kernel/meldrt.rs)

| Mechanism | Integration |
| --- | --- |
| Runtime result and deadline-aware continuation dispatch | The STM32F407 inference thread publishes its observed prefix duration and continuation requirement. The Hepha kernel runs MeldRT's released-checkpoint decision and hands off to the ready UART thread when the decision and native priority rules permit. Capture replays those decisions against the recorded inputs. |
| UART record arbitration | The Rust sender calls the original record-stream policy before transmitting queued frames. Startup checks exercise two real frames with enough slack to send the shorter record first, and a tight deadline that requires sending the earlier record first. The F407 driver waits for both DMA completion and USART wire completion, with separate timestamps. [UART path](../firmware/wire.rs) |
| Mailbox, task notification and task finish | Rust mailboxes carry round IDs to inference and UART. The tasks notify the supervisor when they finish a round. The board checks FIFO capacity, priority changes on notification, and rejection of a notification to a finished task. Finished tasks keep their fixed stacks reserved until reset. [Kernel IPC](../firmware/src/kernel/ipc.rs) |
| CPU ordering, branch lookahead and lifecycle checks | Two native inference threads on STM32F407 publish separate records. The report thread uses the original incremental branch policy, validates the epoch and stage transitions, and updates the policy with observed model completion and the live UART backlog after a timer releases the peer. [Two-stream workload](../firmware/multimodel.rs) |
| Hardware memory protection | STM32F407 executes a native classifier in unprivileged thread mode with an MPU-mapped stack and output region. The control checks rejection of a write to an unmapped peer-data region, the expected fault address, peer-data integrity, and subsequent successful work. This bounded call runs during initialization. General per-task MPU domains and syscall authorization have yet to be added to Hepha. [MPU control](../firmware/mpu.rs) |
| ESP32 | The Xtensa entry points bind the original architecture's timer and software interrupt mechanism to the shared Hepha scheduler. Firmware runs on PRO CPU and timestamps UART TX-done separately from prediction completion. [ESP32 port](../firmware/esp32/src/port.rs) |
| Original NNoM and TFLM workloads | Rust executes the archived MNIST and int8 acoustic graphs using their original weights and input tensors. The visual and acoustic threads publish to a physical UART. The replay binds each result to the archived engine's expected label, output digest, and class margin. |

The UART deadline is 1 ms for native inference and 10 ms for interpreted
inference, measured from the round release. The corresponding report budgets
are 6 ms and 1.5 s. At a checkpoint that requires refinement, the report
estimate is 64 times the observed prefix cost. That estimate reflects the 64
classifier calls in refinement. The scheduling forecast charges 30 microseconds
of CPU setup and 695 microseconds of wire service for an eight-byte 8N1 frame at
115200 baud. The capture records actual transmit-complete times.

## Original TinyML fixtures

The MNIST replay covers the twenty-eight by twenty-eight input and three
convolution/pool blocks of the NNoM 0.4.1 fixture, its two dense layers, and Q7
softmax. It includes the ten original images and all thirty masked variants.
The acoustic replay covers the archived int8 ASC model used by the TFLM
workload matrix, with four recorded tensors. The Rust acoustic softmax uses
a quantized exponential lookup. Output matching is checked for the archived
inputs. The Rust replays preserve these specific models and data, with
their own runtime costs. The original full-matrix results stay associated
with the original engines and board builds.

On the machine that holds the original data, prepare the fixtures and bind
the original five-column oracle files as `mnist-oracle.txt` and
`asc-oracle.txt` in the same directory. The extraction scripts record
input hashes. Keep the prepared tensors and oracle files with the experiment.

```sh
python3 tools/prepare_mnist.py --weights "$MNIST_WEIGHTS" --images "$MNIST_IMAGES" --output "$FIXTURES"
python3 tools/prepare_acoustic.py --model "$ASC_TFLITE" --inputs "$ASC_INPUTS" --output "$FIXTURES"
python3 firmware/build.py --arm-bin "$ARM_BIN" --tinyml-dir "$FIXTURES" --output "$F407_BUILD"
cp "$FIXTURES"/*-binding.json "$F407_BUILD/"
python3 tools/tinyml_capture.py --build "$F407_BUILD" --oracles "$FIXTURES" \
    --output "$F407_RUN" --board-reference "$F407_REFERENCE"
python3 tools/tinyml_capture.py --replay --build "$F407_BUILD" --oracles "$FIXTURES" --output "$F407_RUN"
```
