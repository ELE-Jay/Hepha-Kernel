"""Check repeated ESP32 episodes against identical frozen workload definitions."""

from collections import defaultdict
from math import ceil
from statistics import median

from stm32f4 import require

PREFIX = b"HEPHA ESP32 "
MODELS = (1, 1, 2, 2, 3, 2, 3)
OS_TASKS = (1, 2, 1, 2, 2, 2, 2)
JOBS = [(case, model) for case, count in enumerate(MODELS) for model in range(count)]


def episode_records(index, lines, oracle, native, native_handoff=False, overload=False, only_w7=False, runtime=False):
    flow, frames, rx, moves, tx, trace, native_moves = [], [], {}, {}, {}, [], {}
    start_cores = {}
    cases = [6] if only_w7 else range(len(MODELS))
    expected_jobs = [(case, model) for case, model in JOBS if case in cases]
    startup, footer = None, None
    for line in lines:
        if len(line) == 6 and line.startswith(b"P") and line.endswith(b"!"):
            frames.append(line)
        if not line.startswith(PREFIX):
            continue
        fields = line[len(PREFIX):].split()
        label, values = fields[0], fields[1:]
        if label == (b"FREERTOS-PHASE3" if native else b"PHASE3"):
            require(startup is None, "Repeated episode header")
            startup = tuple(map(int, values))
        elif label == b"FLOW":
            flow.append(tuple(map(int, values)))
        elif label == b"RX":
            case, mark = map(int, values)
            rx[case] = mark
        elif label == b"MOVE":
            case, flight, a_release = map(int, values)
            moves[case] = (flight, a_release)
        elif label == b"STARTCORE":
            case, core = map(int, values)
            require(case not in start_cores and core in (0, 1), "Invalid initial core")
            start_cores[case] = core
        elif label == b"NATIVE-MOVE":
            case, sent, received = map(int, values)
            require(case not in native_moves and sent < received, "Invalid native handoff")
            native_moves[case] = (sent, received)
        elif label == b"TXCORE":
            case, model, core = map(int, values)
            tx[case, model] = core
        elif label == b"SWITCH":
            trace.append(tuple(map(int, values)))
        elif label == b"DONE":
            require(footer is None, "Repeated episode footer")
            footer = int(values[0])
    require(footer == len(expected_jobs) == len(frames) and set(rx) == set(cases)
            and [r[:2] for r in flow] == expected_jobs, f"Episode {index} lost requests, model outputs or wire frames")
    if native:
        require(startup == (240_000_000, 1000, len(expected_jobs)) and not trace, "Native conditions differ")
    else:
        require(startup and startup[:2] == (240_000_000, 1000) and startup[4:] == (len(trace), 0)
                and (index != 0 or trace) and set(tx) == set(expected_jobs)
                and set(moves) == set(cases) and all(a[0] <= b[0] for a,b in zip(trace, trace[1:])),
                "Incomplete or nonmonotonic Hepha dispatch witness")
    require(set(native_moves) == ({4, 6} if native_handoff else set()), "Native handoff witness differs")
    expected_start_cores = {case for case in cases if MODELS[case] == 3} if runtime else set()
    require(set(start_cores) == expected_start_cores, "Missing deadline-triggered placement evidence")
    records = []
    for r in flow:
        case, model, release, began, end, label, digest, margin, core, decision, control, send, tc, seq = r
        sample_id = (case + index*7) % 23 + int(model == 2)
        sample = oracle["speech" if model == 1 else "image"][sample_id]
        early = sample["eligible"] and (model == 0 or model == 1 and case != 6)
        moved = bool(moves.get(case, (0, 0))[0]) and model == 2
        direct = model == 2 and start_cores.get(case) == 1
        require(not (direct and moved), "Initial placement was counted as migration")
        assigned = int(model == 1 or model == 2 and (native or moved or direct))
        require(core == assigned and [label, digest, margin] == sample["early" if early else "full"],
                f"Phase III prediction or owner differs at episode {index}, workload {case}, model {model}")
        require(release <= began < end <= control <= send < tc and release < rx[case] <= control
                and tc-send >= 670 and 1 <= seq <= len(frames), "Invalid causal endpoint order")
        if case == 6 and model == 2:
            require(began-release >= 11_000, "The delayed job began before release")
        threshold = 44 if case == 5 else 40 if case % 2 else 24
        require(decision == label | (128 if margin < threshold else 0)
                and frames[seq-1] == f"P{case}{model}{decision:02x}!".encode(), "Incorrect physical report bytes")
        deadlines = (175_000, 2_000, 70_000) if overload else (175_000, 40_000, 350_000)
        deadline = deadlines[model] if case == 6 else 350_000
        if trace:
            started_on = int(model == 1 or direct)
            slot = 1 if direct else (3, 0, 4)[model]
            running = [thread for t, cpu, kind, thread in trace if kind == 1 and cpu == started_on and t <= began]
            require(running and running[-1] == slot, "Model start lacks matching native dispatch")
            if moved:
                transfer = [(t, cpu, kind, thread) for t, cpu, kind, thread in trace
                            if kind in (4, 5) and began <= t <= end]
                require([item[1:] for item in transfer] == [(0, 4, 4), (1, 5, 1)]
                        and transfer[1][0]-transfer[0][0] == moves[case][0]-1, "Continuation witness differs")
        flight = moves[case][0]-1 if moved else None
        if model == 2 and native_handoff:
            sent, received = native_moves[case]
            require(began < sent < received < end, "Native work is outside the suspended interval")
            flight = received - sent
        records.append(dict(case=case, model=model, input=sample_id, early=early, correct=label == sample["label"],
            model_us=end-release, model_wait_us=began-release, model_on_time=end-release <= deadline,
            uart_us=tc-rx[case], uart_service_us=tc-max(rx[case],end), uart_on_time=tc-max(rx[case],end) <= 20_000,
            finish_us=tc-release, migration_us=flight, sequence=seq, start_core=int(model == 1 or direct or native and model == 2)))
    require({r["sequence"] for r in records} == set(range(1, len(expected_jobs)+1)), "Duplicate wire sequence")
    order = sorted(flow, key=lambda row: row[-1])
    require(all(a[-2] <= b[-3] for a,b in zip(order,order[1:])), "Overlapping serial reports")
    return records


