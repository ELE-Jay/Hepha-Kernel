# Hepha unified scheduling design

A job is attached to a native Rust thread and a generation-bound Ticket.
The engine reports a completed execution unit and, at a declared exit,
the candidate's margin. The kernel owns the job's deadline, current
execution state and the application's immutable quality requirement.
The existing ready queue, interrupts and priority rules choose actual
dispatches.

The first model extension adds an independently fitted classifier to the
first convolution/pooling output of the archived MNIST network. Both
classifiers use the same input normalization and frozen trunk. An
application can require the full result or allow a calibrated early
result. The kernel checks the requested quality gate and deadline
before committing the early result. Deferred or interrupted work keeps
its remaining model path and intermediate activations.

Only a completed unit with a resumable cursor can authorize a
cooperative suspension. Hepha compares the ready peer's deadline
and combined CPU and UART completion costs before granting a bounded
handoff. Higher-priority releases retain normal preemption. The grant,
checkpoint validity and resumed execution all follow the owning
job's lifecycle. See [checkpoint state](INFERENCE_CHECKPOINT_DESIGN.md).

An eventual dual-core handoff can carry a quiescent model continuation
to a worker on the other core. Each destination worker has its own
thread context. Shared model state can have only one active owner, and
the transfer must update ownership and enqueue the continuation before
notifying that core. See the [Phase II report](../PHASE2_FINAL_REPORT.md)
for the validation status of each part.
