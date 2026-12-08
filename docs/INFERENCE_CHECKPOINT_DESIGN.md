# Inference checkpoint design

The engine keeps the input and activations in a fixed-size workspace
and stores the next execution unit in a typed cursor. The kernel keeps
the job's identity, execution generation, deadline, completed units,
dependency and output state. A checkpoint binds the next cursor to the current job and an
already completed execution unit. Deterministic kernels keep their
intermediate tensor in the workspace across dispatches.

1. Complete a registered unit and commit its activation before publishing
   the cursor. An operator tile is a valid unit only if the rest of that
   operator can continue using its completed rows and retained inputs.
2. At a granted handoff record the suspension. The existing scheduler
   grants a bounded window to the ready task. The workspaces remain
   reserved while the inference thread is paused.
3. On continuation check the owner, job generation, cursor and deadline.
   Consume the suspension and run from the saved cursor. Successful
   early exits and cancellations cannot be resumed.
4. Compare output bytes and completed-unit order with continuous
   execution. Record each suspension, resume and their measured costs.
   Report the existing activation memory separately from additional
   checkpoint metadata and actual stack high-water.

The existing TFLM adapter can report operator boundaries on the
interpreter's original thread. The first resumable image implementation
uses the deterministic Rust graph and independently retained activations.
MPU-protected user tasks retain their existing IPC grants and private
arena boundaries. The first Phase II workload's adapter is privileged.

On classic ESP32, the migration experiment commits the first image
block before offering the remaining graph to the peer. The Rust port
moves the execution record to a one-entry transfer slot. A unique
mutable borrow of the inference arena leaves the originating worker
as part of the same locked publication. The destination checks its
worker identity, request generation, committed unit, arena size and
deadline before consuming the transfer. It takes the arena and
executes the rest of the same graph. The source worker remains on its
own core with its own register frame and stack. The hardware trace
identifies both workers and the shared-clock save and resume points.
