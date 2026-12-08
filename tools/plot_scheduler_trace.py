"""Plot the audited hardware dispatch and serial traces from leon."""

import argparse
from collections import defaultdict
import csv
from math import ceil
from pathlib import Path
from statistics import median
import struct

from coordination_capture import events
from stm32f4 import freeze, read, require, sha


COLORS = {
    "Inference": "#336f9d",
    "UART worker": "#198175",
    "Supervisor": "#9894a6",
    "Idle": "#e4e7eb",
    "Other kernel thread": "#c0c5cc",
    "ASC": "#507ca7",
    "HAR": "#c0773b",
    "USART on wire": "#1d9d9c",
    "Interrupt": "#775690",
    "Camera A": "#326e9d",
    "Camera B": "#b37339",
    "Policy task": "#9b86ad",
}
P2_TASKS = {1: "Inference", 2: "UART worker", 3: "Supervisor", 0: "Other kernel thread"}
P2_HEPHA = {1: "Inference", 2: "UART worker", 0: "Supervisor", 7: "Idle"}


def intervals(switches, end, roles):
    return [(begin, finish, roles[task])
            for (begin, task), (finish, _) in zip(switches, switches[1:] + [(end, None)])
            if begin < finish]


def clip(slices, left, right):
    return [(max(a, left), min(b, right), role) for a, b, role in slices if a < right and left < b]


def draw(ax, slices, height, bottom, origin=0, divisor=1):
    for begin, end, role in slices:
        ax.broken_barh([((begin - origin) / divisor, (end - begin) / divisor)],
                       (bottom, height), color=COLORS[role])


def note_legend(fig, names):
    from matplotlib.patches import Patch

    fig.legend(handles=[Patch(facecolor=COLORS[name], label=name) for name in names],
               frameon=False, loc="lower center", ncol=min(len(names), 5), fontsize=8)


def save(fig, path):
    fig.savefig(path.with_suffix(".svg"), bbox_inches="tight")
    fig.savefig(path.with_suffix(".pdf"), bbox_inches="tight")
    fig.savefig(path.with_suffix(".png"), dpi=240, bbox_inches="tight")


def irq_slices(trace):
    spans = []
    stack = []
    for edge in trace:
        if edge["kind"] == "irq_enter":
            stack.append(edge)
        elif edge["kind"] == "irq_exit":
            require(stack and stack[-1]["detail"] == edge["detail"], "Interrupt trace is unbalanced")
            begin = stack.pop()
            if not stack:
                spans.append((begin["cycle"], edge["cycle"], "Interrupt"))
    require(not stack, "Interrupt trace is incomplete")
    return spans


def p1_metrics(records, reset, trace):
    data = []
    switches = [(x["cycle"], x["thread"]) for x in trace if x["kind"] == "dispatch"]
    irq = irq_slices(trace)
    for row in records:
        start = row["model"]["release"]
        end = max(row["model"]["finish"], row["uart"]["wire_complete"])
        window = [(a, b, kind) for a, b, kind in clip(
            intervals(switches, trace[-1]["cycle"], P2_HEPHA), start, end)]
        observed = sum(b - a for a, b, _ in window)
        idle = sum(b - a for a, b, role in window if role == "Idle")
        idle_irq = sum(max(0, min(b, d)-max(a, c))
                       for a, b, role in window if role == "Idle" for c, d, _ in irq)
        handoffs = [e["cycle"] for e in trace
                    if e["kind"] == "handoff" and start <= e["cycle"] <= end]
        data.append(dict(reset=reset, seed=row["seed"], arm=row["policy"], refine=row["follow_up"],
                         inference_wait_us=(row["model"]["dispatch"]-start)/84,
                         uart_wait_us=(row["uart"]["dispatch"]-row["uart"]["release"])/84,
                         inference_latency_us=(row["model"]["finish"]-start)/84,
                         uart_latency_us=(row["uart"]["wire_complete"]-row["uart"]["release"])/84,
                         usart_active_us=(row["uart"]["wire_complete"]-row["uart"]["tx_start"])/84,
                         idle_us=(idle-idle_irq)/84,
                         dispatch_coverage_us=observed/84,
                         busy_fraction=(1-(idle-idle_irq)/observed if observed == end-start else None),
                         irq_us=sum(b-a for a, b, _ in clip(irq, start, end))/84,
                         switches=sum(start <= t <= end for t, _ in switches),
                         handoff_to_dispatch_us=(row["uart"]["dispatch"]-handoffs[0])/84 if handoffs else None,
                         both_met=row["model"]["deadline_met"] and row["uart"]["deadline_met"],
                         pair_us=(end-start)/84))
    return data


