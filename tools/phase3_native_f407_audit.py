"""Verify the native same-model workload against frozen Phase II images."""

import struct

from coordination_capture import events
from phase2_unified_audit import HZ, ROW
from stm32f4 import require

HEADER = struct.Struct("<12I")


def verify_native(raw, trace_data, oracle):
    header = HEADER.unpack_from(raw)
    count = header[3]
    require(header[:3] == (0x48504e33, 0x444f4e45, HZ) and count in (18, 54) and header[4] == 24
            and header[7:9] == (365, 0), f"Native witness incomplete or clock differs {header[:9]!r}")
    _, stream = events(trace_data)
    sensor = [e for e in stream if e["kind"] == "sensor_sample"]
    require(header[5] == len(sensor) and len(sensor) > 100
            and all(0 < e["detail"] < 4095 for e in sensor), "ADC evidence differs")
    require({1, 2, 3, 5} <= {e["thread"] for e in stream if e["kind"] == "dispatch"},
            "One or more native workers did not execute")
    for kind in ("wire_start", "dma_complete", "wire_complete"):
        require(sum(e["kind"] == kind for e in stream) == count, "Physical UART trace is incomplete")
    results = []
    end = HEADER.size + count*ROW.size
    require(len(raw) in (end, end+48), "Incorrect native record length")
    for i, row in enumerate(ROW.iter_unpack(raw[HEADER.size:end])):
        case, policy, phase, release, tx_release, tx_start, dma, wire = row[:8]
        require(case == (i % 18)//3 and policy == 1 and phase == (5, 20, 35)[case%3],
                "Unexpected workload or native policy")
        require(abs(tx_release-release-phase*(HZ//1000)) <= HZ//10000
                and tx_release <= tx_start < dma < wire and wire-tx_start >= 1340*(HZ//1_000_000),
                "Native UART physical release or completion differs")
        models = []
        for role in (0, 1):
            start, end, label, digest, margin, steps, pauses, longest = row[8+role*8:16+role*8]
            sample = oracle["records"][case+role]
            early = role == 0 and sample["eligible"] and (count == 18 or case != 5)
            expected = sample["early" if early else "full"]
            require([label, digest, margin] == expected and steps == (49 if early else 67)
                    and release <= start < end and pauses == 0 and longest > 0, "Model execution differs")
            models.append(dict(label=label, finish=end, start=start, correct=label == sample["label"],
                               on_time=end-release <= HZ//4, early=early, max_tile_cycles=longest,
                               cycles=end-release, suspensions=pauses))
        on_time = wire-tx_release <= HZ//50
        results.append(dict(case=case, policy=0, phase_ms=phase, release=release, models=models,
                            correct=all(m["correct"] for m in models), early=models[0]["early"],
                            cycles=max(wire, *(m["finish"] for m in models))-release,
                            tx_release=tx_release, tx_start=tx_start, dma_complete=dma, wire_complete=wire,
                            uart_cycles=wire-tx_release, uart_on_time=on_time,
                            joint_on_time=on_time and all(m["on_time"] and m["correct"] for m in models)))
    require(len(results) == count, "Native witness omitted windows")
    return None, results


def native_memory(raw):
    count = HEADER.unpack_from(raw)[3]
    end = HEADER.size + count*ROW.size
    if len(raw) == end:
        return None
    capacity, used, *words = struct.unpack_from("<12I", raw, end)
    require(0 <= used <= capacity, "Native heap witness differs")
    stacks = {}
    for i, role in enumerate(("model_a", "model_b", "uart", "supervisor", "adc")):
        reserved, touched = words[i*2:i*2+2]
        require(0 < touched < reserved, f"Invalid native stack watermark: {role}")
        stacks[role] = dict(reserved_bytes=reserved, touched_bytes=touched)
    return dict(heap_reserved_bytes=capacity, heap_peak_allocated_bytes=used, thread_stacks=stacks)
