#!/usr/bin/env python3
import argparse
import hashlib
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent

@dataclass(frozen=True)
class Mutation:
    name: str
    file: str
    old: str
    new: str
    test_filter: str
    occurrence: int = 1

MUTATIONS = [
    Mutation(
        "xref-unknown-entry-consumes-fields",
        "pdf/obj.blood",
        """            } else {
                xref.invalid_entry_type = true
            }""",
        """            } else {
                let _ignored_container = read_be32(content, mut pos, w1) ?? 0
                let _ignored_index = read_be32(content, mut pos, w2) ?? 0
                xref.invalid_entry_type = true
            }""",
        "xref stream unknown entry types",
    ),
    Mutation(
        "script-popcount-zero",
        "diff/verify.blood",
        "            n += 1",
        "            n += 0",
        "formal verification proves replay coverage invariant",
    ),
    Mutation(
        "normalization-zero-width-open-end",
        "extract/normalize.blood",
        "event.canonical_range.start <= start && start <= event.canonical_range.end",
        "event.canonical_range.start <= start && start < event.canonical_range.end",
        "verify normalization masks match brute force",
        2,
    ),
    Mutation(
        "hypot-correction-sign",
        "extract/hypot.blood",
        "    h - correction / (2.0 * h)",
        "    h + correction / (2.0 * h)",
        "oracle hypot matches correction rounding",
    ),
    Mutation(
        "decimal-tie-parity-inverted",
        "pdf/fmt.blood",
        "    (m / divisor) % 2 == 1",
        "    (m / divisor) % 2 == 0",
        "rust display compatibility",
    ),
    Mutation(
        "token-font-size-equality-inverted",
        "extract/tokens.blood",
        "            } else if (size_bits ?? 0) != list[i].first {",
        "            } else if (size_bits ?? 0) == list[i].first {",
        "formatting evidence",
    ),
    Mutation(
        "token-normalization-and",
        "extract/tokens.blood",
        "normalization = normalization | (if next_event.index < block.normalization.len()",
        "normalization = normalization & (if next_event.index < block.normalization.len()",
        "formatting evidence",
    ),
    Mutation(
        "fallback-token-certain",
        "extract/tokens.blood",
        """            uncertain: true,
            line_break_after: false,
            page_break_after: false,""",
        """            uncertain: false,
            line_break_after: false,
            page_break_after: false,""",
        "stream fallback emits",
    ),
    Mutation(
        "font-size-threshold-inverted",
        "diff/assess.blood",
        "std.f64.abs(old_size - new_size) / scale > FONT_SIZE_RELATIVE_TOLERANCE",
        "std.f64.abs(old_size - new_size) / scale < FONT_SIZE_RELATIVE_TOLERANCE",
        "formatting font size change",
    ),
]


def run_mutation(mut: Mutation, full: bool, timeout: int) -> tuple[bool, str]:
    path = ROOT / mut.file
    original = path.read_bytes()
    text = original.decode()
    if mut.old not in text:
        return False, "pattern-missing"
    parts = text.split(mut.old)
    if len(parts) <= mut.occurrence:
        return False, "pattern-missing"
    mutated = mut.old.join(parts[:mut.occurrence]) + mut.new + mut.old.join(parts[mut.occurrence:])
    command = ["mise", "exec", "--", "blood", "test"]
    if not full:
        command += ["-k", mut.test_filter]
    try:
        path.write_text(mutated)
        try:
            result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
        except subprocess.TimeoutExpired:
            return True, "timeout"
        if result.returncode != 0:
            return True, f"killed rc={result.returncode}"
        return False, "survived"
    finally:
        path.write_bytes(original)
        if hashlib.sha256(path.read_bytes()).digest() != hashlib.sha256(original).digest():
            raise RuntimeError(f"failed to restore {path}")


def main() -> int:
    parser = argparse.ArgumentParser(description="run targeted Blood source mutations against the test suite")
    parser.add_argument("--full", action="store_true", help="run the full test suite for every mutant")
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--mutation", action="append", choices=[m.name for m in MUTATIONS], default=[])
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()
    selected = [m for m in MUTATIONS if not args.mutation or m.name in args.mutation]
    if args.list:
        for mutation in selected:
            print(f"{mutation.name}\t{mutation.file}\t{mutation.test_filter}")
        return 0
    killed = 0
    survivors = []
    for mutation in selected:
        is_killed, detail = run_mutation(mutation, args.full, args.timeout)
        killed += int(is_killed)
        status = "killed" if is_killed else "SURVIVED"
        print(f"{status}: {mutation.name} ({detail})")
        if not is_killed:
            survivors.append(mutation.name)
    total = len(selected)
    print(f"source mutation score: {killed}/{total} killed")
    if survivors:
        print("survivors: " + ", ".join(survivors), file=sys.stderr)
        return 1
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
