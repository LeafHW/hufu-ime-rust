"""Resolve logged key owners against the same private diagnostic PE image."""
import collections
import pathlib
import re
import subprocess
import sys

image, log = sys.argv[1:]
header = subprocess.check_output(["objdump", "-p", image], encoding="utf-8")
preferred = int(re.search(r"^ImageBase\s+([0-9a-fA-F]+)$", header, re.M)[1], 16)
symbols = collections.defaultdict(list)
listing = subprocess.check_output(["nm", "-n", "--defined-only", "--demangle=rust", image], encoding="utf-8")
for line in listing.splitlines():
    item = re.fullmatch(r"([0-9A-Fa-f]+)\s+[bBdDrR]\s+(.+)", line)
    if item:
        symbols[int(item[1], 16)].append(item[2])

counts = collections.Counter()
owners = collections.defaultdict(set)
base = None
for line in pathlib.Path(log).read_text().splitlines():
    if line.startswith("fixture_base="):
        base = int(line.split("=", 1)[1], 16)
    item = re.fullmatch(r"lazykey ([AF]) index=([0-9a-f]+) owner=([0-9a-f]+)", line)
    if item:
        if base is None:
            raise ValueError("key event without a module base")
        rva = int(item[3], 16) - base
        counts[(rva, item[1])] += 1
        owners[rva].add(int(item[2], 16))
if not owners:
    raise ValueError("no traced keys")
for rva in sorted(owners):
    names = " | ".join(symbols.get(rva + preferred, [])) or "(no exact data symbol)"
    print(f"rva={rva:#x} alloc={counts[rva,'A']} free={counts[rva,'F']} distinct_indices={len(owners[rva])} {names}")
