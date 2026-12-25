#!/usr/bin/env python3
"""Summarize a folded-stack CPU profile (see docs/cpu-profiling.md).

usage: folded_top.py FILE [--thread SUBSTR] [--under SUBSTR] [--top N]

Prints the hottest self (innermost) frames and the hottest inclusive frames. --thread keeps
only samples whose thread name contains SUBSTR; --under keeps only samples with a frame whose
name contains SUBSTR, and counts inclusive time below the first such frame.
"""
import argparse, collections, re

ap = argparse.ArgumentParser()
ap.add_argument("file")
ap.add_argument("--thread", default="")
ap.add_argument("--under", default="")
ap.add_argument("--top", type=int, default=25)
a = ap.parse_args()

def short(f):
    f = re.sub(r"::h[0-9a-f]{16}$", "", f)
    f = re.sub(r"\{\{closure\}\}", "{c}", f)
    return f if len(f) < 110 else f[:107] + "..."

selfc, incc, total = collections.Counter(), collections.Counter(), 0
for line in open(a.file, errors="replace"):
    stack, _, n = line.rstrip("\n").rpartition(" ")
    n = int(n)
    parts = stack.split(";")
    thread, frames = parts[0], parts[1:]
    if a.thread and a.thread not in thread:
        continue
    if a.under:
        idx = next((i for i, f in enumerate(frames) if a.under in f), None)
        if idx is None:
            continue
        frames = frames[idx:]
    if not frames:
        continue
    total += n
    selfc[short(frames[-1])] += n
    for f in {short(f) for f in frames}:
        incc[f] += n
print(f"samples: {total} (499 per CPU-second)")
print("\n== self ==")
for f, n in selfc.most_common(a.top):
    print(f"{100*n/total:5.1f}%  {f}")
print("\n== inclusive ==")
for f, n in incc.most_common(a.top):
    print(f"{100*n/total:5.1f}%  {f}")
