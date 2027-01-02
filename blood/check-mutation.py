#!/usr/bin/env python3
import argparse
import hashlib
import os
import pathlib
import random
import resource
import subprocess
import sys
from concurrent.futures import ProcessPoolExecutor, as_completed

MODES = [
    ("obj", "flow-obj-dump", "pdfobj-dump"),
    ("glyph", "flow-glyph-dump", "pdfglyph-dump"),
    ("token", "flow-tsv-dump", "pdftokens-dump"),
]
OPS = ["flip", "replace", "truncate", "insert", "delete", "duplicate", "digit"]


def limit_memory():
    if hasattr(resource, "RLIMIT_AS"):
        resource.setrlimit(resource.RLIMIT_AS, (1536 * 1024 * 1024, 1536 * 1024 * 1024))


def run(cmd, timeout):
    try:
        proc = subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            preexec_fn=limit_memory if os.name == "posix" else None,
        )
        return proc.returncode, proc.stdout, proc.stderr
    except subprocess.TimeoutExpired:
        return "timeout", b"", b""


def mutate(data, op, seed):
    rng = random.Random(seed)
    buf = bytearray(data)
    if len(buf) < 32:
        return bytes(buf)
    if op == "flip":
        pos = rng.randrange(16, len(buf))
        buf[pos] ^= 1 << rng.randrange(8)
    elif op == "replace":
        pos = rng.randrange(16, len(buf))
        buf[pos] = rng.randrange(256)
    elif op == "truncate":
        del buf[rng.randrange(16, len(buf)) :]
    elif op == "insert":
        pos = rng.randrange(16, len(buf))
        buf[pos:pos] = bytes([rng.randrange(256)])
    elif op == "delete":
        pos = rng.randrange(16, len(buf))
        del buf[pos : pos + 1 + rng.randrange(8)]
    elif op == "duplicate":
        pos = rng.randrange(16, len(buf) - 16)
        count = 1 + rng.randrange(32)
        buf[pos:pos] = buf[pos : pos + count]
    elif op == "digit":
        digits = [i for i, byte in enumerate(buf) if 48 <= byte <= 57]
        if digits:
            pos = rng.choice(digits)
            buf[pos] = 48 + rng.randrange(10)
    return bytes(buf)


def one(job):
    pdf_path, op, seed, rust, blood, timeout = job
    data = pathlib.Path(pdf_path).read_bytes()
    mutated = mutate(data, op, seed)
    tmp = pathlib.Path(f"/tmp/pdfdelta-mut-{os.getpid()}-{seed}.pdf")
    try:
        tmp.write_bytes(mutated)
        rows = []
        for kind, rust_mode, blood_mode in MODES:
            rust_result = run([rust, rust_mode, str(tmp)], timeout)
            blood_result = run([blood, blood_mode, str(tmp)], timeout)
            rows.append((kind, rust_result, blood_result))
        return job, rows
    finally:
        try:
            tmp.unlink()
        except FileNotFoundError:
            pass


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parents[1])
    parser.add_argument("--rust", default=None)
    parser.add_argument("--blood", default=None)
    parser.add_argument("--jobs", type=int, default=0)
    parser.add_argument("--workers", type=int, default=max(1, min(4, os.cpu_count() or 1)))
    parser.add_argument("--timeout", type=float, default=4.0)
    parser.add_argument("--pdf", action="append", default=[])
    parser.add_argument("--repetitions", type=int, default=20)
    args = parser.parse_args()

    root = args.root.resolve()
    rust = args.rust or str(root / "target/debug/pdfbench")
    blood = args.blood or str(root / "blood/pdfdelta")
    pdfs = [pathlib.Path(p).resolve() for p in args.pdf] if args.pdf else sorted((root / "fixtures").rglob("*.pdf"))
    jobs = []
    for pdf_index, pdf in enumerate(pdfs):
        for op_index, op in enumerate(OPS):
            for repetition in range(args.repetitions):
                jobs.append(
                    (
                        str(pdf),
                        op,
                        pdf_index * 100000 + op_index * 1000 + repetition,
                        rust,
                        blood,
                        args.timeout,
                    )
                )
    if args.jobs:
        jobs = jobs[: args.jobs]

    divergent = []
    done = 0
    with ProcessPoolExecutor(max_workers=args.workers) as executor:
        futures = [executor.submit(one, job) for job in jobs]
        for future in as_completed(futures):
            job, rows = future.result()
            done += 1
            for kind, rust_result, blood_result in rows:
                if rust_result != blood_result:
                    divergent.append(
                        (
                            job[0],
                            job[1],
                            job[2],
                            kind,
                            rust_result[0],
                            blood_result[0],
                            len(rust_result[1]),
                            len(blood_result[1]),
                            hashlib.sha256(rust_result[1]).hexdigest()[:12],
                            hashlib.sha256(blood_result[1]).hexdigest()[:12],
                            hashlib.sha256(rust_result[2]).hexdigest()[:12],
                            hashlib.sha256(blood_result[2]).hexdigest()[:12],
                        )
                    )
            if done % 200 == 0:
                print(f"progress {done}/{len(jobs)} divergent={len(divergent)}", flush=True)

    print(f"TOTAL mutations={len(jobs)} comparisons={len(jobs) * len(MODES)} divergent={len(divergent)}")
    for row in divergent[:30]:
        print("DIV", row)
    return 1 if divergent else 0


if __name__ == "__main__":
    sys.exit(main())
