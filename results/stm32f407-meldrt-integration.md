# STM32F407 MeldRT integration

Firmware SHA-256 `64efc9cd33cf0b36e1f7fd29fe30d412d75c97f556093121cdadf8f66f53d8c5`. The Wasm
model is byte-identical to the [previous Rust model build](stm32f407-rust-model.md).

Three independent resets passed eight kernel and UART checks and twelve Wasm
checks per reset. The new checks exercised mailbox FIFO order and capacity,
delivery to a waiting task, counted notifications and priority changes,
rejection of notifications after task finish, and UART record ordering.
The UART check sent two real frames per case. With slack it sent the shorter
one first. Under the tighter deadline it sent the earlier record first.
Both frames completed by their deadlines in each case.

The timed workload sent 96 round requests through Rust mailboxes. Inference
and UART tasks reported completion through task notifications. Both scheduling
modes used the same UART path. The two-frame arbitration checks preceded the
timed jobs.

| Inference | Dispatch | Both deadlines met | UART completion (ms) | Inference completion (ms) |
| --- | --- | ---: | ---: | ---: |
| Native Rust | Fixed priority | 15/24 | 1.114 | 0.370 |
| Native Rust | MeldRT | 24/24 | 0.758 | 1.133 |
| Rust model in Wasm | Fixed priority | 15/24 | 327.563 | 326.826 |
| Rust model in Wasm | MeldRT | 24/24 | 5.720 | 327.161 |

Times are medians over nine jobs with a second inference stage per mode.
Deadline counts cover all 24 jobs per mode. Six scheduler tests, 30 MeldRT
tests, and five Wasm tests passed on the host. The native-only image
cross-built. Offline replay verified this capture and the prior Rust model
record, and full flash readback matched the original firmware.
