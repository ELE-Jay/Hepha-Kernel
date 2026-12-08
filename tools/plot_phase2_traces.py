"""Render Phase II schedules from bound MCU records on the evidence host."""

import argparse
from pathlib import Path
import struct

from coordination_capture import events
from phase2_resume_audit import RECORD, HEADER
from plot_scheduler_trace import COLORS, clip, draw, intervals, irq_slices, note_legend
from stm32f4 import freeze, read, require, sha

F407 = {0: "Supervisor", 1: "Camera A", 2: "Camera B", 3: "UART worker",
        4: "UART worker", 5: "ADC task", 7: "Idle"}
ESP_PRO = {0: "Supervisor", 1: "Policy task", 2: "UART worker",
           3: "Camera A", 4: "Camera B", 7: "Idle"}
ESP_APP = {0: "Speech", 1: "Camera B", 2: "UART worker", 7: "Idle"}
COLORS.update({"ADC task": "#74833b", "Speech": "#81598c"})


def window(ax, lanes, limits, origin, divisor):
    left, right = limits
    for i, (name, spans) in enumerate(lanes):
        draw(ax, clip(spans, left, right), .55, i+.18, origin, divisor)
    ax.set_yticks([i+.45 for i in range(len(lanes))])
    ax.set_yticklabels([name for name, _ in lanes])
    ax.set_ylim(0, len(lanes)-.04)
    ax.set_xlim((left-origin)/divisor, (right-origin)/divisor)
    ax.grid(axis="x", color="#e0e3e7", linewidth=.55)
    ax.set_axisbelow(True)


def marker(ax, stamp, origin, divisor, label, height, color):
    x = (stamp-origin)/divisor
    ax.axvline(x, color=color, linewidth=.9, linestyle="--")
    ax.annotate(label, (x, height), xytext=(4, 0), textcoords="offset points",
                fontsize=8, va="center", color=color)


def final_figure(fig, target, names):
    note_legend(fig, names)
    fig.tight_layout(rect=(0, .11, 1, .94))
    fig.savefig(target.with_suffix(".pdf"), bbox_inches="tight")
    fig.savefig(target.with_suffix(".svg"), bbox_inches="tight")


def cortex_trace(run):
    raw = run / "reset-1.trace"
    receipt = read(raw.with_suffix(".json"))
    require(sha(raw) == receipt["trace_sha256"], "STM32 trace hash differs")
    origin, trace = events(raw.read_bytes())
    return raw, origin, trace


def cortex_mix(plt, root, out):
    raw, start, trace = cortex_trace(root)
    run, = [r for r in read(root/"verified.json")["records"]
            if r["reset"] == 1 and r["case"] == 0 and r["policy"] == 2]
    release = run["release"]-start
    finish = release+run["cycles"]
    irq = irq_slices(trace)
    cpu = intervals([(e["cycle"], e["thread"]) for e in trace if e["kind"] == "dispatch"],
                    trace[-1]["cycle"], F407)
    uart = [(run["tx_start"]-start, run["wire_complete"]-start, "USART on wire")]
    early, = [e["cycle"] for e in trace if e["kind"] == "early_exit" and release <= e["cycle"] <= finish]
    saved, = [e["cycle"] for e in trace if e["kind"] == "inference_suspend" and release <= e["cycle"] <= finish]
    resumed, = [e["cycle"] for e in trace if e["kind"] == "inference_resume" and release <= e["cycle"] <= finish]
    fig, axes = plt.subplots(2, 1, figsize=(8.4, 4.6))
    for ax, bounds in zip(axes, [(release, finish+168_000*6),
            (min(saved, run["tx_release"]-start)-168_000, run["wire_complete"]-start+168_000)]):
        window(ax, [("IRQ", irq), ("Line", uart), ("CPU", cpu)], bounds, release, 168_000)
    marker(axes[0], early, release, 168_000, "Image A early exit", 2.87, "#295676")
    marker(axes[0], finish, release, 168_000, "All done", 1.8, "#3b4c5e")
    marker(axes[1], saved, release, 168_000, "Save", 2.84, "#675088")
    marker(axes[1], resumed, release, 168_000, "Resume", 2.84, "#295676")
    marker(axes[1], run["dma_complete"]-start, release, 168_000, "DMA done", 1.8, "#1d706e")
    axes[0].set_title("Complete window", loc="left", fontsize=10)
    axes[1].set_title("Inference boundary and physical transfer", loc="left", fontsize=10)
    axes[1].set_xlabel("Milliseconds from model release")
    fig.suptitle("STM32F407 · two inference tasks and UART DMA · reset 1")
    final_figure(fig, out / "f407-unified-exit-and-dma",
                 ["Camera A", "Camera B", "UART worker", "USART on wire", "Interrupt"])
    plt.close(fig)
    return raw


