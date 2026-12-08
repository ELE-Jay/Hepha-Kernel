# Hepha Phase II experimental protocol

Run all builds, datasets, measurements and evidence replays on leon.
Use the Phase I archive as a read-only reference. Freeze the input order,
firmware, timing conditions and output oracle for each new run. Repeat
each main comparison on three independent board resets, with full
readback of the original Flash after the session.

## P1 image exit quality

Use the archived Q7 NNoM MNIST trunk and final classifier in the existing
Rust implementation. Train a separate affine classifier on spatially
pooled first-block activations. Quantize the new weights to signed int8,
and compare integer logits. Use the original `round(pixel * 127 / 255)`
preprocessing. The two exits are a branch classifier and the original
complete classifier. The branch design follows the established early-exit
pattern. [BranchyNet](https://arxiv.org/abs/1709.01686)

Fix train, calibration and test indices before fitting the branch.
Train and calibrate on disjoint subsets of the distributed training
split. Use a separate test split for the new branch and margin gate.
Choose the highest calibration coverage with at least 30 accepted
examples, at least 98% accuracy on those exits and at most a one-point
loss in overall accuracy relative to the full path. Freeze the chosen
margin before evaluating the test split or MCU results. The quality
requirement is an empirical operating point for this workload.
The legacy network's original training provenance is separate.
[MNIST IDX mirror](https://github.com/cvdfoundation/mnist)

The first calibration failed the one-point test requirement. The
confirmation holds its trained coefficients fixed and requires 99.5%
accuracy among calibration exits and at most a half-point calibration
loss. It binds the next 1,200 indices in the seeded test order before
computing predictions on them. Use the first 24 confirmation indices
for board evaluation. This procedure retains both outcomes and keeps
the final gate independent of the confirmation labels.

Implement a paired full-path and quality-gated arm in the same image.
Record the branch margin, output digest, exit and measured board cycles.
Ground-truth labels establish accuracy. The continuous host model
supplies the corresponding integer-output oracle. Using host output
allows bitwise correctness checks, while the board provides execution
cost. Reset is the repeat unit. Report latency percentiles and exit
distribution with the number of distinct inputs.
The target runs at 168 MHz with a 1 kHz tick and a 750 ms image deadline.

## Mixed scheduling and native comparison

The first STM32F407 mixed case uses two native inference workers with
private workspaces and one timer-released UART DMA transmit. The first
worker uses the frozen exit gate. The second runs the full graph.
Use the first six paired inputs of the frozen board stream and the
next image for the second worker. The tick releases a 16-byte
115200 8N1 packet at a phase of 5, 20 or 35 ms, with a 20 ms deadline
from release. The two model deadlines are 250 ms. Each model body has
a 125 ms planning budget derived before the mixed run from the
whole-graph and tile measurements.

Counterbalance the fixed model-first, fixed UART-first and unified
policies at 168 MHz. All have the same head, engine tiles, clock,
work sizes and releases. UART-first uses the highest native worker
priority and is the tuned priority control. Unified uses the lower
UART priority and checks whether granting an earlier, bounded slot
will allow the peer to meet its deadline. Only eligible, committed
tiles may suspend. Per-unit measured durations include any observed
interruptions within the brackets. The packet endpoint is USART
transmit complete after DMA.

Use an unchanged full path and frozen output-quality gate across
policies. Keep normal preemption and compare the complete system with
native Rust priority scheduling under identical releases and deadlines.
Trace dispatch, legal boundary, suspension, resume and UART/DMA completion.
For the separate TFLM comparison, retain the exact archived HAR and ASC
tensors, operator sequence, 50 Hz UART and the 12 ms and 46 ms model
deadlines. The native RTOS arms must each have two actual model threads.
The native control repeats each of the two priority orders on both
recorded release schedules in three resets. The UART worker always
has higher priority than both inference workers. The archived
C++ TFLM object provides both model interpreters and operator callbacks.
Each firmware's SRAM sections are checked before loading, verified
after loading and discarded on reset. The capture checks the original
Flash before and after the session. The Hepha comparison uses the
previously captured same-topology Phase I arms.

Report physical endpoint, counts and reset-level results before
combining compatible runs. Report actual allocated RAM and stack
high-water separately from image section sizes. Record the power
measurement boundary and equipment if a physical power run is possible.

## ESP32 mixed workloads and core placement

Use a classic ESP32 with both 240 MHz cores, a 1 kHz kernel tick and
external USART0 at 115200 8N1. Use the frozen Phase II image fixtures
and the int8 two-head model fitted on FSDD v1.0.10 zero and one
recordings. Training, calibration and test recording indices are
separated within each speaker. The held-out cohort contains 60
recordings. The board compares integer output digests against the
full or gated path specified by each fixture and workload.
[FSDD v1.0.10](https://github.com/Jakobovski/free-spoken-digit-dataset/releases/tag/v1.0.10)

The W1 through W7 sweep varies one to three model workers and one to
two OS workers. The host sends three consecutive eight-byte UART
commands in W6 and a single command in the other workloads. W7 releases
the second image task after twelve ticks, requests full speech
inference and sets the image A and speech deadlines to 175 ms and 40 ms.
The remaining model deadline is 350 ms. The UART response deadline is
20 ms from the later of observed RX IRQ or the corresponding model
finish. The endpoint is physical UART transmit complete. All final
bytes are verified on the host after a real RECEIVE IRQ on the board.

The separate placement experiment uses three models, two release
phases and three camera B policies in one firmware. Camera A is released
immediately or after ninety ticks. Camera B starts on PRO in the
dynamic arm. At the committed first-block checkpoint, dynamic
placement requires another ready job on PRO, an idle APP scheduler,
a free transfer slot and 180 ms of refinement budget plus a 1 ms
transfer allowance. Fixed PRO and fixed APP use the same workloads
and accept the same outputs and deadlines. A native UART worker can
start on APP if the PRO queue is busy and APP is free. The transmit
owner is acquired once per report. The core records share the latched
hardware timebase.

## Sustained STM32F407 resource measurement

Run twenty repetitions of the eighteen-window mix per reset. Add
a native 20 ms task reading the internal temperature sensor through
ADC1 with a 480-cycle acquisition time and the APB2 clock divided
by six. Retain a full trace for the first repetition. Each later
repetition checks both model digests against the first oracle-verified
repetition. The UART endpoint remains the DMA-backed USART transmit
completion. Report elapsed duration and any deadline misses by arm.
[STM32F407 reference manual, ADC1 temperature channel](https://www.st.com/resource/en/reference_manual/rm0090-stm32f407-advanced-armbased-32bit-mcus-stmicroelectronics.pdf#page=415)

The allocator records the greatest concurrent block capacity before
each allocation returns. The fixed application range includes the
observer. Add the handler stack reservation once. Report touched
stack extent separately from reserved size using painted stack
watermarks. The scheduler counter brackets Rust context selection
and restoration checks. The ADC cadence and scheduler tallies cover
the full run. No external input-power meter was attached.