def control(plt, root, out):
    all_rows = read(root / "verified.json")["records"]
    witnesses = {}
    metrics = []
    for reset, records in all_rows.items():
        path = root / f"reset-{reset}.trace"
        require(sha(path) == read(path.with_suffix(".json"))["assets"]["trace"], "Trace hash differs")
        _, stream = events(path.read_bytes())
        witnesses[reset] = stream
        metrics.extend(p1_metrics(records, int(reset), stream))
    with (out / "coordinated-wait-breakdown.csv").open("w") as handle:
        writer = csv.DictWriter(handle, fieldnames=list(metrics[0]))
        writer.writeheader()
        writer.writerows(metrics)
    stream = witnesses["1"]
    fig, axes = plt.subplots(2, 1, sharex=True, figsize=(8.8, 4.4))
    switches = [(x["cycle"], x["thread"]) for x in stream if x["kind"] == "dispatch"]
    irq = irq_slices(stream)
    for ax, row in zip(axes, sorted(
            (r for r in all_rows["1"] if r["seed"] == 2), key=lambda r: r["policy"])):
        origin = row["model"]["release"]
        right = origin + 84 * 1310
        spans = intervals(switches, stream[-1]["cycle"], P2_HEPHA)
        draw(ax, clip(spans, origin, right), .50, 1.55, origin, 84)
        draw(ax, clip(irq, origin, right), .12, 1.40, origin, 84)
        uart = row["uart"]
        draw(ax, [(uart["tx_start"], uart["wire_complete"], "USART on wire")],
             .36, .42, origin, 84)
        ax.scatter([(uart["dma_complete"]-origin)/84], [.6], s=17, marker="D", color="#154e52", zorder=3)
        ax.axvline((uart["release"]-origin)/84+1000, color="#9b3d44", linestyle="--", linewidth=.8)
        for event in stream:
            if event["kind"] == "handoff" and origin <= event["cycle"] < row["model"]["finish"]:
                ax.annotate("Handoff", ((event["cycle"]-origin)/84, 1.98),
                            xytext=(28, 10), textcoords="offset points", fontsize=8,
                            arrowprops={"arrowstyle": "-", "linewidth": .65})
        ax.set_yticks([.6, 1.8])
        ax.set_yticklabels(["USART", "CPU"])
        ax.set_ylim(.22, 2.46)
        ax.set_title("Fixed priorities, model first" if row["policy"].startswith("fixed")
                     else "Kernel sees the refinement stage", loc="left", fontsize=10)
    axes[-1].set_xlim(0, 1310)
    axes[-1].set_xlabel("Microseconds from inference release")
    fig.suptitle("STM32F407, reset 1, seed 2. Dashed line marks the UART deadline.")
    note_legend(fig, ["Inference", "UART worker", "Supervisor", "Idle", "USART on wire", "Interrupt"])
    fig.tight_layout(rect=(0, .11, 1, .94))
    save(fig, out / "hepha-stage-handoff")
    focus = [r for r in metrics if r["refine"]]
    summary, arms = defaultdict(dict), {}
    for arm in ("fixed-model-first", "stage-aware"):
        rows = [r for r in focus if r["arm"] == arm]
        for field in ("inference_wait_us", "uart_wait_us", "usart_active_us", "irq_us", "idle_us",
                      "busy_fraction", "switches", "handoff_to_dispatch_us", "pair_us"):
            values = [r[field] for r in rows if r[field] is not None]
            summary[arm][field] = median(values) if values else None
        all_rows = [r for r in metrics if r["arm"] == arm]
        arms[arm] = {"windows": len(all_rows), "all_on_time": sum(r["both_met"] for r in all_rows)}
        for endpoint in ("inference_latency_us", "uart_latency_us", "pair_us"):
            values = sorted(r[endpoint] for r in all_rows)
            arms[arm][endpoint] = dict(median=median(values), p95=values[ceil(.95*len(values))-1])
    freeze(out / "stage-control-latency.json", arms)
    return dict(summary)


