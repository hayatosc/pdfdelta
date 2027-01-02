#!/usr/bin/env python3
import argparse
import csv
import os
import pathlib
import resource
import subprocess
import sys
import tempfile

SINGLE_MODES = [
    ("obj", "flow-obj-dump", "pdfobj-dump"),
    ("glyph", "flow-glyph-dump", "pdfglyph-dump"),
    ("token", "flow-tsv-dump", "pdftokens-dump"),
]


def limit_memory():
    if hasattr(resource, "RLIMIT_AS"):
        cap = 6 * 1024 * 1024 * 1024
        resource.setrlimit(resource.RLIMIT_AS, (cap, cap))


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


def compare_single(rust, blood, pdf, timeout):
    rows = []
    for kind, rust_mode, blood_mode in SINGLE_MODES:
        rust_result = run([rust, rust_mode, str(pdf)], timeout)
        blood_result = run([blood, blood_mode, str(pdf)], timeout)
        rows.append((kind, rust_result, blood_result))
    return rows


def compare_pair(rust, blood, old_pdf, new_pdf, timeout, tmpdir):
    old_tsv = pathlib.Path(tmpdir) / "old.tsv"
    new_tsv = pathlib.Path(tmpdir) / "new.tsv"
    rust_old = run([rust, "flow-tsv-dump", str(old_pdf)], timeout)
    rust_new = run([rust, "flow-tsv-dump", str(new_pdf)], timeout)
    rust_extraction_failed = rust_old[0] != 0 or rust_new[0] != 0
    if rust_extraction_failed:
        rust_result = (rust_old[0] if rust_old[0] != 0 else rust_new[0], b"", b"")
    else:
        old_tsv.write_bytes(rust_old[1])
        new_tsv.write_bytes(rust_new[1])
        rust_result = run([rust, "flow-tsv-diff", str(old_tsv), str(new_tsv)], timeout)
    blood_result = run([blood, "pdfflow-diff", str(old_pdf), str(new_pdf)], timeout)
    if rust_extraction_failed:
        blood_result = (blood_result[0], blood_result[1], b"")
    rust_stderr = b"\n".join(
        line for line in rust_result[2].splitlines()
        if not line.startswith((b"parse_ns\t", b"diff_ns\t"))
    )
    if rust_stderr:
        rust_stderr += b"\n"
    return (rust_result[0], rust_result[1], rust_stderr), blood_result


def manifest_rows(path):
    with path.open(newline="") as handle:
        for row in csv.reader(handle, delimiter="\t"):
            if row and not row[0].startswith("#") and row[0] != "pair_id":
                yield row


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parents[1])
    parser.add_argument("--cache", type=pathlib.Path, default=None)
    parser.add_argument("--rust", default=None)
    parser.add_argument("--blood", default=None)
    parser.add_argument("--timeout", type=float, default=180.0)
    parser.add_argument("--pair", action="append", default=[])
    args = parser.parse_args()

    root = args.root.resolve()
    cache = (args.cache or root / "benchmark/realworld/cache").resolve()
    rust = args.rust or str(root / "target/debug/pdfbench")
    blood = args.blood or str(root / "blood/pdfdelta")
    wanted = set(args.pair)

    missing = []
    pairs = []
    for row in manifest_rows(root / "benchmark/realworld/manifest.tsv"):
        pair = row[0]
        if wanted and pair not in wanted:
            continue
        old_pdf = cache / f"{pair}-old.pdf"
        new_pdf = cache / f"{pair}-new.pdf"
        if old_pdf.exists() and new_pdf.exists():
            pairs.append((pair, old_pdf, new_pdf))
        else:
            missing.append(pair)
    if not pairs:
        print("no real-world pairs available", file=sys.stderr)
        return 2

    total_comparisons = 0
    mismatches = []
    with tempfile.TemporaryDirectory(prefix="pdfdelta-realworld-") as tmpdir:
        for pair, old_pdf, new_pdf in pairs:
            pair_bad = 0
            for side_name, pdf in (("old", old_pdf), ("new", new_pdf)):
                for kind, rust_result, blood_result in compare_single(rust, blood, pdf, args.timeout):
                    total_comparisons += 1
                    if rust_result != blood_result:
                        pair_bad += 1
                        mismatches.append((pair, side_name, kind, rust_result[0], blood_result[0], len(rust_result[1]), len(blood_result[1])))
            rust_result, blood_result = compare_pair(rust, blood, old_pdf, new_pdf, args.timeout, tmpdir)
            total_comparisons += 1
            if rust_result != blood_result:
                pair_bad += 1
                mismatches.append((pair, "pair", "flow", rust_result[0], blood_result[0], len(rust_result[1]), len(blood_result[1])))
            print(f"{pair}: {'ok' if pair_bad == 0 else 'mismatch'}", flush=True)

    print(
        f"TOTAL pairs={len(pairs)} missing={len(missing)} comparisons={total_comparisons} "
        f"mismatches={len(mismatches)}"
    )
    if missing:
        print("missing pairs: " + ",".join(missing))
    for row in mismatches[:40]:
        print("MISMATCH", row)
    return 1 if mismatches else 0


if __name__ == "__main__":
    sys.exit(main())
