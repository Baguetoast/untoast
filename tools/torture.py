#!/usr/bin/env python3
"""Damages copies of a real world at random, repairs then slims them with untoast,
and checks the result with a reader that shares no code with it.

    cargo build --release
    python3 tools/torture.py path/to/a/healthy/world --runs 200

A run fails when untoast crashes, when a chunk that nobody touched is lost or
changed, when any other one is without a word, when a file is not a valid region
file any more, or when a slim removes a chunk where somebody went. One run in
three has the healthy world as a backup: then nothing may be lost. Needs Python
3.9, and a world without LZ4 or .mcc.
"""

import argparse
import concurrent.futures
import gzip
import json
import os
import random
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SECTOR = 4096
KINDS = ["flip", "zero", "address", "cut", "noise", "times", "swap", "header", "double"]
# What untoast says of a chunk that will not be what it was.
CHANGED = {"lost", "partial", "earlier", "backup", "rebuilt"}


def check_nbt(data):
    """Walks a whole NBT tree. Raises when anything is off."""
    at = 0

    def take(n):
        nonlocal at
        if n < 0 or at + n > len(data):
            raise ValueError("NBT too short")
        at += n
        return data[at - n : at]

    def number(kind):
        return struct.unpack(kind, take(struct.calcsize(kind)))[0]

    def value(tag):
        if tag in (1, 2, 3, 4, 5, 6):
            take({1: 1, 2: 2, 3: 4, 4: 8, 5: 4, 6: 8}[tag])
        elif tag in (7, 11, 12):
            take(number(">i") * {7: 1, 11: 4, 12: 8}[tag])
        elif tag == 8:
            take(number(">H"))
        elif tag == 9:
            inner = take(1)[0]
            for _ in range(max(number(">i"), 0)):
                value(inner)
        elif tag == 10:
            while inner := take(1)[0]:
                take(number(">H"))
                value(inner)
        else:
            raise ValueError(f"NBT tag {tag}")

    if take(1)[0] != 10:
        raise ValueError("not NBT")
    take(number(">H"))
    value(10)
    if at != len(data):
        raise ValueError("something after the NBT")


def address(data, index):
    word = struct.unpack(">I", data[index * 4 : index * 4 + 4])[0]
    return word >> 8, word & 255


def stored(data, index):
    """The bytes of a chunk, with the length and the compression before them."""
    start = address(data, index)[0] * SECTOR
    length = int.from_bytes(data[start : start + 4], "big")
    return data[start : start + 4 + length]


def read(path):
    """Every chunk of a region file. Raises when it breaks a rule of the format."""
    data = path.read_bytes()
    chunks, used = {}, {}
    if not data:
        return chunks
    assert len(data) >= 2 * SECTOR, "no header"
    for index in range(1024):
        sector, count = address(data, index)
        if not sector and not count:
            continue
        assert sector >= 2 and count, f"chunk {index} at sector {sector}"
        for used_by in range(sector, sector + count):
            assert used_by not in used, f"chunks {index} and {used[used_by]} overlap"
            used[used_by] = index
        raw = stored(data, index)
        assert 5 < len(raw) <= count * SECTOR, f"chunk {index} is cut"
        assert len(raw) == 4 + struct.unpack(">I", raw[:4])[0], f"chunk {index} is cut"
        unpack = {1: gzip.decompress, 2: zlib.decompress, 3: bytes}[raw[4]]
        chunks[index] = unpack(raw[5:])
    return chunks


def region_files(world):
    return sorted(path for path in world.rglob("*.mca") if path.stat().st_size)


