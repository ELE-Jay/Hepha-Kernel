# Hepha Phase II evaluation

| Phase | Verified evidence |
| --- | --- |
| P0 baseline and design | Source audit at `6278b44`. The Phase I archive, source and MeldRT freeze are bound on leon. The new interfaces and the first measurement protocol are documented. |
| P1 multi-exit image model | Three STM32F407 resets verified the two exit paths for 24 frozen images. Both arms produced 72 correct outputs. The quality-gated arm took the early exit 60 times. |
| P2 resumable inference | Three STM32F407 resets verified 72 suspensions, native UART dispatches, and continuation through all 67 units. Three subsequent resets compared every output byte of 24 pairs. |
| P3 unified mixed scheduling | Three STM32F407 resets with two native image workers and timer-released UART DMA. Evaluated both fixed-priority orders alongside the full scheduler. |
| P4 native TFLM comparison | FreeRTOS, Zephyr and RT-Thread completed 12 matched resets each. The Phase I Hepha dual-worker arms were reused by their original hashes. |
| P5 complex loads | Three ESP32 resets covered W1 through W7. Both trained models, real UART command bursts and three-model workloads completed. STM32F407 additionally ran periodic ADC sampling alongside inference and DMA. |
| P6 dynamic core placement | Three ESP32 resets covered fixed PRO, fixed APP and dynamic placement on two release schedules. Verified live activation ownership and physical UART from either CPU. |
| P7 resources and stability | Three STM32F407 resets measured the configured mixed image's peak allocated RAM, individual stack touch, and sustained progress with ADC and serial traffic. A separate three-reset MPU regression verified fault containment. |
| P8 final evidence replay | Replayed the frozen firmware and input bindings, all reported hardware records, and the Flash restoration receipts in a separate directory on leon. Generated five trace-based timelines with PDF and editable SVG outputs. |

See the [implementation audit](docs/PHASE2_IMPLEMENTATION_AUDIT.md),
[scheduling design](docs/HEPHA_UNIFIED_SCHEDULING.md),
[checkpoint design](docs/INFERENCE_CHECKPOINT_DESIGN.md) and
[experiment protocol](docs/PHASE2_EXPERIMENT_PROTOCOL.md).
Raw evidence and build packages reside on leon.

## P1 image results

On STM32F407, the paired full and quality-gated arms had median response
times of 110.942 ms and 36.701 ms. Their P95 values were 110.996 ms and
111.278 ms. The latter includes images that evaluated the early head and
then ran the remaining layers. The same 24 images were used on each
reset. The software tests checked legal exit positions, margin
admission and the deadline at that boundary.

The first gate lost 1.33 percentage points relative to the full model on
its host test partition and was retained as a failed quality control.
Conservative recalibration kept the trained head and used a disjoint
host test partition. It accepted 969 of 1,200 requests early, of which
964 were correct. Full-path accuracy was 1,190/1,200. Quality-gated
accuracy was 1,188/1,200, a difference of 0.17 percentage points.

## P2 continuation

Eight frozen inputs completed in both arms on each reset. The paired
program sent three physical UART frames per input. The continuation arm
saved its cursor at three designated tiles and resumed the same native
worker after UART dispatch. All 48 reported labels, margins and output
digests matched the whole-graph reference. The trace shows every unit
beginning and ending once. A separate three-reset follow-up captured
the ten Q7 output bytes and verified all 24 continuous and resumed
pairs byte for byte.
Save and resume took 12.298 µs and 2.256 µs at the median, respectively.
The persistent cursor token was 12 B. The 4,312 B workspace holds a
784 B input and 3,528 B of intermediate activations. It kept its
contents across the switch. The longest observed tile took 9.262 ms.

Continuous and interrupted median inference times were 111.657 ms and
111.830 ms. This intervention validates continuation and its cost. It
uses predetermined handoffs. The first checker stopped after one
capture because it excluded a legitimate supervisor dispatch during a
handoff. The corrected replay verified that capture and added only the
two remaining independent resets. Source, both readback proofs and all
raw records remain bound on leon.

## P3 unified scheduling under real UART traffic