def baseline_edges(raw):
    count = struct.unpack_from("<21I", raw)[15]
    require(0 < count <= 384, "Historic trace has no switch events")
    offset = (21 + 5 * 19 + 100 * 3) * 4
    return list(struct.iter_unpack("<3I", raw[offset:offset + count*12]))


def sensors(plt, root, base, frozen, out):
    from sensor_capture import REFS, old_run

    evidence = read(root / "comparison.json")
    case = next(c for c in read(root / "protocol.json")["cases"] if c["name"] == "r1-tx-history-1")
    folder = root / case["name"]
    trace_file = folder / "trace.bin"
    require(sha(trace_file) == read(folder / "capture.json")["trace.bin"], "Sensor trace hash differs")
    hepha = read(folder / "verified.json")
    _, stream = events(trace_file.read_bytes())
    focus = 808000
    left, right = focus-3000, focus+46000
    clock = lambda c: hepha["trace_tim2_origin_us"] + c / 168
    order = ("Hepha", "FreeRTOS", "Zephyr", "RT-Thread", "ThreadX")
    rows = {row["os"]: row for row in evidence["cases"] if row["case"] == case["name"]}
    fig, axes = plt.subplots(len(order), 1, figsize=(8.6, 7.5), sharex=True)
    result = {}
    for ax, os in zip(axes, order):
        if os == "Hepha":
            cpu = intervals([(clock(r["cycle"]), r["thread"]) for r in stream
                             if r["kind"] == "dispatch"], clock(stream[-1]["cycle"]), P2_HEPHA)
            irqs = [(clock(a), clock(b), role) for a, b, role in irq_slices(stream)]
        else:
            verified = old_run(base, frozen, os, case)
            path = base / "runs" / REFS[os] / case["name"] / verified["capture"]
            edges = baseline_edges(path.read_bytes())
            # The historic stream has no boundary sample. Its first and last
            # observed switches bound the CPU segments that can be plotted.
            switches = [(t, role) for t, kind, role in edges if kind == 1]
            cpu = intervals(switches, switches[-1][0], P2_TASKS)
            irqs = [(a[0], b[0], "Interrupt") for a, b in zip(edges, edges[1:])
                    if (a[1], b[1]) in ((2, 3), (4, 5))]
        cpu = clip(cpu, left, right)
        draw(ax, cpu, .30, 1.44, focus, 1000)
        draw(ax, clip(irqs, left, right), .11, 1.30, focus, 1000)
        focal = [j for j in rows[os]["jobs"] if left <= j["due"] < right]
        for j in focal:
            model = j["model"].upper()
            lane = .79 if model == "ASC" else .20
            color = COLORS[model]
            # The model call retains its worker while interrupted. Intersect
            # its boundary timestamps with actual worker dispatch intervals.
            slices = [(max(a, j["start"]), min(b, j["end"]), model)
                      for a, b, role in cpu if role == "Inference" and a < j["end"] and j["start"] < b]
            draw(ax, slices, .24, lane, focus, 1000)
            due, selected, end = ((j[k]-focus)/1000 for k in ("due", "chosen", "end"))
            ax.hlines(lane+.12, due, selected, color=color, linestyle=":", linewidth=1.2)
            ax.scatter([due, end], [lane+.12]*2, marker="|", color=color, s=33)
        waited = next(j for j in focal if j["model"] == "har")
        result[os] = dict(har_queue_us=waited["chosen"]-waited["irq"],
                          irq_jitter_us=waited["irq"]-waited["due"],
                          har_return_us=waited["end"]-waited["due"])
        ax.set_ylim(.07, 1.83)
        ax.set_yticks([.32, .91, 1.60])
        ax.set_yticklabels(["HAR", "ASC", "CPU"], fontsize=8)
        ax.set_title(f"{os}  |  HAR queue wait {result[os]['har_queue_us']/1000:.2f} ms",
                     loc="left", fontsize=9)
    axes[-1].set_xlabel("Milliseconds from the recorded ASC release")
    axes[-1].set_xlim(-3, 46)
    fig.suptitle("Recorded TFLM windows and 50 Hz UART, STM32F407, reset 1")
    note_legend(fig, ["HAR", "ASC", "Inference", "UART worker", "Supervisor", "Interrupt"])
    fig.tight_layout(rect=(0, .08, 1, .96))
    save(fig, out / "recorded-sensor-queue-wait")
    return result