def cortex_resume(plt, root, out):
    raw, origin, trace = cortex_trace(root)
    witness = root / "reset-1.bin"
    require(sha(witness) == read(witness.with_suffix(".json"))["sha256"], "STM32 witness hash differs")
    rows = list(RECORD.iter_unpack(witness.read_bytes()[HEADER.size:]))
    index = next(i for i, r in enumerate(rows) if r[1] == 1)
    t0, t1 = rows[index][10]-origin, rows[index+1][10]-origin
    active = [e for e in trace if t0 <= e["cycle"] < t1]
    saves = [e for e in active if e["kind"] == "inference_suspend"]
    resumes = [e for e in active if e["kind"] == "inference_resume"]
    starts = [e["cycle"] for e in active if e["kind"] == "wire_start"]
    ends = [e["cycle"] for e in active if e["kind"] == "wire_complete"]
    cpu = intervals([(e["cycle"], e["thread"]) for e in trace if e["kind"] == "dispatch"],
                    trace[-1]["cycle"], {0: "Supervisor", 1: "Inference", 2: "UART worker", 7: "Idle"})
    uart = [(a, b, "USART on wire") for a, b in zip(starts, ends)]
    fig, axes = plt.subplots(3, 1, figsize=(8.4, 5.6))
    for ax, saved, resumed, end in zip(axes, saves, resumes, ends):
        begin = saved["cycle"]
        window(ax, [("Line", uart), ("CPU", cpu)],
               (begin-38_000, max(end, resumed["cycle"])+44_000), begin, 168)
        marker(ax, begin, begin, 168, "Save", 1.85, "#675088")
        marker(ax, resumed["cycle"], begin, 168, "Resume", 1.85, "#295676")
        ax.set_title(f"After completed tile {saved['detail']}", loc="left", fontsize=10)
    axes[-1].set_xlabel("Microseconds from checkpoint save")
    fig.suptitle("STM32F407 · three actual suspension and resume points · reset 1")
    final_figure(fig, out / "f407-inference-continuation",
                 ["Inference", "UART worker", "USART on wire", "Supervisor"])
    plt.close(fig)
    return raw


def esp_timeline(plt, root, out, migration):
    raw = root / "reset-1.uart"
    require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "Xtensa trace hash differs")
    trace = read(root/"dispatch-traces.json")["1"]["events"]
    rows = read(root/"verified.json")["records"]
    group = [r for r in rows if r["reset"] == 1 and
             (r["phase"] == "simultaneous" and r["policy"] == "dynamic" if migration else r["trial"] in (4, 5))]
    panels = [group] if migration else [[r for r in group if r["trial"] == trial] for trial in (4, 5)]
    fig, axes = plt.subplots(2, 1, figsize=(8.4, 4.6))
    for i, ax in enumerate(axes):
        jobs = panels[0 if migration else i]
        origin = jobs[0]["release"]
        uart = [(r["tx_start"], r["wire_complete"], "USART on wire") for r in jobs]
        lanes = [("UART", uart)]
        for core, name, roles in [(1, "APP", ESP_APP), (0, "PRO", ESP_PRO)]:
            spans = intervals([(t, slot) for t, c, kind, slot in trace if c == core and kind == 1],
                              trace[-1][0], roles)
            lanes.append((name, spans))
        if migration:
            carried, = [r for r in jobs if r["model"] == 2]
            saved, resumed = (carried[k] for k in ("suspended_at_us", "resumed_at_us"))
        left, right = origin, max(r["wire_complete"] for r in jobs)+6000
        if migration and i == 1:
            left, right = saved-300, resumed+550
        window(ax, lanes, (left, right), origin, 1000)
        if migration:
            marker(ax, saved, origin, 1000, "PRO saves" if i else "Camera B moves", 2.83, "#76512e")
            if i:
                marker(ax, resumed, origin, 1000, "APP resumes", 1.84, "#76512e")
        else:
            marker(ax, jobs[0]["rx_irq"], origin, 1000, "RX IRQ", .8, "#675088")
        title = ("Complete window", "Cross-core handoff detail")[i] if migration else (
            "W5 · three model jobs", "W6 · two model jobs and a three-command burst")[i]
        ax.set_title(title, loc="left", fontsize=10)
    axes[-1].set_xlabel("Milliseconds from workload release")
    fig.suptitle("Classic ESP32 · " + ("dynamic work ownership" if migration else "mixed UART and inference"))
    final_figure(fig, out / ("esp32-dynamic-continuation" if migration else "esp32-mixed-uart"),
                 ["Camera A", "Camera B", "Speech", "Policy task", "UART worker", "USART on wire", "Idle"])
    plt.close(fig)
    return raw


