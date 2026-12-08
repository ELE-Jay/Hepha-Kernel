# Hepha Phase III experimental protocol

The comparison starts at Phase II commit `f054ad099c0b37fe163bba43df67143eb457e507`.
Use the frozen model weights, gates, replay inputs and output oracles from that
study. The main comparisons are end-to-end firmware runs. The earlier
same-topology C++ TFLM HAR and ASC comparison retains its own image lineage and
results. Model execution in the new arms uses the same Rust numerical source.
Native C adapters use their RTOS's own scheduler, workers, notifications and
interrupt handling.

## Workloads and tuning

| Platform | Main workload | Conditions and budget |
| --- | --- | --- |
| STM32F407 | Two image workers, periodic on-chip ADC, timer-released USART2 DMA | 168 MHz, 1 kHz kernel tick, 115200 8N1. Six fixture and phase pairs and nine windows per pair. UART release offsets of 5, 20 or 35 ms. The last fixture cohort requires full inference for both models. Ten independent resets and 108 AI offers per reset and arm. |
| ESP32 | W1 through W7 with up to two image workers, one speech worker and two I/O workers | Two 240 MHz cores, 1 kHz tick, UART0 at 115200 8N1. One hundred episodes per reset and ten independent resets per arm. Each workload receives 100 to 300 AI offers per reset. Fixture index is `(workload + episode * 7) % 23`, with a one-position offset for the second image worker. |
| ESP32 placement check | Identical replay across fixed PRO, fixed APP and dynamic placement | Both original phases and a separate, fixed 125 ms holdout using image fixture IDs 8 and 13. The staggered holdout delays full speech by 24 ms. Three independent resets for each configuration. |
| STM32 protection and resources | Protected image worker, native image peer, UART DMA, ADC and a supervised MPU permission fixture | One coherent firmware and one private activation arena per worker. The Cortex-M endurance rotates the three registered priority policies across 640 episodes. A separate small service-cost run brackets two consecutive authorized SVC clock reads. |

The FreeRTOS, Zephyr and RT-Thread Cortex-M controls run independent native
workers with ADC and UART above both model priorities and the first image
worker above the second. The plain ESP-IDF control pins the first image worker
to PRO and the speech and second image workers to APP. A separate native
handoff check uses the same Rust continuation at the committed first block and
a real FreeRTOS notification to an APP worker. Static placement is the primary
ESP-IDF comparison. The handoff check establishes capability and handoff cost.

The STM32 AI deadline is 250 ms from release. UART has 20 ms from its
timer release to hardware USART transmit completion. On ESP32 the ordinary
AI limit is 350 ms. W7 requests full speech and applies 175 ms to image A
and 40 ms to speech. Its second image request has a nominal 12 tick delay.
W6 injects three UART commands. ESP32 preserves the Phase II UART service
deadline of 20 ms from the later of RX FIFO threshold IRQ and model output.
The RX IRQ to TX completion interval is reported separately. An external
command's first bit is outside that interval.

The isolated W7 repair study uses the same input sequence and physical
endpoints on both firmware images. Ten resets per system repeat only W7.
Use `phase3-w7` for Hepha and `HEPHA_PHASE3_W7=ON` with the matching native
build. The corresponding capture options are `--phase3-w7` and
`--phase3-native-w7`. For the full corrected endurance use
`phase3-runtime,phase3-endurance` and `--phase3-runtime-endurance`.

The separate deadline-pressure control uses the W7 full-path workload
with predeclared 2 ms speech and 70 ms second-image deadlines. It preserves
all timed-out results and runs the next request in the same firmware.
The late-target trace study extends the 125 ms profile with 64 real speech
inferences on APP before its foreground reply. Each extra output contributes
to a board digest checked against the frozen oracle. These trials have their
own firmware and compared workload identity.

ESP32 batch execution lets admitted work finish after its deadline and records
late completions. The principal experiment waits for a window's results before
offering the next window. Its correct on-time throughput therefore includes
request pacing and observation traffic. It measures no queue-saturated
admission behavior. Raw label prediction and byte agreement with the frozen
oracle are tracked separately. Repeated fixtures do not add independent
quality examples.

## Build and run on the evidence host

Use the Rust 1.85.1 Cortex-M toolchain, GNU Arm binutils and Phase II toolchain
configuration. Keep firmware and capture artifacts on the evidence host.
The original board identities and flash digests must match the prior reference.
Use the board lock and preserved flash backup during every experiment.