def describe(values):
    ordered = sorted(values)
    result = dict(p50=median(ordered), p95=ordered[ceil(.95*len(ordered))-1], maximum=ordered[-1])
    if len(ordered) >= 1000:
        result["p99"] = ordered[ceil(.99*len(ordered))-1]
    return result


def verify_batch(path, oracle, native, endurance, native_handoff=False, overload=False, only_w7=False, runtime=False):
    grouped = defaultdict(list)
    lines = []
    current, total, elapsed = None, None, None
    stacks, heap = {}, None
    ordinal = 0
    for line in path.read_bytes().splitlines():
        if line.startswith(PREFIX + b"EPISODE "):
            current = int(line.split()[-1])
            require(current == ordinal and not lines, "Invalid episode order")
        elif line.startswith(PREFIX + b"BATCH-DONE "):
            total, elapsed = map(int, line.split()[-2:])
        elif line.startswith(PREFIX + b"STACK "):
            core, slot, reserved, touched = map(int, line.split()[-4:])
            require(0 <= touched <= reserved, "Invalid stack watermark")
            stacks[f"{core}:{slot}"] = dict(reserved=reserved, touched=touched)
        elif line.startswith(PREFIX + b"HEAP "):
            capacity, free, minimum = map(int, line.split()[-3:])
            require(0 <= minimum <= free <= capacity, "Invalid ESP-IDF heap watermark")
            heap = dict(capacity=capacity, free=free, minimum_free=minimum,
                        max_accounted_used=capacity-minimum)
        elif current is not None:
            lines.append(line)
            if line.startswith(PREFIX + b"DONE "):
                jobs = episode_records(current, lines, oracle, native, native_handoff, overload, only_w7, runtime)
                for case in {r["case"] for r in jobs}:
                    count = MODELS[case]
                    rows = [r for r in jobs if r["case"] == case]
                    require(len(rows) == count, "Workload omitted an admitted inference")
                    grouped[case].append(rows)
                lines = []
                ordinal += 1
                current = None
    require(current is None and total == ordinal and len(stacks) >= 5
            and (elapsed is not None and elapsed >= 1_800_000_000 if endurance else total == 100),
            "The registered ESP32 run did not finish")
    result = {}
    for case, windows in sorted(grouped.items()):
        jobs = [r for w in windows for r in w]
        moved = [r["migration_us"] for r in jobs if r["migration_us"] is not None]
        effective = sum(r["correct"] and r["model_on_time"] and r["uart_on_time"] for r in jobs)
        result[f"W{case+1}"] = dict(windows=len(windows), released=len(jobs), admitted=len(jobs),
            rejected=0, failed=0, cancelled=0, model_late=sum(not r["model_on_time"] for r in jobs),
            uart_late=sum(not r["uart_on_time"] for r in jobs), early=sum(r["early"] for r in jobs),
            incorrect=sum(not r["correct"] for r in jobs), effective=effective,
            joint_on_time=sum(all(r["model_on_time"] and r["uart_on_time"] for r in w) for w in windows),
            joint_on_time_correct=sum(all(r["correct"] and r["model_on_time"] and r["uart_on_time"] for r in w)
                                      for w in windows),
            window_us=describe([max(r["finish_us"] for r in w) for w in windows]),
            model_us=describe([r["model_us"] for r in jobs]),
            model_wait_us=describe([r["model_wait_us"] for r in jobs]),
            rx_irq_to_wire_us=describe([r["uart_us"] for r in jobs]),
            uart_service_us=describe([r["uart_service_us"] for r in jobs]),
            migrations=len(moved), migration_us=describe(moved) if moved else None,
            models=MODELS[case], os_tasks=OS_TASKS[case])
        if only_w7 or runtime:
            result[f"W{case+1}"]["B_initial_app"] = sum(r["model"] == 2 and r["start_core"] == 1 for r in jobs)
    return dict(episodes=total, elapsed_us=elapsed, workloads=result, stacks=stacks, native_heap=heap)