| Scheduler | Joint on time | UART P50 | UART P95 | Joint P50 |
| --- | ---: | ---: | ---: | ---: |
| Fixed, model first | 6/18 | 20.493 ms | 35.719 ms | 152.082 ms |
| Fixed, UART first | 18/18 | 1.422 ms | 1.423 ms | 152.068 ms |
| Unified | 18/18 | 1.848 ms | 2.115 ms | 152.716 ms |

The unified policy recovered twelve missed UART deadlines relative to
the matching model-first priorities. It granted one continuation
handoff in each window. The tuned UART-first control achieved the same
joint feasibility and finished about 0.43% faster at the median.
All arms produced the same correct outputs. The gated worker used its
early exit for all six selected inputs. The second worker executed the
complete model in every trial. The cohort therefore tests coexistence of
early and full execution in one workload.

## P4 native dual-thread TensorFlow Lite Micro

| Kernel and policy | Joint on time | HAR misses | ASC misses | UART misses |
| --- | ---: | ---: | ---: | ---: |
| FreeRTOS, ASC first | 0/6 | 6 | 0 | 0/600 |
| FreeRTOS, HAR first | 3/6 | 0 | 3 | 0/600 |
| RT-Thread, ASC first | 0/6 | 6 | 0 | 0/600 |
| RT-Thread, HAR first | 3/6 | 0 | 3 | 0/600 |
| Zephyr, ASC first | 0/6 | 6 | 0 | 0/600 |
| Zephyr, HAR first | 0/6 | 0 | 6 | 0/600 |
| Hepha, phase aware | 3/6 | 3 | 0 | 0/600 |

All comparisons use the original recorded releases, model objects,
TFLM operator sequence, 168 MHz clock, 50 Hz UART, and 12 ms HAR and
46 ms ASC deadlines. The three native implementations each have two
separate model workers and one native UART worker. Their binaries run
from SRAM with the ASC arena in CCM. The Hepha row retains its Phase I
firmware and trace identity. This experiment ties the best native joint
success rate and changes which model meets its deadline.

## P5 mixed workloads

| Workload | AI workers | OS workers | Joint on time | Early exits | Median window |
| --- | ---: | ---: | ---: | ---: | ---: |
| W1 | 1 | 1 | 3/3 | 3 | 36.474 ms |
| W2 | 1 | 2 | 3/3 | 3 | 35.046 ms |
| W3 | 2 | 1 | 3/3 | 6 | 35.889 ms |
| W4 | 2 | 2 | 3/3 | 6 | 35.865 ms |
| W5 | 3 | 2 | 3/3 | 6 | 179.419 ms |
| W6, three-command burst | 2 | 2 | 3/3 | 6 | 38.270 ms |
| W7, staggered camera and different deadlines | 3 | 2 | 3/3 | 3 | 179.322 ms |

The ESP32 returned 42 verified physical UART frames. On W6, the controller
consumed all three 8-byte host commands and used the last command's threshold.
The spoken-digit graph has two trained heads. On its 60 held-out
zero/one recordings, both the complete and calibrated gated paths
classified all clips correctly. W7 requested complete speech inference
and checked its independently computed logits. Image fixtures retained
the P1 confidence margin. The MCU workloads use recorded model inputs.
The STM32F407 acquired fresh on-chip temperature ADC samples in the
sustained workload below.

## P6 multicore continuation and UART placement

| Release schedule | Camera B placement | Joint on time | Median window | Image migrations | UART frames on APP |
| --- | --- | ---: | ---: | ---: | ---: |
| Simultaneous | Fixed PRO | 3/3 | 181.892 ms | 0 | 0 |
| Simultaneous | Fixed APP | 3/3 | 144.038 ms | 0 | 0 |
| Simultaneous | Dynamic | 3/3 | 144.261 ms | 3 | 3 |
| Camera A staggered | Fixed PRO | 3/3 | 180.905 ms | 0 | 0 |
| Camera A staggered | Fixed APP | 3/3 | 144.373 ms | 0 | 0 |
| Camera A staggered | Dynamic | 3/3 | 179.297 ms | 0 | 9 |

