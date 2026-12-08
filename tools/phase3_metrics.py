"""Summarize Phase III at the independent reset and finite workload levels."""

import argparse
from pathlib import Path
from statistics import median

from coordination_capture import events
from phase3_esp_batch import describe
from plot_scheduler_trace import clip, intervals, irq_slices
from stm32f4 import freeze, read, require, sha

STM32 = {"Hepha": "hepha", "FreeRTOS": "freertos", "Zephyr": "zephyr", "RT-Thread": "rtthread"}
NAMES = {"Hepha": "esp-hepha-batch-v1", "ESP-IDF FreeRTOS": "esp-native-batch-v1"}


def grouped_f407(path):
    run = read(path / "verified.json")
    rows = run["records"]
    resets = sorted({r["reset"] for r in rows})
    require(len(resets) == 10 and len(rows) == 540, "Incomplete matched STM32 result")
    arms = {}
    for index in resets:
        group = [r for r in rows if r["reset"] == index]
        arms[str(index)] = dict(joint=describe([r["cycles"]/168 for r in group]),
            uart=describe([r["uart_cycles"]/168 for r in group]),
            offered_ai=len(group)*2, early=sum(r["early"] for r in group),
            on_time=sum(r["joint_on_time"] for r in group))
    return dict(resets=arms, windows=len(rows), offered_ai=len(rows)*2,
        joint_on_time=sum(r["joint_on_time"] for r in rows), misses_uart=sum(not r["uart_on_time"] for r in rows),
        early=sum(r["early"] for r in rows), wrong_labels=sum(not m["correct"] for r in rows for m in r["models"]),
        by_phase={str(phase): describe([r["cycles"]/168 for r in rows if r["phase_ms"] == phase])
                  for phase in (5, 20, 35)},
        joint=describe([r["cycles"]/168 for r in rows]), uart=describe([r["uart_cycles"]/168 for r in rows]))


def paired_effect(hepha, control):
    deltas = [100*(a/b-1) for a,b in zip(hepha, control)]
    return dict(median_change_pct=median(deltas), min_reset_change_pct=min(deltas),
                max_reset_change_pct=max(deltas), lower=sum(d < 0 for d in deltas))


def f407_trace_breakdown(root, arm):
    result = root / f"f407-{arm}-formal-v2"
    trace_path = root / "f407-rtthread-formal-v1" if arm == "rtthread" else result
    raw = trace_path / "reset-1.trace"
    require(sha(raw) == read(raw.with_suffix(".json"))["trace_sha256"], "Dispatch trace hash differs")
    origin, trace = events(raw.read_bytes())
    roles = {r["thread"]: r["thread"] for r in trace if r["kind"] == "dispatch"}
    cpu = intervals([(e["cycle"], e["thread"]) for e in trace if e["kind"] == "dispatch"],
                    trace[-1]["cycle"], roles)
    irqs = irq_slices(trace)
    records = [r for r in read(result / "verified.json")["records"] if r["reset"] == 1][:18]
    decomposition = []
    for row in records:
        models = []
        for role, model in enumerate(row["models"], 1):
            start, finish = model["start"]-origin, model["finish"]-origin
            owned = [(a,b) for a,b,task in clip(cpu,start,finish) if task == role]
            span = sum(b-a for a,b in owned)
            irq = sum(min(b,d)-max(a,c) for a,b in owned for c,d,_ in irqs if a<d and c<b)
            require(0 <= irq <= span <= finish-start and span > 0, "Incomplete CPU service bracket")
            models.append(dict(before_dispatch_us=(model["start"]-row["release"])/168,
                off_cpu_us=(finish-start-span)/168, running_without_recorded_irq_us=(span-irq)/168,
                recorded_irq_while_running_us=irq/168))
        decomposition.append(dict(case=row["case"], release_phase_ms=row["phase_ms"], models=models,
            uart_queue_us=(row["tx_start"]-row["tx_release"])/168,
            uart_to_dma_complete_us=(row["dma_complete"]-row["tx_start"])/168,
            dma_to_wire_complete_us=(row["wire_complete"]-row["dma_complete"])/168))
    return decomposition


