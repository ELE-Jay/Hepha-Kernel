# MeldRT port validation

These results cover the port through witness version 9. Task-level MPU
isolation was subsequently implemented and validated in a separate set of
[hardware tests](../docs/user-task-isolation.md).

Each result below uses three independent resets per firmware and board.
The original flash was restored and verified on both boards. The fixture
runner binds the compiled image, archived output references and capture
hashes. Raw recordings, prepared tensors and replay bundles are on leon.

## Scheduling, isolation and I/O

| Board | CPU configuration | Native fixed | Native MeldRT | Wasm fixed | Wasm MeldRT |
| --- | --- | ---: | ---: | ---: | ---: |
| STM32F407 | Cortex-M4F, 84 MHz | 15/24 | 24/24 | 15/24 | 24/24 |
| Classic ESP32 | Xtensa PRO CPU, 240 MHz | 3/24 | 0/24 | 15/24 | 24/24 |

Each number is the count of jobs for which both prediction and UART
completion met the configured deadlines. Native jobs have a 6 ms
prediction limit and a 1 ms UART limit. Interpreted jobs have a 1.5 s
prediction limit and a 10 ms UART limit. The ESP32 capture completed all
96 jobs and received all 96 frames. Its native send-to-TX-done interval
frequently exceeded 1 ms under these settings. The ESP32 results
establish working dispatch and capture, with a native deadline miss issue
under this workload.

The STM32F407 two-stream workload verified 18 trials, 66 model records and
their separate DMA and UART completions, six timer releases and six
incremental policy evaluations. Six early lookahead decisions dispatched
the ready peer ahead of the report prefix. The timed cases exercised the
progress policy with the observed invocation duration. Each reset also
verified the expected MPU exception during a bounded unprivileged model
call and then completed the UART workloads.

## Original model fixture replay

| Board | NNoM MNIST fixture | TFLM acoustic fixture | Verified physical frames |
| --- | ---: | ---: | ---: |
| STM32F407 | 120/120 | 12/12 | 132 DMA and USART completions |
| Classic ESP32 | 120/120 | 12/12 | 132 matched serial frames and TX-done events |

The Rust kernels matched the archived label, output digest and margin for
each of the 40 visual inputs and 4 audio inputs on each reset. The counts
include the repeated observations of those inputs. Each image runs the
two models in independent threads. The original engines retain their own
performance results and workload matrices.

The results above use STM32 UART TX DMA, the original bounded MPU call and
single-core ESP32 scheduling.