The same board, images and model outputs are used across placement
policies. The dynamic control began on PRO. When that core had another
ready job, APP was available, and the inference deadline had sufficient
slack, it published the first-block activation and transferred
exclusive ownership. APP continued the same graph under the same deadline
on its own worker stack. The three save-to-resume intervals were 115,
114, and 115 µs. The simultaneous dynamic arm completed 20.7% sooner
than fixed PRO and about 0.15% later than fixed APP. The staggered
control exposes the policy's ready-state horizon. The later model was
still sleeping at the transfer point, so Camera B stayed on PRO and
took longer than the best fixed placement.

The UART controller selected the available core before TX started and
serialized ownership of the physical UART. RX interrupt handling remained
on PRO. All 54 output frames checked against physical capture. The first
ESP32 restoration write completed, but the full readback output failed
while staging the output with less than 4 MiB of disk space available.
The subsequent readback in a RAM-backed directory matched all 4 MiB of
pre-run Flash. The three trial captures were reused.

## P7 sustained mixed execution and resource use

Each STM32F407 reset ran 360 windows over 54.846 s. In total, both
model tasks completed 2,160 oracle-checked outputs. The ADC captured
8,226 on-chip sensor samples. The largest observed sampling gap was
20.028 ms against its 20 ms nominal period. Unified and tuned UART-first
each met all 360 joint deadlines in their own arms. Model-first met
159/360, with 201 UART misses. The trace includes 360
continuation handoffs in the unified arm. This covers observed progress
over the registered run length. Admission and the measured longest
tile bracket of 9.441 ms bound the interpretation of the latency.

| Quantity in the instrumented STM32F407 image | Result |
| --- | ---: |
| Flash binary | 180,172 B |
| Static application RAM, including measurement buffers | 90,068 B |
| Peak live heap block capacity, including native stacks | 26,624 B |
| Reserved handler stack | 8,192 B |
| Peak allocated RAM | 124,884 B |
| Stack bytes touched by each image worker | 1,892 B |
| Supervisor stack bytes touched | 908 B |
| Lower and higher priority UART stack bytes touched, each | 568 B |
| ADC and idle stack bytes touched | 140 B and 76 B |
| Handler stack bytes touched | 520 B |
| Mean / maximum Rust context selection bracket | 4.289 / 5.804 µs |

The peak uses the fixed application regions, reserved handler stack
and maximum concurrent allocator block capacity. The extent of touched
stack memory is measured separately and stack reservations are counted
once. Allocator backing capacity and capture buffers are recorded in
the witness. The selector bracket includes the Rust selection and
context checks. The handler stack watermark includes the seeded
startup boundary.

The Phase II ports ran trusted native model adapters. In three fresh
STM32F407 MPU resets, four memory-permission fixtures per reset produced
contained MemManage faults. Two protected tasks per reset completed
with their own activation seeds and FPU context after the faults.
All nine invalid grant requests were denied. Host checks passed for
the inference lifecycle (5), scheduler (8) and Rust Wasm interpreter (5).
The ESP32 trace verifies exclusive continuation and UART ownership
within the trusted runtime. Hardware task isolation was tested on
STM32F407. Peak allocation and stack measurements above also refer to
that board. Phase II energy measurement remains pending instrument
availability.

## P8 evidence and interpretation

The largest measured time improvement comes from the calibrated early
exit on the image cohort. Deadline-aware handoffs preserve the model
output while bringing UART forward against the model-first policy.
The faster fixed-priority and fixed-affinity controls set the relevant
comparison for claims about efficiency. In the measured fixed-load
windows, their best settings matched or exceeded the unified
policy's joint completion. On ESP32, the staggered release shows how
the current placement rule can overlook a future ready task.

Run [the replay entry point](tools/phase2_replay.sh) on leon with the
Phase II archive, Phase I manifest root, original STM32 workload archive
and the ESP32 Python interpreter. It verifies archived bindings and
recomputes the reported results without a hardware connection.
[The plotting entry point](tools/plot_phase2_traces.py) reads those
records and produces the joint execution, early exit, continuation,
physical UART, cross-core and RTOS comparison panels. The trace
locations and digests are stored next to the figures.
