"""Replay the full Hepha scheduler versus both native priority assignments."""

from math import ceil
from statistics import median
import struct

from coordination_capture import events
from stm32f4 import require

HEADER = struct.Struct("<8I")
ROW = struct.Struct("<24I")
HZ = 168_000_000
CASES = 6
MODES = ("model-first", "uart-first", "unified")


def verify_unified(raw, trace_data, oracle, with_sensor=False, protected=False, fine=False, formal=False):
    tag, done, hz, cases, margin, ai_due, uart_due, fields = HEADER.unpack_from(raw)
    require(tag == 0x4850554e and done == 0x444f4e45,
            "Mixed run unfinished ({:#x}, {:#x})".format(tag, done))
    require((hz, cases, margin, ai_due, uart_due, fields) ==
            (HZ, CASES, oracle["margin"], HZ//4, HZ//50, ROW.size//4)
            and len(raw) == HEADER.size + (9 if formal else 3)*CASES*ROW.size,
            "Unified experiment header differs")
    origin, trace = events(trace_data)
    decoded = []
    for words in ROW.iter_unpack(raw[HEADER.size:]):
        row = list(words)
        for i in (3, 4, 5, 6, 7, 8, 9, 16, 17):
            row[i] = origin + ((row[i] - origin) & 0xffffffff)
        decoded.append(row)
    records = []
    for index, row in enumerate(decoded):
        case, policy, phase, release, tx_release, tx_start, dma, tc = row[:8]
        require(case == (index % (3*CASES))//3 and policy == (2 if formal else (index+case)%3)
                and phase == (5, 20, 35)[case%3],
                "Wrong task topology, phase or arm order")
        require((phase-1.1)*HZ/1000 <= tx_release-release <= (phase+.1)*HZ/1000
                and tx_release < tx_start < dma < tc and tc-tx_start >= 1340*(HZ//1_000_000),
                "Incorrect physical UART timing")
        stop = decoded[index+1][3] if index+1 < len(decoded) else max(
            tc, row[9], row[17], origin+trace[-1]["cycle"])+1
        edges = [e for e in trace if release-origin <= e["cycle"] < stop-origin]
        tx_task = 4 if policy == 1 else 3
        traced = not formal or index < 3*CASES
        if traced:
            require(any(e["thread"] == tx_task and e["kind"] == "dispatch"
                        and tx_release-origin <= e["cycle"] <= tx_start-origin for e in edges),
                    "UART was not actually dispatched after its release")
            require(all(sum(e["kind"] == kind for e in edges) == 1 for kind in
                        ("wire_start", "dma_complete", "wire_complete")), "Wrong DMA/USART completion sequence")
        models = []
        for worker in (0, 1):
            start, end, label, digest, reported_margin, steps, pauses, longest = row[8+worker*8:16+worker*8]
            sample = oracle["records"][case+worker]
            early = worker == 0 and sample["eligible"] and (not (protected or formal) or case != CASES-1)
            expected = sample["early"] if early else sample["full"]
            require([label, digest, reported_margin] == expected and steps == (49 if early else 71 if fine else 67)
                    and release <= start < end < stop, "Wrong model output or path")
            task_events = [e for e in edges if e["thread"] == worker+1]
            if traced:
                for name in ("stage_begin", "stage_end"):
                    require([e["detail"] for e in task_events if e["kind"] == name] == list(range(steps)),
                            "Incorrect tile order in mixed workload")
            saves = [e for e in task_events if e["kind"] == "inference_suspend"]
            resumes = [e for e in task_events if e["kind"] == "inference_resume"]
            if traced:
                require(len(saves) == len(resumes) == pauses and (policy == 2 or pauses == 0)
                        and len([e for e in task_events if e["kind"] == "early_exit"]) == int(early),
                        "Kernel continuation event count differs")
            for save, resume in zip(saves, resumes):
                seq = [e["thread"] for e in edges if e["kind"] == "dispatch"
                       and save["cycle"] < e["cycle"] < resume["cycle"]
                       and (not with_sensor or e["thread"] != 5)
                       and (not protected or e["thread"] != 6)]
                require(save["detail"] == resume["detail"] and seq and seq[0] == tx_task
                        and seq[-1] == worker+1, "Suspended job did not dispatch/resume as recorded")
            models.append(dict(label=label, finish=end, start=start, correct=label == sample["label"],
                               on_time=end-release <= ai_due, early=bool(early), max_tile_cycles=longest,
                               cycles=end-release, suspensions=pauses))
        records.append(dict(case=case, policy=policy, phase_ms=phase, release=release, models=models,
                            correct=all(m["correct"] for m in models), early=models[0]["early"],
                            cycles=max(tc, *(m["finish"] for m in models))-release, tx_release=tx_release,
                            tx_start=tx_start, dma_complete=dma, wire_complete=tc, uart_cycles=tc-tx_release,
                            uart_on_time=tc-tx_release <= uart_due,
                            joint_on_time=tc-tx_release <= uart_due
                                and all(m["on_time"] and m["correct"] for m in models)))
    return None, records


def describe_unified(rows):
    rate = HZ//1_000_000
    def timings(cycles):
        values = sorted(x/rate for x in cycles)
        return dict(median_us=median(values), p95_us=values[ceil(.95*len(values))-1],
                    p99_us=values[ceil(.99*len(values))-1])
    return dict(windows=len(rows), joint_on_time=sum(r["joint_on_time"] for r in rows),
                correct_model_jobs=sum(m["correct"] for r in rows for m in r["models"]),
                model_misses=sum(not m["on_time"] for r in rows for m in r["models"]),
                uart_misses=sum(not r["uart_on_time"] for r in rows),
                suspensions=sum(m["suspensions"] for r in rows for m in r["models"]),
                early_exits=sum(r["early"] for r in rows), joint=timings([r["cycles"] for r in rows]),
                uart=timings([r["uart_cycles"] for r in rows]),
                uart_queue=timings([r["tx_start"]-r["tx_release"] for r in rows]),
                model_a=timings([r["models"][0]["cycles"] for r in rows]),
                model_b=timings([r["models"][1]["cycles"] for r in rows]))
