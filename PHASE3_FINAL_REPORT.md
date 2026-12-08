# Hepha Phase III

Phase III starts from `f054ad099c0b37fe163bba43df67143eb457e507`.
The new comparisons share the frozen Phase II model arithmetic, early-exit
gates, replay inputs and output oracles. The earlier C++ TFLM, MeldRT and
Phase II experiments retain their own firmware and result identities.

## Same-model system comparisons

All four STM32F407 configurations completed all 540 joint windows on time.
Each configuration offered 1,080 model jobs across ten independent resets.
The ADC task read the board's internal temperature channel. The communication
endpoint was the USART transmit-complete event following DMA.

| STM32F407 configuration | Joint on time | Completion P50 / P95 / max (ms) | UART P50 / P95 (ms) |
| --- | ---: | ---: | ---: |
| Hepha, trusted Rust unified runtime | 540/540 | 148.710 / 222.370 / 222.500 | 1.777 / 2.161 |
| FreeRTOS, native priorities and workers | 540/540 | 145.335 / 219.215 / 219.299 | 1.405 / 1.408 |
| Zephyr, native priorities and workers | 540/540 | 145.076 / 218.727 / 218.924 | 1.404 / 1.408 |
| RT-Thread, native priorities and workers | 540/540 | 146.774 / 222.087 / 222.123 | 1.409 / 1.413 |

Zephyr had the lowest P50. Hepha took 2.50% longer at P50 and performed 540
explicit suspensions. The UART figures explain part of this difference. The
native priority assignment dispatched the sender directly. In Hepha, the
UART queue wait had a P50 of 379 µs and a P95 of 765 µs. The instrumentation
and scheduler paths differ between images. The experiment does not isolate
the per-switch causal effect of any individual mechanism.

In the first reset's 18 traced windows, Hepha and Zephyr had essentially
the same 1.397 ms wire service time. The UART queue medians were 474 µs
and 7.5 µs respectively. Image A's on-core brackets after removing
recorded IRQ slices were 37.557 and 35.646 ms, while image B's were
110.731 and 109.066 ms. The later B start also inherits time spent
executing A. The trace therefore identifies both a UART dispatch gap and
an inference-path cost difference. The released JSON keeps dispatch
wait, off-core time, recorded IRQ time and the two physical UART
segments distinct.

The original ESP32 full suite used 100 episodes per reset and ten independent
resets per configuration. Each cell uses the median of the ten reset medians
for latency. The underlying fixture stream includes both early and full
outputs. The controller injects real RX commands and checks all UART reports.

| ESP32 workload | Hepha joint on time | ESP-IDF FreeRTOS joint on time | Hepha completion P50 (ms) | FreeRTOS completion P50 (ms) |
| --- | ---: | ---: | ---: | ---: |
| W1 | 1000/1000 | 1000/1000 | 37.495 | 37.296 |
| W2 | 1000/1000 | 1000/1000 | 35.648 | 35.451 |
| W3 | 1000/1000 | 1000/1000 | 36.420 | 36.279 |
| W4 | 1000/1000 | 1000/1000 | 35.660 | 36.198 |
| W5 | 1000/1000 | 1000/1000 | 148.285 | 147.559 |
| W6 | 1000/1000 | 1000/1000 | 36.965 | 37.669 |
| W7, first Phase III runtime | 830/1000 | 1000/1000 | 159.490 | 158.971 |

The fields available through replay include each workload's P95 and observed
maximum, per-reset effects, model and UART responses, early exits, admitted
and offered totals, timing misses, and outputs that agree with the frozen
oracle. Both systems produced the expected outputs for all offered inputs.
The strong native controls match or beat Hepha on several conditions.
W4 and W6 favor Hepha by about 1.49% and 1.87% at P50 in the first comparison.
The controls use the same early-exit gate, so that shared gain is a model
property.

## Placement and deadline diagnosis

For the original 90-tick staggered reproduction, the dynamic P50 decreased
from 179.297 ms in Phase II to 143.995 ms after admitting the already registered
release into the decision. The updated fixed-PRO and fixed-APP controls
measured 180.468 ms and 144.376 ms. All three policies completed all three
windows on time. The three dynamic transfers took 100 to 102 µs. In the
simultaneous scenario, the updated dynamic and fixed-APP medians were
144.251 and 144.033 ms. Fixed APP remains a strong deployable strategy.

The full W7 replay identified a different contention case. All 170 original
misses were on the first image worker. Its configured deadline was 175 ms.
A delayed image-B release on PRO took priority over A and added approximately
one first-block execution before its cross-core continuation. A's longest
finish moved out to 185.140 ms. The update makes the release decision respect
the earlier pending deadline. It uses the other core at admission if that
core is available, or yields local priority to the earlier-deadline peer.
The sequential first-block transfer remains available when work has already
started and there is a worthwhile legal handoff.

