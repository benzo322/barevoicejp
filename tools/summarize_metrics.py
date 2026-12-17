#!/usr/bin/env python3
"""BAREVOICEJP_METRICS_LOG の JSONL を集計する（開発・実テスト用）。

使い方:
    python tools/summarize_metrics.py metrics.jsonl
    python tools/summarize_metrics.py -            # 標準入力

出力:
    全体と (model, num_threads, highpass) ごとの件数・中央値・平均
"""

import json
import statistics
import sys

TIME_FIELDS = [
    ("vad_ms", "VAD"),
    ("preprocess_ms", "前処理"),
    ("asr_ms", "ASR"),
    ("format_ms", "整形"),
    ("ime_ms", "IME参照"),
    ("paste_ms", "貼付"),
    ("release_to_paste_ms", "離下→貼付"),
]


def percentile_median(values):
    return statistics.median(values) if values else 0.0


def summarize(events):
    count = len(events)
    print(f"events: {count}")
    if not count:
        return
    raw = [e.get("raw_samples", 0) / 16000.0 for e in events]
    processed = [e.get("processed_samples", 0) / 16000.0 for e in events]
    reductions = [e.get("reduction_ratio", 0.0) * 100.0 for e in events]
    print(
        f"audio: {statistics.mean(raw):.2f}s -> {statistics.mean(processed):.2f}s "
        f"({statistics.mean(reductions):.1f}% 削減)"
    )
    passed = sum(1 for e in events if e.get("gate_passed"))
    pasted = sum(1 for e in events if e.get("pasted"))
    fallbacks = sum(1 for e in events if e.get("clipboard_fallback"))
    retries = sum(e.get("clipboard_retries", 0) for e in events)
    print(f"gate_passed: {passed}/{count} / pasted: {pasted}/{count}")
    print(f"clipboard_retries: {retries} / fallback: {fallbacks}")

    for field, label in TIME_FIELDS:
        values = [e.get(field, 0.0) for e in events if field in e]
        print(
            f"{label:8s}: median={percentile_median(values):7.1f}ms "
            f"mean={statistics.mean(values) if values else 0.0:7.1f}ms"
        )

    ime_hits = sum(e.get("ime_hits", 0) for e in events)
    ime_misses = sum(e.get("ime_misses", 0) for e in events)
    ime_skipped = sum(e.get("ime_skipped", 0) for e in events)
    print(f"IME: hits={ime_hits} misses={ime_misses} skipped={ime_skipped}")

    groups = {}
    for event in events:
        key = (
            event.get("model", "?"),
            event.get("num_threads", "?"),
            "highpass=ON" if event.get("highpass") else "highpass=OFF",
        )
        groups.setdefault(key, []).append(event)
    if len(groups) > 1:
        print("\ngroup summary:")
        for key, values in sorted(groups.items()):
            asr = [e.get("asr_ms", 0.0) for e in values]
            total = [e.get("release_to_paste_ms", 0.0) for e in values]
            print(
                f"  {key[0]} threads={key[1]} {key[2]}: n={len(values)} "
                f"asr_median={percentile_median(asr):.1f}ms "
                f"total_median={percentile_median(total):.1f}ms"
            )


def main():
    if len(sys.argv) > 1 and sys.argv[1] != "-":
        stream = open(sys.argv[1], encoding="utf-8")
    else:
        stream = sys.stdin
    events = []
    skipped = 0
    for line in stream:
        line = line.strip()
        if not line:
            continue
        try:
            events.append(json.loads(line))
        except json.JSONDecodeError:
            skipped += 1
    summarize(events)
    if skipped:
        print(f"skipped malformed lines: {skipped}")


if __name__ == "__main__":
    main()