def damage(data, kind, rng):
    data = bytearray(data)
    sectors = len(data) // SECTOR
    for _ in range(rng.randint(1, 6)):
        sector = rng.randrange(2, sectors)
        slots = [rng.randrange(1024) * 4 for _ in range(2)]
        if kind == "flip":
            data[rng.randrange(2 * SECTOR, len(data))] ^= 1 << rng.randrange(8)
        elif kind == "zero":
            end = min(sector + rng.randint(1, 3), sectors) * SECTOR
            data[sector * SECTOR : end] = bytes(end - sector * SECTOR)
        elif kind == "noise":
            data[sector * SECTOR : (sector + 1) * SECTOR] = rng.randbytes(SECTOR)
        elif kind == "address":
            data[slots[0] : slots[0] + 4] = rng.randbytes(4)
        elif kind == "times":
            data[SECTOR : 2 * SECTOR] = rng.randbytes(SECTOR)
        elif kind == "swap":
            a, b = (slice(slot, slot + 4) for slot in slots)
            data[a], data[b] = data[b], data[a]
        elif kind == "double":
            # An address written over another one, often with the chunk that was there.
            some = [slot for slot in range(0, SECTOR, 4) if any(data[slot : slot + 4])]
            to, by = rng.choice(some), rng.choice(some)
            start, count = address(data, to // 4)
            data[to : to + 4] = data[by : by + 4]
            if rng.random() < 0.5:
                data[start * SECTOR : (start + count) * SECTOR] = bytes(count * SECTOR)
    if kind == "cut":
        data = data[: rng.randrange(5000, len(data))]
    elif kind == "header":
        blank = SECTOR * rng.randint(1, 2)
        data[:blank] = bytes(blank)
    return bytes(data)


def slots(chunks):
    """Where chunks are in their region file: index -> what goes with it."""
    return {chunk["x"] % 32 + chunk["z"] % 32 * 32: told for chunk, told in chunks}


def visited(content):
    at = content.find(b"InhabitedTime")
    return at >= 0 and any(content[at + 13 : at + 21])


def untoast(program, *args):
    return subprocess.run([program, *map(str, args)], capture_output=True, text=True)


def run(program, healthy, seed):
    rng = random.Random(seed)
    folder = Path(tempfile.mkdtemp(prefix="untoast-torture-"))
    world = folder / "world"
    shutil.copytree(healthy, world)
    originals = {path.relative_to(world): path.read_bytes() for path in region_files(world)}
    before = {name: read(world / name) for name in originals}
    kinds = {}
    for name in rng.sample(sorted(originals), min(len(originals), rng.randint(1, 4))):
        kinds[name] = rng.choice(KINDS)
        (world / name).write_bytes(damage(originals[name], kinds[name], rng))

    # Chunks whose place and bytes nobody touched.
    intact = {}
    for name, data in originals.items():
        now = (world / name).read_bytes().ljust(2 * SECTOR, b"\0")
        intact[name] = {
            index
            for index in before[name]
            if address(now, index) == address(data, index) and stored(now, index) == stored(data, index)
        }

    failures = []
    count = {"same": 0, "changed": 0, "lost": 0}
    backup = ["--backup", healthy] if rng.random() < 1 / 3 else []
    broken = {name: (world / name).read_bytes().ljust(2 * SECTOR, b"\0") for name in originals}
    repair = untoast(program, "repair", world, "--apply", "--json", *backup)
    if repair.returncode not in (0, 1):
        return seed, [f"exit code {repair.returncode}: {repair.stderr[-500:]}"], count, kinds
    regions = {region["path"]: region for region in json.loads(repair.stdout)[0]["regions"]}
    left_alone = {path for path, region in regions.items() if region["stays"]}
    if (repair.returncode == 1) != bool(left_alone):
        failures.append(f"exit code {repair.returncode}, but {left_alone or 'nothing'} is left")
    check = untoast(program, "check", world, "--json")
    for region in json.loads(check.stdout)[0]["regions"]:
        if (region["problems"] or region["fault"]) and region["path"] not in left_alone:
            failures.append(f"{region['path']} is still damaged")

    repaired = {}
    for name, chunks in before.items():
        path = world / name
        region = regions[name.as_posix()]
        told = slots(((problem["chunk"], problem["remedy"]) for problem in region["problems"]))
        told.update(slots(((chunk, "unlisted") for chunk in region["unlisted"])))
        try:
            after = read(path) if path.exists() else {}
        except Exception as error:
            if name.as_posix() not in left_alone:
                failures.append(f"{name}: {error!r}")
            continue
        repaired[name] = after
        for index, content in chunks.items():
            if after.get(index) == content:
                count["same"] += 1
                continue
            count["changed" if index in after else "lost"] += 1
            if index in intact[name]:
                failures.append(f"{name}: chunk {index} was fine, and is not any more")
            # Without an address nor anything to read, there is nothing to tell.
            nowhere = address(broken[name], index) == (0, 0) and index not in told
            honest = told.get(index) in CHANGED or index not in after and told.get(index) == "unlisted"
            # The game makes these files again, so one word is enough for all of it.
            honest |= region["kind"] == "poi" and bool(region["fault"])
            if name.as_posix() not in left_alone and not honest and not nowhere:
                failures.append(f"{name}: chunk {index} is not what it was, but was told {told.get(index)}")
            if backup and index not in after and told.get(index) == "lost":
                failures.append(f"{name}: chunk {index} is lost, but the backup had it")
            if index in after:
                try:
                    check_nbt(after[index])
                except ValueError as error:
                    failures.append(f"{name}: chunk {index}: {error}")
        failures += [f"{name}: chunk {index} came from nowhere" for index in after.keys() - chunks.keys()]

    # A slim only removes, and never where somebody went.
    slim = untoast(program, "slim", world, "--apply", "--no-undo")
    if slim.returncode not in (0, 1):
        failures.append(f"slim: exit code {slim.returncode}: {slim.stderr[-500:]}")
    for name, chunks in repaired.items():
        path = world / name
        try:
            after = read(path) if path.exists() else {}
        except Exception as error:
            if name.as_posix() not in left_alone:
                failures.append(f"{name}, slimmed: {error!r}")
            continue
        for index, content in chunks.items():
            if index in after and after[index] != content:
                failures.append(f"{name}: a slim changed chunk {index}")
            if index not in after and path.parent.name == "region" and visited(content):
                failures.append(f"{name}: a slim removed chunk {index}, where somebody went")
    if not failures:
        shutil.rmtree(folder)
    else:
        failures.append(f"see {folder}")
    return seed, failures, count, kinds


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("world", type=Path, help="a healthy world; only copies of it are damaged")
    parser.add_argument("--runs", type=int, default=100)
    parser.add_argument("--first-seed", type=int, default=0)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--program", default=ROOT / "target/release/untoast")
    args = parser.parse_args()

    total = {"same": 0, "changed": 0, "lost": 0}
    by_kind = dict.fromkeys(KINDS, 0)
    failed = 0
    seeds = range(args.first_seed, args.first_seed + args.runs)
    with concurrent.futures.ProcessPoolExecutor(args.jobs) as pool:
        for seed, failures, count, kinds in pool.map(
            run, [args.program] * len(seeds), [args.world] * len(seeds), seeds
        ):
            for key, value in count.items():
                total[key] += value
            for kind in kinds.values():
                by_kind[kind] += 1
            if failures:
                failed += 1
                print(f"seed {seed}: " + "\n  ".join(failures[:8]), {str(k): v for k, v in kinds.items()})
    print(f"{args.runs} runs, {failed} failed. Files damaged: {by_kind}")
    print("Chunks: {same} identical, {changed} saved in part or older, {lost} lost".format(**total))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