In the fresh, isolated W7 comparison, Hepha and native ESP-IDF both
completed 1,000 of 1,000 windows on time and produced all 3,000 model
outputs. Hepha admitted the second image directly on APP in all 1,000
windows. Its first image's worst response was 152.638 ms under the 175 ms
deadline. Completion had a 161.121 ms P50 and 163.617 ms P95 for Hepha,
and 160.499 ms P50 and 162.486 ms P95 for FreeRTOS. The maximum observed
completion was 163.757 ms and 162.765 ms respectively. These numbers come
from the isolated W7 run. The original seven-workload figures remain in
the primary comparison.

The first repair acquisition exposed early reads of the ESP32 UART shifter's
idle flag after writing the FIFO. The capture rejected sub-wire-length
records. The corrected image waits until both the FIFO and shifter are
empty, matching the native control's hardware condition. It passed the
same physical-output and endpoint checks across all ten resets.

The separate native FreeRTOS cross-worker control used real notifications
and retained private activation. On one reset it completed 100 of 100 W5
windows and 100 of 100 W7 windows on time, with one continuation per window.
Median save-to-resume costs were 111 µs for W5 and 39 µs for W7. The stronger
fixed-APP run is the primary comparison because its completion time was lower.

An explicit deadline-pressure control offered and completed 300 W7 model
jobs. Two hundred finished after their declared deadlines and all expected
outputs and UART reports were present. The runtime completed subsequent
requests in the same run. This supports the continue-late policy under
deadline pressure. The closed-window workload does not exercise a
queue-saturated request stream.

The source supports reevaluation after each committed finer refinement tile
for the continuation study. It predicts remaining work from the measured
first-block refinement budget and the remaining operation count, with a
fixed margin. It moves exclusive activation ownership once, with the
destination worker's own stack. The stage budget is a service estimate.
The fixed core and target-idle checks keep the search bounded.

In the independently fixed 125 ms placement profile, all three policies
completed all three staggered windows on time. Dynamic, fixed APP and
fixed PRO had median completion times of 161.401, 162.750 and 186.532 ms.
Dynamic transfers took 136, 3,378 and 3,378 µs. In the two longer transfers,
the trace placed most of the interval before the destination's first
dispatch. That measured interval exceeds the study's original 300 µs
placement allowance. Its cause is unresolved at the granularity of the
recorded interrupt and dispatch events. The figures retain the interval
as observed and the frozen cost assumption is visible in the implementation.

In the separate late-target control, a fixed 64-inference speech burst
kept APP occupied at the first image checkpoint. Its 576 additional
outputs matched the frozen speech oracle. All three independent
staggered dynamic repetitions transferred after the third committed
unit, approximately 42.35 ms after the image started. Save-to-resume
took 136 to 137 µs. The image output and completed-unit sequence
were preserved across worker stacks. All three policies met all three
staggered deadlines in this control. Completion medians were 162.047 ms
for dynamic, 164.931 ms for fixed APP and 186.165 ms for fixed PRO.

## Protected mixed firmware and tile length

The STM32 protected image uses an unprivileged task with an 8,192 B private
arena and a 4,312 B resident activation workspace. An SVC validates the active
task, generation, boundary, workspace and grant. The other image worker,
ADC and UART DMA service retain their existing trust roles. Three independent
resets verified 54 protected predictions, including 45 early and nine full
outputs, and 18 event-triggered suspensions followed by valid continuation.
Each reset contained a single supervised MPU fault. Invalid buffer and grant
requests, retired or wrong-owner tokens and duplicate resume requests were
checked inside the same firmware. The native peer, ADC and UART continued.

The long compute boundary found in the trace was the third convolution and
pool, so the implementation changes that block from four to two output
pixels per tile. The coarse-to-fine timing brackets for that stage had a P95 of
9.326 to 5.451 ms and an observed maximum of 9.361 to 5.453 ms. These brackets
can include preemption. The maximum among all brackets was larger because
it also includes time spent waiting for other tasks. The 24 frozen inputs
matched byte for byte for both granularities. The unified-path median moved
from 152.716 ms to 151.710 ms in the three-reset development control. The
fine run retained 18/18 joint on-time windows for the unified policy.

Across the six paired fixture and release-phase cases, the protected
profile's median within-case completion increase was 4.691 ms, with a
range of 4.081 to 4.763 ms. This is a whole-image comparison, including
the additional enforcement checks and differences in observer and task
layout. In the separate cost image, 54 brackets between consecutive
authorized Clock SVC calls averaged 2.372 µs and had an observed maximum
of 2.405 µs.

The instrumented main STM32 comparison accounted for 128,236 B peak allocated
RAM, including observer storage. The protected short run recorded 135,060 B
under its own observer and used a different task and trace layout. Watermarks
remain separate from stack reservations. The ESP32 memory profiles identify
the linker DRAM sections, runtime allocation where present, and actual
stack touch. STM32 task MPU checks establish Cortex-M isolation. The ESP32
runtime uses trusted tasks and exclusive activation ownership.

## Sustained execution and resources