def tflm_comparison(plt, native, historical, out):
    roles = {0: "Supervisor", 1: "HAR", 2: "ASC", 3: "UART worker", 4: "Supervisor", 7: "Idle"}
    fig, axes = plt.subplots(4, 1, figsize=(8.4, 6.8), sharex=True)
    sources = []
    configurations = [("FreeRTOS · HAR first", native/"freertos-v1", 21),
                      ("Zephyr · HAR first", native/"zephyr-v1", 21),
                      ("RT-Thread · HAR first", native/"rtthread-v1", 21),
                      ("Hepha · stage aware", historical, 22)]
    focus = 808_000
    for ax, (name, run, policy) in zip(axes, configurations):
        case, = [r for r in read(run/"comparison.json")["cases"]
                 if r["case"]["reset"] == 1 and r["case"]["segment"] == 1 and r["case"]["mode"] == policy]
        path = run/case["case"]["name"]/"trace.bin"
        receipt = read(path.parent/"capture.json")
        require(sha(path) == receipt.get("trace", receipt.get("trace.bin")), "Native trace hash differs")
        sources.append(path)
        _, trace = events(path.read_bytes())
        data = case["data"]
        at = lambda c: data["trace_tim2_origin_us"] + c/168
        core = intervals([(at(e["cycle"]), e["thread"]) for e in trace if e["kind"] == "dispatch"],
                         at(trace[-1]["cycle"]), roles)
        wire = [(r["start"], r["wire_complete"], "USART on wire") for r in data["frames"]]
        window(ax, [("UART", wire), ("CPU", core)], (focus-2000, focus+50_000), focus, 1000)
        for job in data["jobs"]:
            if focus <= job["due"] < focus+20_000:
                deadline = 12_000 if job["model"] == "har" else 46_000
                due = job["due"]+deadline
                if due <= focus+49_000:
                    marker(ax, due, focus, 1000, job["model"].upper()+" due", 1.82, "#914c46")
        ax.set_title(name, loc="left", fontsize=10)
    axes[-1].set_xlabel("Milliseconds from recorded ASC release")
    fig.suptitle("STM32F407 · matched dual-thread TFLM · recorded window 1, reset 1")
    final_figure(fig, out / "f407-native-tflm-comparison",
                 ["HAR", "ASC", "UART worker", "USART on wire", "Idle"])
    plt.close(fig)
    return sources


def main(args):
    import matplotlib

    matplotlib.use("Agg")
    matplotlib.rcParams.update({"font.family": "DejaVu Sans", "font.size": 9, "pdf.fonttype": 42,
        "svg.fonttype": "none", "axes.spines.top": False, "axes.spines.right": False})
    import matplotlib.pyplot as plt

    root, out = args.phase2, args.phase2/"timelines"
    out.mkdir(parents=True, exist_ok=True)
    sources = [
        cortex_mix(plt, root/"mixed_workloads"/"f407-v1", out),
        cortex_resume(plt, root/"suspend_resume"/"f407-v1", out),
        esp_timeline(plt, root/"mixed_workloads"/"esp-v1", out, False),
        esp_timeline(plt, root/"multicore"/"esp-v1", out, True),
        *tflm_comparison(plt, root/"os_comparison", args.phase1/"p2-sensor-stages-v2", out),
    ]
    freeze(out/"trace-inputs.json", {str(path): sha(path) for path in sources})


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--phase2", type=Path, required=True)
    cli.add_argument("--phase1", type=Path, required=True)
    main(cli.parse_args())
