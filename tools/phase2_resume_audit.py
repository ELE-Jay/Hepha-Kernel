"""Verify on-board continuation, dispatch and UART events against full inference."""

from statistics import median
import struct

from coordination_capture import events
from stm32f4 import require

HEADER = struct.Struct("<8I")
RECORD = struct.Struct("<24I")
WITH_SCORES = struct.Struct("<27I")
CASES = 8
UNITS = 67
PAUSES = (12, 54, 64)
HZ = 168_000_000


def verify_resumed(raw, serial_trace, oracle):
    tag, done, hz, images, units, activations, token, fields = HEADER.unpack_from(raw)
    require(tag == 0x48505253 and done == 0x444f4e45,
            "Resume test did not finish (state {:#x} {:#x})".format(tag, done))
    layout = {24: RECORD, 27: WITH_SCORES}.get(fields)
    require((hz, images, units) == (HZ, CASES, UNITS) and layout is not None
            and len(raw) == HEADER.size + 2*CASES*layout.size and min(activations, token) > 0,
            "Resume experiment header does not match")
    origin, trace = events(serial_trace)
    rows = []
    records = list(layout.iter_unpack(raw[HEADER.size:]))
    paired_scores = {}
    for trial, values in enumerate(records):
        sample, pause, label, digest, margin, start, end, steps, max_tile, resumed, release, done = values[:12]
        require(sample == trial//2 and pause == (trial ^ sample) & 1 and steps == UNITS and done,
                "Incomplete inference path")
        expected = oracle["records"][sample]
        require([label, digest, margin] == expected["full"], "Resumed output differs from the full graph")
        transfers = [values[12+i*4:16+i*4] for i in range(3)]
        require(all(670*(HZ//1_000_000) <= tc - tx for _, _, tx, tc in transfers),
                "Missing physical DMA-backed frame")
        require(resumed == 3*pause and all(bool(save and resume) == bool(pause)
                                          for save, resume, _, _ in transfers),
                "Suspension and restoration witnesses do not match")
        right = (records[trial+1][10] if trial+1 < len(records)
                 else origin + trace[-1]["cycle"] + 1)
        require(max(end, max(t[3] for t in transfers)) <= right, "Trial intervals overlap")
        edges = [e for e in trace if release-origin <= e["cycle"] < right-origin]
        stage = [e for e in edges if e["thread"] == 1]
        for name in ("stage_begin", "stage_end"):
            require([e["detail"] for e in stage if e["kind"] == name] == list(range(UNITS)),
                    "An execution unit was skipped or repeated")
        paused = [e for e in stage if e["kind"] == "inference_suspend"]
        restored = [e for e in stage if e["kind"] == "inference_resume"]
        workload = list(PAUSES) if pause else []
        require([e["detail"] for e in paused] == workload
                and [e["detail"] for e in restored] == workload, "Resumed cursors differ")
        begin = [e for e in stage if e["kind"] == "stage_begin"]
        for a, b in zip(paused, restored):
            require(a["cycle"] < b["cycle"] <= begin[a["detail"]]["cycle"],
                    "The next unit ran before resume")
            between = [e for e in edges if a["cycle"] < e["cycle"] < b["cycle"]]
            dispatches = [e["thread"] for e in between if e["kind"] == "dispatch"]
            require(dispatches and dispatches[0] == 2 and dispatches[-1] == 1
                    and any(e["kind"] == "wire_start" for e in between), "No actual UART task handoff")
        for kind in ("wire_start", "dma_complete", "wire_complete"):
            require(sum(e["kind"] == kind for e in edges) == 3, "Missing " + kind)
        require(0 < end-release <= HZ*3//4, "The declared inference deadline was missed")
        rows.append(dict(case=sample, dataset_index=expected["dataset_index"], policy=pause,
                         cycles=end-release, correct=label == expected["label"], early=False,
                         completed_units=steps, max_tile_cycles=max_tile,
                         suspensions=resumed, checkpoint_cycles=[t[0] for t in transfers if t[0]],
                         resume_cycles=[t[1] for t in transfers if t[1]],
                         uart_windows=[[t[2], t[3]] for t in transfers], token_bytes=token))
        if layout == WITH_SCORES:
            scores = struct.pack("<3I", *values[24:27])
            require(scores[10:] == b"\0\0", "Unexpected output padding")
            if sample in paired_scores:
                require(scores == paired_scores[sample], "Resumed Q7 output bytes differ")
            paired_scores[sample] = scores
            rows[-1]["output_bytes_hex"] = scores[:10].hex()
    return activations, rows


def resume_cost(rows):
    rate = HZ // 1_000_000
    save = [x/rate for r in rows for x in r["checkpoint_cycles"]]
    resume = [x/rate for r in rows for x in r["resume_cycles"]]
    return dict(suspensions=len(save), resume_token_bytes=rows[0]["token_bytes"],
                median_save_us=median(save), median_resume_us=median(resume),
                longest_tile_us=max(r["max_tile_cycles"] for r in rows)/rate)
