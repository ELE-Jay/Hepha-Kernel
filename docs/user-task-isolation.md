# STM32F407 task isolation

The privileged supervisor creates an unprivileged task with
`hepha_kernel::user::spawn`. Each task gets an MPU-aligned private stack,
an optional zeroed private RAM arena and up to four mailbox grants. The
lowest one-eighth of the user stack is an inaccessible guard region. Both
stack and arena are execute-never. Tasks execute from the same read-only
flash image and can read its constants. The privileged kernel and drivers
manage device access. [Arm Cortex-M4 Devices Generic User Guide](https://documentation-service.arm.com/static/5f2ac4ab60a93e65927bbdbf?token=#page=253)

PendSV installs the selected task's MPU permissions and privilege level
at dispatch. An outgoing user stack must pass a bounds check before the
handler writes its software context. Once a user task exits or incurs an
attributed fault, the scheduler retires it and records its outcome for the
supervisor. Finished task handles and fixed allocations retain their
current lifetime through reset.

The user API provides yield, timed sleep, notifications, mailbox send and
receive, and exit. A syscall takes a grant index and a word value or
timeout. The kernel derives authority from the active task and resolves the
index against its permissions. Mailbox receives use the ordinary priority
queue and can block, time out, or return a word on resumption.

## Hardware checks

The task-domain image starts two user tasks with different private arenas
and a trusted supervisor. The user tasks check their RAM contents and
mailbox permissions, block, then resume to run the repository's classifier.
The floating-point control makes each user task hold a distinct s16 value
while the other task runs. The four memory permission checks access
allocated canaries in a peer arena, the stack guard or privileged RAM.
The supervisor verifies the hardware fault address, the retired-task
status, the unchanged canaries and both surviving results.

Use the same arm tools and board-bind workflow as the main firmware.

```sh
python3 firmware/build.py --mpu-checks --arm-bin "$ARM_BIN" --output "$MPU_BUILD"
python3 tools/mpu_capture.py --build "$MPU_BUILD" --output "$MPU_RUN" \
    --board-reference "$F407_REFERENCE" --lock "$F407_LOCK"
python3 tools/mpu_capture.py --replay --build "$MPU_BUILD" --output "$MPU_RUN"
```

Three independent STM32F407 resets verified **12 contained MemManage
faults**, **9 denied grant requests**, and **6 completed user tasks**.
Both user FP contexts survived the coordinated switches in each reset.
The standard Hepha image also reached its final witness in three resets
with the scheduled user classifier, UART DMA, Wasm and two-stream
workloads. The runs verified restoration of the original flash.
Raw records and build artifacts are stored on leon.
