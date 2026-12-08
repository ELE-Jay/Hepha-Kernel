# MeldRT 复用审计

MeldRT 原始版本为 `3c133425edef96f1fa5aa4515d898bc3c12cafca`。审计以
Hepha `7083f86185a6aad96c598fcbdeb9c7b46addb818` 为起点。源码、运行归档和
恢复回执分别保留各自的版本与身份。 [MeldRT 冻结源码](https://github.com/ELE-Jay/MeldRT/tree/3c133425edef96f1fa5aa4515d898bc3c12cafca)

| 前期成果 | 核验依据 | 复用方式 |
| --- | --- | --- |
| FreeRTOS 原生基线 | STM32 录制传感器 TFLM 36 份捕获。NNoM 记录队列实验有冻结的原生对照包。 | 同板、同引擎和同任务通过协议匹配后复用；也用于追溯旧调度行为。 |
| Zephyr 原生基线 | Zephyr 3.7.0 TFLM 录制序列有 6 份捕获。四组 record-wire 对照的原生最强策略均来自 Zephyr，验证了三次复位与四个保留输入。 | 保留原生策略和启用的板级驱动配置，按实际匹配条件使用。 |
| RT-Thread 原生基线 | STM32 的 TFLM 和 ST 生成模型各有 36 份捕获。 | 分别保留两个引擎的身份和原始释放方案。 |
| ThreadX 原生基线 | STM32 的 TFLM 和 ST 生成模型各有 36 份捕获。 | 可选对照。 |
| X-CUBE-AI | 固定 HAR 与 ASC 的目标文件和常量数据；RT-Thread、ThreadX 的对应采集可回读。 | 作为外部引擎接入；归档的专用生成代码保留其许可与构建身份。 |
| TensorFlow Lite Micro | HAR 与 ASC FlatBuffer 文件、模型绑定、静态引擎库、CMSIS-NN 声学矩阵和输出裁判。 | 优先做同一运行库对照；Rust 固定图 ASC 回放单独报告。 |
| NNoM | 固定 MNIST 权重、输入、40 项裁判、两块板的轻重任务和三次复位记录。 | 原始模型、输入、释放安排和传输规则可复用。Rust 固定图运行结果能支持功能对照。 |
| 双 AI、传感器和通信 | 原始时间窗、释放相位、UART 配置、预定期限及任务记录有归档。 | 延续原任务结构。录制传感器输入与现场采样使用明确的配置标签。 |
| 原始 trace、等待归因和图 | 阶段报告、旧 trace 解码、记录流重放和调度诊断入口。 | 从原始硬件事件重算；保留采样或缺失的事件，不把估计当作测量。 |
| MeldRT C 内核补丁与 Rust policy | 固定的 Zephyr 补丁和 Rust 策略见历史源码。 | 用于审计历史方法、追溯策略假设与复验旧结果。 |
| MPU 与 WebAssembly | 有独立 MPU 探针归档。Hepha 已有 STM32F407 任务域、邮箱授权及 Rust WebAssembly 解释器的实板记录。 | 安全扩展分别对应硬件任务域与 guest 内存边界。旧 WAMR 档案具有独立构建身份。 |

## Freeze receipt

在 leon 的新实验目录生成 `meldrt-baseline-freeze.json`。SHA-256 为
`96bf299c809ed0518d49155a10674f9cab4cc5eed69ae0e00ba44a265868276d`。
索引涵盖 421 个文件。186 份传感器采集的原始文件哈希与各轮回执逐条一致。
原 NNoM record-wire 重放确认 STM32 与 ESP32 上各两种负载，每个实验臂 12 个窗口。
重放从已归档程序调用核验函数，历史文件保留原内容。

读回命令在 leon 执行。传入已经冻结的回执路径可对照其内容。

```sh
python3 -B tools/freeze_meldrt_reuse.py \
    --reports "$REPORTS" --output "$RUN/meldrt-baseline-freeze.json" \
    --meldrt-revision 3c133425edef96f1fa5aa4515d898bc3c12cafca
```

任何 Hepha 时间比较都要逐项绑定板卡、时钟、工作集、运行库与算子、编译配置、
任务释放和期限、UART/DMA 端点及 trace 开销。旧 NNoM 和 TFLM 结果可作为
已冻结的观测。首次用于最终跨 OS 比较时需完成这些条件的配对核验。