```sh
python3 firmware/build.py --arm-bin "$ARM_BIN" --phase2-exit-dir "$IMAGES" \
  --phase3-formal --offline --output "$BUILD"
MATCHED_WINDOWS=54 tools/phase3_f407_build.sh "$PINNED_STM32_WORKLOADS" \
  freertos "$NATIVE_BUILD" "$IMAGES"
python3 -B tools/phase2_exit_capture.py --formal --resets 10 --delay-ms 12000 \
  --build "$BUILD" --source "$BUILD/source.tar.gz" --assets "$IMAGES" \
  --board-reference "$STM32_REFERENCE" --reference-backup "$STM32_BACKUP" \
  --lock "$STM32_LOCK" --output "$RUN"
```

Choose `zephyr` or `rtthread` in the native build and `--native Zephyr`
or `--native RT-Thread` in capture. Use `MATCHED_MEMORY=1` for that native
firmware's separate memory observer. The Cortex-M Hepha builder also supports
`--phase3-protected`, `--phase3-fine`, `--phase3-ipc-timing` and
`--phase3-sustain`. Archive the matching source, image, ELF and symbol table
before capture. Use `--protected` for protected and IPC timing builds,
`--fine` for fine-tile regression and `--sustain --resets 1
--delay-ms 2200000` for the sustained protected run.

ESP32 uses the pinned Xtensa Rust toolchain and ESP-IDF 5.2.5 bootloader and
partition layout. Export the Phase II image and speech asset directories and
use the board build's original linker and model-input environment.

```sh
cargo build --manifest-path firmware/esp32/Cargo.toml --locked --release \
  --bin hepha-esp32-pipeline --features phase3-batch \
  --target xtensa-esp32-none-elf -Z build-std=core -Z build-std-features=compiler-builtins-mem
python3 -m esptool --chip esp32 elf2image --flash_mode dio --flash_freq 40m \
  --flash_size 4MB --output "$BUILD/application.bin" "$BUILD/hepha-esp32.elf"
python3 -B tools/esp32_capture.py --phase3-batch --build "$BUILD" --resets 10 \
  --port "$ESP32_SERIAL" --mac "$ESP32_MAC" --lock "$ESP32_LOCK" \
  --phase2-images "$IMAGES" --phase2-speech "$SPEECH" \
  --reuse-backup "$ESP32_REFERENCE_RUN" --output "$RUN"
```

Copy the linked ELF and the matching Phase II bootloader and partition images
into `$BUILD` before acquisition. Use the same command with
`phase3-placement-holdout` or `phase3-endurance` in the build and corresponding
capture flag for their separate runs. For native ESP-IDF, build
`firmware/esp32/freertos_baseline` with the `phase2-models` Cargo feature into
the Xtensa static library. Export its path as `HEPHA_REPLAY_LIBRARY`. Use
`idf.py build` with `HEPHA_PIPELINE_BASELINE=ON`, `HEPHA_PHASE2_BASELINE=ON`
and `HEPHA_PHASE3_BATCH=ON`. Use `--phase3-native` for the primary control,
or `HEPHA_PHASE3_HANDOFF=ON` and `--phase3-native-handoff` for the non-primary
cross-worker check.

## Measurement and replay

```sh
bash tools/phase3_replay.sh "$PHASE3_ARCHIVE" "$PHASE2_ARCHIVE"
```

The replay recalculates verdicts from the recorded images, oracles, reset
records and firmware-restoration receipts. It writes reset-level statistics
and SVG/PDF timelines on the evidence host. It requires Python 3 and
Matplotlib. Use `tools/plot_phase3_traces.py` with `--output` on the
evidence host to regenerate the plots into a new directory. The Cortex-M trace illustrates the beginning of each run and the
sustained witness counts across the full approximately 30 minute interval.
The ESP32 batch traces context changes in the first episode and verifies
the serial output and time endpoints across all episodes.

The Cortex-M allocated RAM measurement adds static allocations, the actual
heap peak and one handler stack reservation. Stack touch and reservation are
separate. Native firmware using the dedicated memory observer has its own
image hash. ESP32 Hepha uses permanent memory for activation and task stacks.
Its linked DRAM sections and individual task watermarks carry the build
identity. Native ESP-IDF reports the minimum available byte-addressable
internal heap and worker watermarks. Its reported heap use already includes
dynamic task allocations. Instrumentation and allocator arenas are called out
with the resource results. None of these memory measurements represent power.
