"""Plot actual Phase III dispatch, continuation and physical UART endpoints."""

import argparse
from pathlib import Path

from plot_phase2_traces import (
    COLORS, ESP_APP, ESP_PRO, F407, cortex_trace, final_figure, marker, window,
)
from plot_scheduler_trace import intervals, irq_slices
from stm32f4 import freeze, read, require, sha

F407_ROLES = {**F407, 6: "Permission probe", 255: "Other kernel thread"}
COLORS["Permission probe"] = "#9c4643"


def cortex_panel(ax, root, which, zoom=False):
    raw, origin, trace = cortex_trace(root)
    row = next(r for r in read(root / "verified.json")["records"] if r["reset"] == 1 and which(r))
    start = row["release"] - origin
    stop = start + row["cycles"]
    wire = [(row["tx_start"]-origin, row["wire_complete"]-origin, "USART on wire")]
    spans = intervals([(e["cycle"], e["thread"]) for e in trace if e["kind"] == "dispatch"],
                      trace[-1]["cycle"], F407_ROLES)
    pending = row["tx_release"]-origin
    left = pending - 168_000 if zoom else start
    right = row["wire_complete"]-origin+220_000 if zoom else stop+250_000
    window(ax, [("IRQ", irq_slices(trace)), ("Wire", wire), ("CPU", spans)],
           (left, right), start, 168_000)
    if zoom:
        for event, label, level in [("inference_suspend", "Save", 2.81),
                                    ("inference_resume", "Resume", 2.04)]:
            for edge in trace:
                if edge["kind"] == event and left <= edge["cycle"] < right:
                    marker(ax, edge["cycle"], start, 168_000, label, level, "#675088")
        marker(ax, pending, start, 168_000, "UART ready", 1.12, "#35746a")
    else:
        first = row["models"][0]
        marker(ax, first["finish"]-origin, start, 168_000,
               "A exits early" if first["early"] else "A finishes full model", 1.05, "#325672")
    ax.set_xlabel("Milliseconds from model release")
    return raw


def cortex_figure(plt, archive, out):
    fig, axes = plt.subplots(2, 2, figsize=(10.8, 4.7))
    native = archive / "f407-zephyr-formal-v2"
    hepha = archive / "f407-hepha-formal-v2"
    protected = archive / "protected-smoke-v2"
    sources = []
    for ax, (title, root, pick, zoom) in zip(axes.flat, [
        ("Zephyr · frozen native priorities", native, lambda r: r["case"] == 0, False),
        ("Hepha · same image input", hepha, lambda r: r["case"] == 0, False),
        ("Hepha · reference requires full inference", hepha, lambda r: r["case"] == 5, False),
        ("Hepha · protected task with UART handoff", protected,
         lambda r: r["policy"] == 2 and r["models"][0]["suspensions"] > 0, True),
    ]):
        sources.append(cortex_panel(ax, root, pick, zoom))
        ax.set_title(title, loc="left", fontsize=9)
    fig.suptitle("STM32F407 dispatch and UART DMA · reset 1")
    final_figure(fig, out / "f407-mixed-paths",
                 ["Camera A", "Camera B", "UART worker", "ADC task", "USART on wire", "Interrupt"])
    plt.close(fig)
    return sources


def esp_panel(ax, root, phase, policy):
    raw = root / "reset-1.uart"
    require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "ESP32 serial hash differs")
    trace = read(root / "dispatch-traces.json")["1"]["events"]
    jobs = [r for r in read(root / "verified.json")["records"] if
            r["reset"] == 1 and r["phase"] == phase and r["policy"] == policy]
    a, _, b = jobs
    origin = a["release"]
    lanes = [("UART", [(r["tx_start"], r["wire_complete"], "USART on wire") for r in jobs])]
    for cpu, label, roles in [(1, "APP", ESP_APP), (0, "PRO", ESP_PRO)]:
        switches = [(stamp, task) for stamp, core, kind, task in trace if core == cpu and kind == 1]
        lanes.append((label, intervals(switches, trace[-1][0], roles)))
    window(ax, lanes, (origin, max(r["wire_complete"] for r in jobs)+4_000), origin, 1000)
    marker(ax, a["camera_a_release"], origin, 1000, "A releases", 2.86, "#355e7e")
    if b.get("suspended_at_us") is not None:
        label = f"B moves after unit {b['move_unit']}" if b.get("move_unit") else "B moves"
        marker(ax, b["suspended_at_us"], origin, 1000, label, 1.05, "#8a603d")
    ax.set_xlabel("Milliseconds from window release")
    return raw


