# Classic ESP32

The firmware uses one Xtensa LX6 core, clocked at 240 MHz, with a 1 kHz
kernel tick. ESP HAL supplies startup, interrupt routing, and UART0. The
Hepha scheduler selects and switches threads through the Xtensa
`Software0` handler. The measured endpoint is the UART TX-done interrupt.

For the native and Wasm workload, build the guests using the official Rust
toolchain, then build the ESP32 binary using the Espressif Rust toolchain
with Xtensa support and matching Rust sources. The validation used
Espressif Rust 1.88.0.0 and `esp-hal` 0.23.1.

```sh
# From the repository root, after building the Rust Wasm guests.
export HEPHA_GUEST_DIR=/path/to/guest-build
export CARGO_TARGET_XTENSA_ESP32_NONE_ELF_LINKER="$(command -v xtensa-esp32-elf-gcc)"
cargo +esp build --manifest-path firmware/esp32/Cargo.toml \
    --bin hepha-esp32 --locked --release --target xtensa-esp32-none-elf \
    -Z build-std=core -Z build-std-features=compiler-builtins-mem
```

For the original TinyML models, prepare the [archived fixtures](../../docs/meldrt-integration.md#original-tinyml-fixtures),
set `HEPHA_TINYML_DIR` to their directory, and select `--bin hepha-esp32-tinyml --features tinyml-replay`.
Convert the chosen ELF to `application.bin` with esptool 4.8.1 and prepare
`bootloader.bin` and `partitions.bin` for a compatible classic ESP32 4 MB
layout. Keep the built ELF in the build directory as `hepha-esp32.elf`.
If running TinyML, also place the two input binding JSON files in the
build directory.

```sh
python3 -m esptool --chip esp32 elf2image --flash_mode dio --flash_freq 40m \
    --flash_size 4MB --output "$ESP_BUILD/application.bin" "$ESP_BUILD/hepha-esp32.elf"
python3 tools/esp32_capture.py --build "$ESP_BUILD" --output "$ESP_RUN" \
    --port "$ESP_PORT" --mac "$ESP_MAC" --lock "$BOARD_LOCK"
python3 tools/esp32_capture.py --replay --build "$ESP_BUILD" --output "$ESP_RUN"
```

Pass `--tinyml-oracles "$FIXTURES"` to both capture and replay if using the
TinyML build. The capture requires an explicitly selected board and holds
its serial lock. It verifies a persistent backup before writing and
validates the original entire flash after restoration.

## Dual-core replay

Build `hepha-esp32-smp` with `--features smp-replay` for the model
affinity control. Build `hepha-esp32-pipeline` with
`--features pipeline-rx` for the two- and three-model
workload with incoming serial commands. Use a dual-core ESP32 bootloader,
the 4 MB partition layout above, and the same input binding records.
Select `--smp` or `--pipeline-rx` in the capture command.

The FreeRTOS controls use ESP-IDF 5.2.5. With the same model fixtures and
Xtensa toolchain, build `freertos_baseline` as a Rust static library.
Configure `HEPHA_REPLAY_LIBRARY` with the path to that
`libhepha_replay_models.a`, then build the ESP-IDF project in the same
directory for ESP32. The default target is the affinity control. Set
`-DHEPHA_PIPELINE_BASELINE=ON` for the UART command workload. Stage its
bootloader, partition table, application and ELF under the names above.
Capture using `--freertos-smp` or `--pipeline-freertos`, with the same
oracle directory and USB-UART connection. Both serial input and output
are used in the latter case.