def f407_comparison(root):
    systems = {label: grouped_f407(root / f"f407-{arm}-formal-v2") for label, arm in STM32.items()}
    ours = [r["joint"]["p50"] for r in systems["Hepha"]["resets"].values()]
    effects = {label: paired_effect(ours, [r["joint"]["p50"] for r in data["resets"].values()])
               for label, data in systems.items() if label != "Hepha"}
    return dict(systems=systems, paired_reset_p50=effects,
                reset_1_first_18_breakdown={name: f407_trace_breakdown(root, arm)
                                           for name, arm in STM32.items()})


def esp_comparison(root):
    datasets = {k: read(root / v / "verified.json") for k,v in NAMES.items()}
    stats = {}
    for name, run in datasets.items():
        summary = run["summary"]
        require(summary["resets"] == len(run["per_reset"]) == 10, "Incomplete matched ESP32 result")
        metrics = summary["workloads"]
        stats[name] = {}
        for w, m in metrics.items():
            require(m["windows"] == 1000 and m["released"] >= 1000, "Short ESP32 release sequence")
            maximum = max(r["workloads"][w]["window_us"]["maximum"] for r in run["per_reset"])
            stats[name][w] = dict(**m, max_observed_window_us=maximum)
        stats[name]["resources"] = dict(stack_watermarks=[r["stacks"] for r in run["per_reset"]],
            native_heap=[r["native_heap"] for r in run["per_reset"]])
        stats[name]["batch_effective_per_s"] = (
            sum(m["effective"] for m in metrics.values())/(summary["total_elapsed_us"]/1_000_000))
    paired = {}
    hepha, freertos = datasets["Hepha"]["per_reset"], datasets["ESP-IDF FreeRTOS"]["per_reset"]
    for w in hepha[0]["workloads"]:
        p50 = lambda data: [r["workloads"][w]["window_us"]["p50"] for r in data]
        paired[w] = paired_effect(p50(hepha), p50(freertos))
    return dict(systems=stats, paired_reset_p50=paired)


def tiles(root, expected_modes):
    durations = {"all": [], "longest_class": []}
    for raw in sorted(root.glob("reset-*.trace")):
        require(sha(raw) == read(raw.with_suffix(".json"))["trace_sha256"], "Tile trace differs")
        _, records = events(raw.read_bytes())
        begin = {}
        for e in records:
            key = (e["thread"], e["detail"])
            if e["kind"] == "stage_begin":
                require(key not in begin, "Unfinished tile")
                begin[key] = e["cycle"]
            elif e["kind"] == "stage_end":
                span = (e["cycle"] - begin.pop(key))/168
                durations["all"].append(span)
                if e["detail"] in expected_modes:
                    durations["longest_class"].append(span)
        require(not begin, "Incomplete tile timings")
    return {k: dict(samples=len(v), **describe(v)) for k,v in durations.items()}


def main(archive, phase2):
    data = dict(
        stm32=f407_comparison(archive),
        esp32=esp_comparison(archive),
        tile_brackets={
            "coarse": tiles(phase2 / "results/phase2/mixed_workloads/f407-v1", range(62, 66)),
            "fine": tiles(archive / "f407-fine-smoke-v1", range(62, 70)),
        },
    )
    for name in ("f407-hepha-endurance-v1", "f407-ipc-v1", "esp-endurance-v1",
                 "esp-native-handoff-v1", "esp-placement-v3", "protected-smoke-v2", "esp-overload-v1",
                 "esp-hepha-w7-v2", "esp-native-w7-v1", "esp-runtime-endurance-v2", "esp-late-target-v2"):
        p = archive / name / "verified.json"
        if p.is_file():
            data[name] = read(p)["summary"]
    protected = read(archive / "protected-smoke-v2" / "verified.json")["records"]
    trusted = read(archive / "f407-hepha-formal-v2" / "verified.json")["records"]
    data["stm32_protected_context_us"] = {
        str(case): {
            name: median(r["cycles"]/168 for r in rows if r["policy"] == 2 and r["case"] == case)
            for name, rows in (("protected", protected), ("trusted", trusted))
        }
        for case in range(6)
    }
    data["native_f407_stacks"] = {}
    for name, arm in STM32.items():
        build = archive / f"f407-{arm}-memory-v1" / "verified.json"
        if build.is_file():
            data["native_f407_stacks"][name] = read(build)["summary"]["resources_per_reset"]
    freeze(archive / "phase3-metrics.json", data)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("phase2", type=Path)
    args = parser.parse_args()
    main(args.archive, args.phase2)