def placement_figure(plt, phase2, archive, out):
    original = phase2 / "results/phase2/multicore/esp-v1"
    corrected = archive / "esp-lookahead-smoke-v2"
    holdout = archive / "esp-placement-v3"
    cases = [
        ("Phase II · staggered dynamic", original, "dynamic"),
        ("Phase III · staggered dynamic", corrected, "dynamic"),
        ("Phase III · same workload with fixed APP", corrected, "fixed-app"),
    ]
    if (holdout / "verified.json").is_file():
        cases.append(("Frozen 125 ms holdout · dynamic", holdout, "dynamic"))
    fig, axes = plt.subplots(2, 2, figsize=(10.8, 4.7))
    sources = []
    for ax, (title, root, policy) in zip(axes.flat, cases):
        ax.set_title(title, loc="left", fontsize=9)
        sources.append(esp_panel(ax, root, "staggered", policy))
    for ax in list(axes.flat)[len(cases):]:
        ax.set_visible(False)
    fig.suptitle("ESP32 measured placement · reset 1")
    final_figure(fig, out / "esp32-staggered-placement",
                 ["Camera A", "Camera B", "Speech", "UART worker", "USART on wire", "Idle"])
    plt.close(fig)
    return sources




def later_boundary_figure(plt, archive, out):
    baseline, burst = archive / "esp-placement-v3", archive / "esp-late-target-v2"
    if not all((root / "verified.json").is_file() for root in (baseline, burst)):
        return []
    fig, axes = plt.subplots(1, 2, figsize=(9.4, 2.8))
    sources = []
    for ax, root, label in zip(axes, (baseline, burst),
                               ("Ordinary speech release", "APP occupied by a speech burst")):
        sources.append(esp_panel(ax, root, "staggered", "dynamic"))
        ax.set_title(label, loc="left", fontsize=9)
    fig.suptitle("ESP32 placement when APP becomes available · reset 1")
    final_figure(fig, out / "esp32-later-checkpoint",
                 ["Camera A", "Camera B", "Speech", "UART worker", "USART on wire", "Idle"])
    plt.close(fig)
    return sources

def w7_rows(root):
    raw = root / "reset-1.uart"
    require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "W7 serial hash differs")
    episodes = {}
    episode = None
    for line in raw.read_bytes().splitlines():
        if line.startswith(b"HEPHA ESP32 EPISODE "):
            episode = int(line.split()[-1])
            episodes[episode] = []
        if line.startswith(b"HEPHA ESP32 FLOW 6 "):
            episodes[episode].append(tuple(map(int, line.split()[3:])))
    return raw, episodes


def w7_figure(plt, archive, out):
    names = ["esp-hepha-batch-v1", "esp-hepha-w7-v2", "esp-native-w7-v1"]
    roots = [archive / name for name in names]
    if not all((root / "verified.json").exists() for root in roots):
        return []
    paths, runs = zip(*(w7_rows(root) for root in roots))
    episode = next(i for i, rows in runs[0].items()
                   if any(m == 0 and finish-release > 175_000 for _, m, release, _, finish, *_ in rows))
    fig, axes = plt.subplots(1, 3, figsize=(11, 2.9), sharex=True)
    role = ["Camera A", "Speech", "Camera B"]
    for ax, label, run in zip(axes, ("Hepha before repair", "Hepha with deadline-aware placement",
                                     "ESP-IDF FreeRTOS"), runs):
        lanes = []
        for _, m, release, start, end, *rest in run[episode]:
            lanes.append((role[m], [(start-release, end-release, role[m])]))
        require(len(lanes) == 3, "Required W7 records are missing")
        window(ax, lanes, (0, 200_000), 0, 1000)
        marker(ax, 175_000, 0, 1000, "A due", 1.78, "#934b45")
        ax.set_xlabel("Milliseconds from window release")
        ax.set_title(label, loc="left", fontsize=9)
    fig.suptitle(f"W7 model start to finish, including waiting · fixture {(6+episode*7)%23}")
    final_figure(fig, out / "esp32-w7-deadline-repair", role)
    plt.close(fig)
    return list(paths)

def main(archive, phase2, out=None):
    import matplotlib
    matplotlib.use("Agg")
    matplotlib.rcParams.update({"font.family": "DejaVu Sans", "font.size": 8,
        "pdf.fonttype": 42, "svg.fonttype": "none", "axes.spines.top": False,
        "axes.spines.right": False})
    import matplotlib.pyplot as plt

    out = out or archive / "timelines"
    if (out / "trace-inputs.json").exists():
        for path, digest in read(out / "trace-inputs.json").items():
            require(sha(Path(path)) == digest, "Existing figure source hash differs")
        return
    out.mkdir(parents=True, exist_ok=True)
    sources = [*cortex_figure(plt, archive, out), *placement_figure(plt, phase2, archive, out),
               *w7_figure(plt, archive, out), *later_boundary_figure(plt, archive, out)]
    freeze(out / "trace-inputs.json", {str(path): sha(path) for path in sources})


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("archive", type=Path)
    cli.add_argument("phase2", type=Path)
    cli.add_argument("--output", type=Path)
    args = cli.parse_args()
    main(args.archive, args.phase2, args.output)
