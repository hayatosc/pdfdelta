#!/usr/bin/env python3
import gzip
import os
import re
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUST = ROOT / "target" / "debug" / "pdfdelta"
BLOOD = Path(os.environ.get("PDFDELTA_BLOOD", ROOT / "blood" / "pdfdelta"))


def write_pdf(path: Path, lines):
    objects = []
    parts = []
    y = 720
    for text, size, x in lines:
        escaped = text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
        parts.append(f"BT /F1 {size} Tf {x} {y} Td ({escaped}) Tj ET")
        y -= 20
    content = "\n".join(parts).encode()
    objects.extend([
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Length " + str(len(content)).encode() + b" >>\nstream\n" + content + b"\nendstream",
    ])
    out = bytearray(b"%PDF-1.7\n")
    offsets = {}
    for number, body in enumerate(objects, 1):
        offsets[number] = len(out)
        out += f"{number} 0 obj\n".encode() + body + b"\nendobj\n"
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n".encode() + b"0000000000 65535 f \n"
    for number in range(1, len(objects) + 1):
        out += f"{offsets[number]:010d} 00000 n \n".encode()
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    path.write_bytes(out)


def normalize_trace(payload: bytes) -> bytes:
    return re.sub(rb'"duration_us": [0-9]+', b'"duration_us": 0', payload)