def sensor_stages(plt, root, out):
    cases = read(root / "comparison.json")["cases"]
    focus = 808000
    labels = {20: "Fixed priorities, ASC first", 21: "Fixed priorities, HAR first",
              22: "Hepha stage-aware"}
    roles = {0: "Supervisor", 1: "HAR", 2: "ASC", 3: "UART worker", 7: "Idle"}
    fig, axes = plt.subplots(3, 1, figsize=(8.8, 5.2), sharex=True)
    for ax, (mode, title) in zip(axes, labels.items()):
        record, = [r for r in cases if r["case"]["mode"] == mode and r["case"]["reset"] == 1
                   and r["case"]["segment"] == 1]
        folder = root / record["case"]["name"]
        raw = folder / "trace.bin"
        require(sha(raw) == read(folder / "capture.json")["trace.bin"], "Stage trace hash differs")
        _, trace = events(raw.read_bytes())
        data = record["data"]
        at = lambda c: data["trace_tim2_origin_us"] + c/168
        actual = [(at(r["cycle"]), r["thread"]) for r in trace if r["kind"] == "dispatch"]
        cpu = intervals(actual, at(trace[-1]["cycle"]), roles)
        draw(ax, clip(cpu, focus-2_000, focus+47_000), .31, 1.34, focus, 1000)
        for job in (j for j in data["jobs"] if focus <= j["due"] < focus+20_000):
            name = job["model"].upper()
            lane = .72 if name == "ASC" else .14
            color = COLORS[name]
            for i, (_, begin, end) in enumerate(job["operators"]):
                actual_ops = [(max(a, begin), min(b, end), name)
                              for a, b, role in cpu if role == name and a < end and begin < b]
                draw(ax, actual_ops, .22, lane, focus, 1000)
                if end-begin > 1100:
                    ax.text((begin+end-2*focus)/2000, lane+.11, str(i+1), fontsize=7,
                            ha="center", va="center", color="white")
            due = (job["due"]-focus)/1000
            start = (job["start"]-focus)/1000
            ax.hlines(lane+.11, due, start, color=color, linestyles=":")
            deadline = 12 if name == "HAR" else 46
            ax.vlines(due+deadline, lane-.08, lane+.31, linewidth=.8, colors="#923f46")
        for event in data["handoffs"]:
            ax.axvline((at(event["cycle"])-focus)/1000, color="#38474a", linestyle="--", linewidth=.7)
        ax.set_title(title, loc="left", fontsize=10)
        ax.set_yticks([.25, .84, 1.49])
        ax.set_yticklabels(["HAR", "ASC", "CPU"])
        ax.set_ylim(.02, 1.78)
    axes[-1].set_xlim(-2, 47)
    axes[-1].set_xlabel("Milliseconds from ASC release")
    fig.suptitle("Two native model threads, TFLM operators and 50 Hz UART")
    note_legend(fig, ["HAR", "ASC", "UART worker", "Supervisor", "Idle"])
    fig.tight_layout(rect=(0, .10, 1, .95))
    save(fig, out / "tflm-native-operator-handoff")


def multicore(plt, root, out):
    rows = read(root / "verified.json")["records"]
    trace = read(root / "dispatch-traces.json")["1"]["events"]
    switches = {core: [(t, slot) for t, c, kind, slot in trace if c == core and kind == 1]
                for core in (0, 1)}
    roles = [{0: "Supervisor", 1: "UART worker", 2: "Inference", 3: "ASC", 7: "Idle"},
             {0: "ASC", 7: "Idle"}]
    fig, axes = plt.subplots(2, 1, figsize=(8.5, 4.15), sharex=True)
    baseline = [r for r in rows if r["reset"] == 1 and r["model_input"] == 0]
    for ax, r in zip(axes, sorted(baseline, key=lambda trial: trial["cores_for_workload"])):
        start, end = r["start"], r["start"] + r["completion_us"]
        for core, lane in ((0, 1.30), (1, .70)):
            spans = intervals(switches[core], trace[-1][0], roles[core])
            draw(ax, clip(spans, start, end), .33, lane, start, 1000)
        draw(ax, [(r["tx_start"], r["wire_complete"], "USART on wire")], .25, .15, start, 1000)
        ax.axvline((end-start)/1000, color="#464b53", linewidth=.8, linestyle="--")
        ax.set_yticks([.27, .86, 1.46])
        ax.set_yticklabels(["UART", "APP", "PRO"])
        ax.set_ylim(0, 1.8)
        ax.set_title(f"{r['cores_for_workload']} core(s) assigned to inference  ·  "
                     f"all complete at {(end-start)/1000:.1f} ms", loc="left", fontsize=10)
    axes[-1].set_xlabel("Milliseconds from common workload release")
    axes[-1].set_xlim(0, max(r["completion_us"] for r in baseline)/1000 + 5)
    fig.suptitle("ESP32 native dispatch, reset 1, MNIST and ASC input 0")
    note_legend(fig, ["Inference", "ASC", "Supervisor", "Idle", "USART on wire"])
    fig.tight_layout(rect=(0, .10, 1, .94))
    save(fig, out / "esp32-model-affinity")


