"""Verify the temperature sampling, execution and RAM witnesses."""

import struct

from coordination_capture import events
from phase2_unified_audit import HZ, MODES
from stm32f4 import require

ROLE_NAMES = ("supervisor", "image_a", "image_b", "uart_low", "uart_high", "adc", "unused", "idle")


def verify_resources(raw, trace, first_pass, flash):
    a = struct.unpack("<48I", raw)
    require(a[:5] == (0x4850524d, 0x444f4e45, HZ, 20, 360), "Sustained mix did not complete")
    (elapsed, adc_count, adc_low, adc_high, adc_gap, static_ram, heap_used, heap_peak, heap_capacity,
     msp_capacity, msp_touched) = a[5:16]
    require(elapsed >= 45_000 and abs(adc_count - elapsed//20) <= 3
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
        require(wins <= joint[label] <= wins + 19*6, "Inconsistent sustained joint count")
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