def run(binary, args):
    result = subprocess.run([str(binary), *map(str, args)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return result.returncode, result.stdout, result.stderr


def compare_case(work: Path, name: str, old_lines, new_lines, shift_new=False):
    old = work / f"{name}-old.pdf"
    new = work / f"{name}-new.pdf"
    write_pdf(old, old_lines)
    write_pdf(new, new_lines)
    if shift_new:
        new.write_bytes(new.read_bytes().replace(b"72 720 Td", b"72 700 Td"))

    rust_human = run(RUST, ["flow", old, new])
    blood_human = run(BLOOD, ["flow", old, new])
    if rust_human != blood_human:
        raise AssertionError(f"{name}: human output differs")

    rust_color = run(RUST, ["flow", "--color", "always", old, new])
    blood_color = run(BLOOD, ["flow", "--color", "always", old, new])
    if rust_color != blood_color:
        raise AssertionError(f"{name}: colored human output differs")

    rust_auto_color = run(RUST, ["flow", "--color", "auto", old, new])
    blood_auto_color = run(BLOOD, ["flow", "--color", "auto", old, new])
    if rust_auto_color != blood_auto_color:
        raise AssertionError(f"{name}: auto-color human output differs")

    rust_json = work / f"{name}-rust.json"
    blood_json = work / f"{name}-blood.json"
    rust_report = run(RUST, ["flow", "--json", rust_json, old, new, "--quiet"])
    blood_report = run(BLOOD, ["flow", "--json", blood_json, old, new, "--quiet"])
    if rust_report != blood_report:
        raise AssertionError(f"{name}: command result differs")
    if rust_json.read_bytes() != blood_json.read_bytes():
        raise AssertionError(f"{name}: compact JSON differs")

    rust_full = work / f"{name}-rust-full.json"
    blood_full = work / f"{name}-blood-full.json"
    rust_full_report = run(RUST, ["flow", "--json", rust_full, "--full-json", old, new, "--quiet"])
    blood_full_report = run(BLOOD, ["flow", "--json", blood_full, "--full-json", old, new, "--quiet"])
    if rust_full_report != blood_full_report:
        raise AssertionError(f"{name}: full command result differs")
    if rust_full.read_bytes() != blood_full.read_bytes():
        raise AssertionError(f"{name}: full JSON differs")

    rust_full_gz = work / f"{name}-rust-full.json.gz"
    blood_full_gz = work / f"{name}-blood-full.json.gz"
    rust_full_gz_report = run(RUST, ["flow", "--json", rust_full_gz, "--full-json", old, new, "--quiet"])
    blood_full_gz_report = run(BLOOD, ["flow", "--json", blood_full_gz, "--full-json", old, new, "--quiet"])
    if rust_full_gz_report != blood_full_gz_report:
        raise AssertionError(f"{name}: gzip full command result differs")
    if gzip.decompress(rust_full_gz.read_bytes()) != gzip.decompress(blood_full_gz.read_bytes()):
        raise AssertionError(f"{name}: gzip full JSON payload differs")

    rust_gz = work / f"{name}-rust.json.gz"
    blood_gz = work / f"{name}-blood.json.gz"
    rust_gz_report = run(RUST, ["flow", "--json", rust_gz, old, new, "--quiet"])
    blood_gz_report = run(BLOOD, ["flow", "--json", blood_gz, old, new, "--quiet"])
    if rust_gz_report != blood_gz_report:
        raise AssertionError(f"{name}: gzip command result differs")
    if gzip.decompress(rust_gz.read_bytes()) != gzip.decompress(blood_gz.read_bytes()):
        raise AssertionError(f"{name}: gzip JSON payload differs")

    rust_flow = work / f"{name}-rust.flow.json"
    blood_flow = work / f"{name}-blood.flow.json"
    rust_flow_report = run(RUST, ["flow", "--flow-json", rust_flow, "--geometry", "--tokens", old, new, "--quiet"])
    blood_flow_report = run(BLOOD, ["flow", "--flow-json", blood_flow, "--geometry", "--tokens", old, new, "--quiet"])
    if rust_flow_report != blood_flow_report:
        raise AssertionError(f"{name}: flow command result differs")
    if rust_flow.read_bytes() != blood_flow.read_bytes():
        raise AssertionError(f"{name}: flow JSON differs")
    for side in ("old", "new"):
        rust_sidecar = work / f"{name}-rust.flow.json.{side}-tokens.jsonl"
        blood_sidecar = work / f"{name}-blood.flow.json.{side}-tokens.jsonl"
        if rust_sidecar.read_bytes() != blood_sidecar.read_bytes():
            raise AssertionError(f"{name}: {side} token sidecar differs")

    rust_trace = work / f"{name}-rust.trace.json"
    blood_trace = work / f"{name}-blood.trace.json"
    rust_trace_report = run(RUST, ["flow", "--trace-json", rust_trace, old, new, "--quiet"])
    blood_trace_report = run(BLOOD, ["flow", "--trace-json", blood_trace, old, new, "--quiet"])
    if rust_trace_report != blood_trace_report:
        raise AssertionError(f"{name}: trace command result differs")
    if normalize_trace(rust_trace.read_bytes()) != normalize_trace(blood_trace.read_bytes()):
        raise AssertionError(f"{name}: trace JSON differs")

    rust_trace_gz = work / f"{name}-rust.trace.json.gz"
    blood_trace_gz = work / f"{name}-blood.trace.json.gz"
    rust_trace_gz_report = run(RUST, ["flow", "--trace-json", rust_trace_gz, old, new, "--quiet"])
    blood_trace_gz_report = run(BLOOD, ["flow", "--trace-json", blood_trace_gz, old, new, "--quiet"])
    if rust_trace_gz_report != blood_trace_gz_report:
        raise AssertionError(f"{name}: gzip trace command result differs")
    if normalize_trace(gzip.decompress(rust_trace_gz.read_bytes())) != normalize_trace(gzip.decompress(blood_trace_gz.read_bytes())):
        raise AssertionError(f"{name}: gzip trace JSON payload differs")

    rust_flow_gz = work / f"{name}-rust.flow.json.gz"
    blood_flow_gz = work / f"{name}-blood.flow.json.gz"
    rust_flow_gz_report = run(RUST, ["flow", "--flow-json", rust_flow_gz, "--tokens", old, new, "--quiet"])
    blood_flow_gz_report = run(BLOOD, ["flow", "--flow-json", blood_flow_gz, "--tokens", old, new, "--quiet"])
    if rust_flow_gz_report != blood_flow_gz_report:
        raise AssertionError(f"{name}: gzip flow command result differs")
    if gzip.decompress(rust_flow_gz.read_bytes()) != gzip.decompress(blood_flow_gz.read_bytes()):
        raise AssertionError(f"{name}: gzip flow JSON payload differs")
    for side in ("old", "new"):
        rust_sidecar = work / f"{name}-rust.flow.json.{side}-tokens.jsonl.gz"
        blood_sidecar = work / f"{name}-blood.flow.json.{side}-tokens.jsonl.gz"
        if gzip.decompress(rust_sidecar.read_bytes()) != gzip.decompress(blood_sidecar.read_bytes()):
            raise AssertionError(f"{name}: gzip {side} token sidecar payload differs")
    print(f"{name}: ok")


def main():
    with tempfile.TemporaryDirectory(prefix="pdfdelta-flow-report-") as temporary:
        work = Path(temporary)
        compare_case(work, "insertion", [("hello world", 12, 72)], [("hello brave world", 12, 72)])
        compare_case(work, "deletion", [("alpha beta gamma", 12, 72)], [("alpha gamma", 12, 72)])
        compare_case(work, "replacement", [("alpha beta gamma", 12, 72)], [("alpha delta gamma", 12, 72)])
        compare_case(
            work,
            "move",
            [("one two", 12, 72), ("three four", 12, 72), ("five six", 12, 72)],
            [("three four", 12, 72), ("one two", 12, 72), ("five six", 12, 72)],
        )
        compare_case(work, "font-size", [("hello world", 12, 72)], [("hello world", 14, 72)])
        compare_case(work, "position", [("hello world", 12, 72)], [("hello world", 12, 72)], shift_new=True)


if __name__ == "__main__":
    main()
