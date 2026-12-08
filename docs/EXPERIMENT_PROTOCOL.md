# Hepha 实板实验协议

本协议在 leon 执行。原始记录、固件、输入和复现包保存在 leon。
保留每批的独立目录、失败记录、固定输入和固件摘要。

| 子实验 | 条件 | 验证 |
| --- | --- | --- |
| 两阶段推理与 USART DMA | 84 MHz，1 kHz tick，USART2 115200 8N1，8 字节。固定推理优先与阶段感知使用同一固件、种子 1–8，交替先后。三个独立复位。推理期限 6 ms，UART 线端完成期限 1 ms。 | 独立整数裁判，实际阶段回调、任务切换、DMA 完成和 TC，整片 Flash 恢复哈希。 |
| 录制 HAR、ASC 和 50 Hz UART | 168 MHz，1 kHz tick，1 MHz TIM2，SRAM 代码、CCM 内 ASC 工作区。沿用两个录制时间段、原 TFLM 库及 16 字节 USART2 115200 轮询发送。 | 两个录制段各三次复位，包含有无串口条件。模型逐位输出、任务释放、100 帧完成及 20 ms UART 期限。SRAM 装载逐次校验，开始和结束均读回 Flash。 |
| 分阶段 HAR、ASC 和 50 Hz UART | 使用档案中的 TFLM 算子观察适配器及独立校准。固定 ASC 优先、固定 HAR 优先和阶段感知共用双线程固件，两个时间段各三次复位。 | 保留算子序列、真实线程切换、各次调度交接与资源期限。HAR 和 ASC 的研究期限分别为 12 ms 和 46 ms。 |
| 原 NNoM MNIST 与 50 Hz UART | 168 MHz，1 MHz TIM2，4 ms 发布模型，原图像 2 和 9。串口条件使用 8 帧 16 字节报文。与 FreeRTOS、RTX5 一样从 SRAM 执行。 | 各条件和输入独立复位三次。校验原模型输出、NNoM 分配记录与 USART TC。 |
| 原 X-CUBE-AI HAR 和 ASC | 使用已核验 RT-Thread 固件对应的对象。原协议与输入沿用，Hepha 从 Flash 执行。 | 两段和两种串口条件各复位三次。与历史 SRAM 记录核对预测。 |

第一项是阶段接口的设备控制实验。录制传感器回放复用历史的原生 FreeRTOS、
Zephyr、RT-Thread 与 ThreadX 记录。共享覆盖是录制段 1 的对照，Zephyr 的录制段 0
暂无对应历史采集。计时包含各实现的插桩开销，模型引擎身份相同，Rust 与各原生
RTOS 的编译器和追踪实现按配置记录。独立复位为重复单位，模型窗口和 UART 帧为
同一次复位中的观测。静态映像布局和每次执行的时间结果分别核验。

## 构建和重放入口

```sh
python3 firmware/build.py --arm-bin "$ARM_BIN" --coordination --output "$BUILD/control" --offline
python3 tools/coordination_capture.py --replay --output "$RUN/p1-stm32-stage-v2"

python3 tools/prepare_sensor_replay.py --baseline "$SENSOR_BASE" \
  --freeze "$RUN/meldrt-baseline-freeze.json" --arm-bin "$ARM_BIN" --output "$BUILD/sensor-assets"
python3 firmware/build.py --arm-bin "$ARM_BIN" --sensor-replay-dir "$BUILD/sensor-assets" \
  --output "$BUILD/sensors" --offline
python3 tools/sensor_capture.py --replay --baseline "$SENSOR_BASE" \
  --freeze "$RUN/meldrt-baseline-freeze.json" --output "$RUN/p2-sensor-replay-v1"
```

分阶段构建在准备资产时使用 `--stages`，采集也使用该选项。重放从冻结协议
识别模式。旧原生对照在校验归档哈希后复用。附带的 `plot_scheduler_trace.py`
读取已核验的原始切换、阶段与 UART 记录，输出时间线和等待分解。

## ESP32 亲和性

每次复位在同一固件内轮换两种任务分配。MNIST 和 UART 始终驻留 PRO，
ASC 在 PRO 与 APP 之间选择。每个配置执行四个配对输入，重复三个复位。
使用同样的 240 MHz、1 kHz tick、模型源码、张量和 8 字节 115200 8N1
串口任务。Hepha 使用实际切换事件证明相邻核心重叠占用。
FreeRTOS 对照记录开始、结束、实际任务核心及线端时间。

## ESP32 串口收发与规模

使用同一开发板、波特率、模型和输入。每次复位执行八个试次，四个含
两路推理，四个含三路推理。声学任务固定于 APP 核，两个图像任务、
策略检查和串口发送运行在 PRO 核。leon 收到每个输入请求后发八字节
串口命令，奇偶试次使用不同阈值。板端核对命令，使用阈值和模型结果
决定发送内容。程序逐一核对推理结果、核 ID、处理顺序和每次复位的
20 帧实际输出。比较同一释放点到最后一帧线端完成的时间。
Hepha 采集 RX IRQ，FreeRTOS 记录读取完成。

Hepha 用 `--features pipeline-rx` 构建 `hepha-esp32-pipeline`。
FreeRTOS 对照用 ESP-IDF 5.2.5 将相同 Rust 模型以静态库链接至原生 C 任务，
CMake 参数为 `-DHEPHA_PIPELINE_BASELINE=ON`。两者用可启动 APP 核的
引导程序。采集时使用 `esp32_capture.py` 的 `--pipeline-rx` 或
`--pipeline-freertos`，重放读取固件和串口哈希。完整命令和工作目录
见 [ESP32 构建说明](../firmware/esp32/README.md)。

## 隔离与成本

在 STM32F407 上核对原任务域的权限、栈保护、IPC 授权和双浮点任务。
`firmware/build.py --mpu-cost` 构建新的正常预测往返对照。在每次复位中，
特权线程和 MPU 保护线程使用相同输入交替执行各 64 次，测量请求到回复。
`tools/mpu_capture.py` 复用固件身份和整片 Flash 恢复检查，核对正确输出。
Rust Wasm 与历史上游 WAMR 收录各自的固件、guest 来源和运行记录。
映像尺寸按 ELF 段统计，推理栈容量沿用固件配置。