def mixed_pipeline(plt, root, out):
    rows = read(root / "verified.json")["records"]
    trace = read(root / "dispatch-traces.json")["1"]["events"]
    roles = [{0: "Supervisor", 1: "Policy task", 2: "UART worker",
              3: "Camera A", 4: "Camera B", 7: "Idle"}, {0: "ASC", 7: "Idle"}]
    fig, axes = plt.subplots(2, 1, sharex=True, figsize=(8.8, 4.7))
    for ax, trial in zip(axes, (0, 1)):
        jobs = [r for r in rows if r["reset"] == 1 and r["trial"] == trial]
        start = jobs[0]["release"]
        end = max(r["wire_complete"] for r in jobs)
        for core, lane in ((0, 1.30), (1, .70)):
            switches = [(t, slot) for t, c, kind, slot in trace if c == core and kind == 1]
            draw(ax, clip(intervals(switches, trace[-1][0], roles[core]), start, end),
                 .31, lane, start, 1000)
        draw(ax, [(r["tx_start"], r["wire_complete"], "USART on wire") for r in jobs],
             .26, .12, start, 1000)
        rx = jobs[0]["rx_irq"]
        ax.scatter([(rx-start)/1000], [.25], color="#684b87", marker="v", zorder=3)
        ax.annotate("RX IRQ", ((rx-start)/1000, .25), fontsize=8,
                    xytext=(10, 2), textcoords="offset points")
        ax.set_yticks([.25, .85, 1.46])
        ax.set_yticklabels(["UART", "APP", "PRO"])
        ax.set_ylim(0, 1.76)
        ax.set_title(f"{len(jobs)} inference jobs, policy and UART  |  "
                     f"final report at {(end-start)/1000:.1f} ms", loc="left", fontsize=10)
    axes[-1].set_xlabel("Milliseconds from workload release")
    fig.suptitle("ESP32, hardware UART receive and report, reset 1")
    note_legend(fig, ["Camera A", "Camera B", "ASC", "Policy task", "USART on wire", "Idle"])
    fig.tight_layout(rect=(0, .14, 1, .94))
    save(fig, out / "esp32-rx-inference-pipeline")


def main(args):
    import matplotlib
    matplotlib.use("Agg")
    matplotlib.rcParams.update({"font.family": "DejaVu Sans", "pdf.fonttype": 42,
                                "svg.fonttype": "none", "axes.spines.top": False,
                                "axes.spines.right": False})
    import matplotlib.pyplot as plt

    args.output.mkdir(parents=True, exist_ok=False)
    stage = control(plt, args.control, args.output)
    replay = sensors(plt, args.sensors, args.baseline, read(args.freeze)["artifacts"], args.output)
    if args.sensor_stages:
        sensor_stages(plt, args.sensor_stages, args.output)
    if args.smp:
        multicore(plt, args.smp, args.output)
    if args.pipeline_rx:
        mixed_pipeline(plt, args.pipeline_rx, args.output)
    freeze(args.output / "wait-summary.json", dict(stage_control_refinement_jobs=stage,
                                                  recorded_sensor_focal_job=replay))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for flag in ("control", "sensors", "baseline", "freeze", "output"):
        cli.add_argument("--" + flag, type=Path, required=True)
    cli.add_argument("--sensor-stages", type=Path)
    cli.add_argument("--smp", type=Path)
    cli.add_argument("--pipeline-rx", type=Path)
    main(cli.parse_args())
