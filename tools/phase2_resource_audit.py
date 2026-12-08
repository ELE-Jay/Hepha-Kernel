"""Verify the temperature sampling, execution and RAM witnesses."""

import struct

from coordination_capture import events
from phase2_unified_audit import HZ, MODES
from stm32f4 import require

ROLE_NAMES = ("supervisor", "image_a", "image_b", "uart_low", "uart_high", "adc", "unused", "idle")


def verify_resources(raw, trace, first_pass, flash, passes=20, protected=False):
    a = struct.unpack("<48I", raw)
    require(a[:5] == (0x4850524d, 0x444f4e45, HZ, passes, 18*passes), "Mixed study did not complete")
    (elapsed, adc_count, adc_low, adc_high, adc_gap, static_ram, heap_used, heap_peak, heap_capacity,
     msp_capacity, msp_touched) = a[5:16]
    require(elapsed >= 2200*passes and abs(adc_count - elapsed//20) <= 3
            and 0 < adc_low <= adc_high < 4095 and 0 < adc_gap/(HZ//1000) <= 22,
            "Missing, saturated, or excessively delayed ADC conversions")
    _, stream = events(trace)
    samples = [e for e in stream if e["kind"] == "sensor_sample"]
    require(len(samples) > 100 and all(e["thread"] == 5 and adc_low <= e["detail"] <= adc_high
                for e in samples), "ADC task trace is absent or differs")
    require(0 < static_ram < 128*1024 and 0 < heap_used <= heap_peak <= heap_capacity == 32768
            and 0 < msp_touched <= msp_capacity == 8192 and a[28:32] == (20, 24, 0, 0),
            "Allocation or MSP witness is inconsistent")
    stacks = {}
    for i, name in enumerate(ROLE_NAMES):
        if protected and name == "unused":
            name = "fault_probe"
        reservation, maximum = a[32+2*i:34+2*i]
        require((0 < maximum < reservation) if name != "unused" else reservation == maximum == 0,
                f"Missing or saturated stack canary for {name}")
        if reservation:
            stacks[name] = dict(reserved_bytes=reservation, touched_bytes=maximum)
    require(sum(s["reserved_bytes"] for s in stacks.values()) <= heap_used,
            "Task stacks were not accounted for by the allocator")
    joint = dict(zip(MODES, a[16:19]))
    for policy, label in enumerate(MODES):
        wins = sum(r["joint_on_time"] for r in first_pass if r["policy"] == policy)
        require(wins <= joint[label] <= wins + (passes-1)*6, "Inconsistent sustained joint count")
    require(a[21] >= sum(m["suspensions"] for r in first_pass for m in r["models"])
            and 0 < a[25] <= a[24]*a[26] and 0 < a[23] < HZ//4, "Missing scheduler witness")
    return dict(seconds=elapsed/1000, windows=a[4], checked_outputs=a[4]*2,
                adc=dict(samples=adc_count, low_counts=adc_low, high_counts=adc_high,
                         largest_gap_us=adc_gap/(HZ//1_000_000)),
                joint_on_time=joint, model_misses=a[19], uart_misses=a[20], suspensions=a[21],
                largest_inference_dispatch_wait_us=a[22]/(HZ//1_000_000),
                longest_tile_bracket_us=a[23]/(HZ//1_000_000),
                scheduler=dict(selector_calls=a[24], mean_selector_cycles=a[25]/a[24],
                               max_selector_cycles=a[26], idle_resident_us=a[27]/(HZ//1_000_000)),
                memory=dict(flash_binary_bytes=flash, static_ram_bytes=static_ram,
                            heap_reserved_bytes=heap_capacity, heap_current_bytes=heap_used,
                            heap_peak_allocated_bytes=heap_peak, peak_allocated_ram_bytes=static_ram+heap_peak+msp_capacity,
                            handler_stack=dict(reserved_bytes=msp_capacity, touched_bytes=msp_touched),
                            thread_stacks=stacks))


def verify_protection(raw, rows, passes=1):
    (magic, done, jobs, duplicate_rejected, early, full, late, status, address,
     arena, workspace, canary) = struct.unpack_from("<12I", raw)
    require((magic, done, status, arena, workspace, canary) ==
            (0x48505033, 0x444f4e45, 0x82, 8192, 4312, 0x41493353),
            "Protected or independent fault task did not complete")
    require(0x10000000 <= address < 0x10010000 and address % 8192 == workspace + 12,
            "Fault address differs from the private sentinel")
    resumed = sum(r["models"][0]["suspensions"] > 0 for r in rows)
    require(jobs == len(rows)*passes == early + full + late and early > 0 and full > 0
            and 0 < resumed <= duplicate_rejected <= resumed + (passes-1)*len(rows),
            "Incomplete protected early, complete or resumed path")
    require(len(raw) in (48, 64), "Unsupported protection witness")
    cost = {}
    if len(raw) == 64:
        count, total, maximum, minimum = struct.unpack_from("<4I", raw, 48)
        require(count == jobs and 0 < minimum <= total/count <= maximum,
                "Protected SVC bracket is inconsistent")
        cost["clock_svc_bracket"] = dict(samples=count, min_us=minimum/168,
                                        mean_us=total/count/168, max_us=maximum/168)
    return dict(protected_jobs=jobs, early_exits=early, full_outputs=full, late=late,
                invalid_buffer_rejections=jobs, denied_grants=jobs, wrong_owner_tokens=jobs,
                retired_token_rejections=jobs, repeated_resume_rejections=duplicate_rejected,
                contained_faults=1, private_arena_bytes=arena, activation_workspace_bytes=workspace, **cost)