The protected STM32 firmware ran for 1,913.901 s. It checked 23,040 model
outputs and 95,695 on-chip ADC conversions. The ADC maximum observed gap
was 20.035 ms under a nominal 20 ms cadence. The run rotated three policies.
Unified and UART-first each met all 3,840 joint deadlines. Model-first met
640 of 3,840, with 3,200 UART misses and zero model misses. The protected
worker produced 9,600 early and 1,920 full outputs over the run and resumed
3,840 times after a valid event. Its usable stack reached 1,860 of 3,584 B.
The handler stack reached 868 of 8,192 B. One fault in a separate unprivileged
task was contained during the same run.

The native STM32 resource images ran the same 54-window input sequences
with their own stack-watermark observer. The following touched values
are maxima over three resets. Every model worker reserved 5,376 B
and the UART worker reserved 2,048 B.

| Native STM32 configuration | Image A touched (B) | Image B touched (B) | UART touched (B) | Explicit heap peak (B) |
| --- | ---: | ---: | ---: | ---: |
| FreeRTOS | 1228 | 1228 | 164 | 18728 of 32768 |
| Zephyr | 1192 | 1192 | 160 | Static workload stacks and queues |
| RT-Thread | 1220 | 1220 | 164 | Static workload stacks and queues |

These figures are scoped to the resource images. In particular, FreeRTOS
allocates its stacks from the heap that the allocator watermark already
counts. The native STM32 observer does not measure a common handler stack
peak. Per-image section data and the other worker watermarks are in the
archive.

The corrected ESP32 full workload ran for 1,800.690 s in one independent
boot. All 15,694 joint windows and 31,388 offered model jobs met their
deadlines and agreed with the output oracle. Its 2,242 W7 windows all
selected APP for the second image at admission. Its 2,242 migrations were
in the other windows that used cross-worker continuation. The linked DRAM
data and BSS totaled 66,056 B, including static stacks and observer. The
highest application stack use was 2,568 B of a 4,096 B reservation.
All recorded stacks retained headroom. The W7 P50 in this full sustained
mix was 159.562 ms. The mixed profile and the isolated W7 repeat retain
separate statistics.

The original ESP32 main comparison used 66,016 B across linked
`.data` and `.bss`, including its static task stack and the observer.
The IDF image reserved 20,380 B in those two DRAM sections and reported
41,948 B of allocated byte-addressable internal heap at peak. The latter
already includes five dynamic worker stacks. These figures use
different allocators and separate linker and runtime accounting.
The performance observer is included in each image's memory figures.

No power meter was enumerated on the acquisition host during these runs.
Energy remains unmeasured.

## Scope and evidence history

The tested ESP32 workers are statically provisioned. One pending transfer
uses a single slot and an unavailable transfer leaves the work on its
original core. The runs cover refusal to move, destination availability,
terminal and stale-state checks, and deadline pressure. Asynchronous worker
exit during a published transfer and open-loop queue saturation remain
unverified. The sensor input on STM32 is a physical ADC conversion and
the image and speech inputs are recorded fixtures.

The evidence archive retains the STM32 interrupted probe acquisition
and the four RT-Thread resets reused after a separate verified recovery.
It also retains the first protected trace overflow, the first ESP32
out-of-order latch trace, the early UART endpoint records and the
short prefix of the superseded ESP32 endurance run. The final
recorded images and restorations use different identifiers from those
attempts.

## Phase III acceptance record

| Task | Implementation and board evidence | Comparison scope |
| --- | --- | --- |
| 1. Same-model RTOS comparison | Full physical runs with verified fixtures and end-to-end endpoints on both boards | Three native Cortex-M RTOSes and native ESP-IDF FreeRTOS |
| 2. Integrated scheduling | Shared inference transitions, observable releases, continuation ownership, UART paths and explicit late completion | Main and deadline-pressure workloads with static workers |
| 3. Staggered placement | Original 90-tick regression, independent 125 ms validation, later checkpoint with a busy destination and W7 repair | Fixed PRO and APP controls, native cross-worker capability, and a paired isolated W7 comparison |
| 4. Compute granularity | Fine third-convolution tiles checked byte for byte, with physical dispatch and wire traces | Development comparison of coarse and fine blocks plus sustained runs |
| 5. Protected execution | Same-image protected inference, SVC checks, contained fault, ADC and UART DMA | Cortex-M MPU evidence and separately scoped protected-versus-trusted cost |

## Reproduction

Run [the offline replay](tools/phase3_replay.sh) on the evidence host using
the Phase III and Phase II archive roots. It verifies archived firmware
and fixture identities before recalculating results and regenerating
the vector timelines. See [the experimental protocol](docs/PHASE3_EXPERIMENT_PROTOCOL.md)
for build and collection commands. The private archive contains capture logs,
source bindings, numerical deltas, resource results, and failed or superseded
attempts. The source release contains the implementation and compact report. The
interpreter, lifecycle, MeldRT and scheduler suites passed 49 host tests.
