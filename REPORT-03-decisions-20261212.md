# Report 03: the 12-14 decisions (p0–p8)

All nine decisions are resolved on `claude/audit-20261212`. Five changed
code, one kept the code and corrected a comment, and three confirmed the
current state. Per-item rows are in `AUDIT-20261212.md`, section "Decisions
of 2026-12-14".

## Outcomes

| Item | Result | Commit |
| --- | --- | --- |
| p4 encrypted PDFs bypass load limits | Fixed; the decrypted document is charged with the same object and object-stream budget. The regression test fails without the fix. | `9ef9d638` |
| p2 proof-engine JSON fields | Already absent from output; dead fixture lines removed; `CHANGELOG.md` added | `471a3824` |
| p7 moved-block detection | Each maximal diagonal run is extended once | `76c2ac60` |
| p6 runs-mode alignment | Anchors inside an already extended run are skipped | `10c947af` |
| p5 line assembly | Cross-axis bucket index with exact prefilter | `aefb97b1` |
| p8 move cost in selection | Measured, not adopted (quality worse); comment corrected | `1a575e0e` |
| p3 one text-only spelling | `pdfdelta flow` is the only spelling; `--native-text-only` removed | `4db91545` |
| p1 relations/presentation | Kept: used by `--channels`, the evidence pipeline, tests, and docs | — |
| p0 default channels | Kept `text,forms` (measured better) | — |

## Numbers

Every build, test, and benchmark below ran inside one 6 GB scope with
`CARGO_BUILD_JOBS=1`, one pair at a time. There were no OOMs and no
timeouts. Each panel ran once on a shared host, so wall times vary between
runs: one pair's diff phase took 3.2 s and 6.5 s on the same binary.

**Output identity.** Every performance change was checked against the 64
cached real-world pairs (`flow --json`, decompressed SHA-256). All 64
reports are byte-identical, with exits 63 × 1 and 1 × 3. Panel totals:
baseline 348.2 s, after p6+p7 318.6 s, after p5 287.1 s.

**Synthetic worst cases** (same process, before → after, identical output
hash):

| Case | Before | After |
| --- | --- | --- |
| p6: identical 24k unique-token documents | 2,148 ms | 15 ms |
| p6: same with one edit | 972 ms | 16 ms |
| p7: 8 × 1,500-token block rotation | 147 ms | 10 ms |
| p5: 20k separate-line glyphs on a page | 5,068 ms | 38 ms |
| p5: 30k jittered, mixed-size, rotated glyphs | 2,381 ms | 469 ms |
| p5: dense 24k-glyph page (row / column order) | 60 / 89 ms | 23 / 21 ms |

The first p5 version made the jittered case slower (2,143 → 3,665 ms)
because every direction group was queried. Skipping incompatible directions
fixed it before the commit.

**p8** (`flow_eval.py`, 28 pairs, 12 reviewed quote files): quote hits
55/63 → 55/63; changed non-move tokens 900,815 → 902,920; cancellable
197,761 → 198,831; changes 82,363 → 84,967. Eight pairs got worse and none
improved.

**p0** (default command, 12 reviewed pairs plus their 12 self-comparisons):

| Channels | Changed: exit 1 | Identical: exit 0 | Identical: other exits | Time (changed + identical) |
| --- | --- | --- | --- | --- |
| `text,forms` | 12/12 | 9/12 | 3 × exit 3 | 29.1 + 25.6 s |
| `text,visual,forms,relations` | 12/12 | 0/12 | 8 × exit 3, 4 × exit 2 | 39.2 + 36.9 s |

**Gate.** On `4db91545`, fmt, clippy (`-D warnings`), the workspace tests,
the `--all-features` lib tests, the docs (`-D warnings`), and
`pdfdelta-bench verify` all pass. The Python suite passes 67/67.

## New finding

**N1.** With the relations channel, four PDFs compared with themselves exit
2 at the correspondence ownership limit
(`crates/pdfdelta-core/src/document/matching.rs:1165`). The channel is
opt-in, so the default command is not affected. Recorded in AUDIT; not
fixed.

## Not verified

- **Single-run timings.** Panel times come from one run each. The
  byte-identical outputs and the synthetic before/after cases are the
  evidence for p5–p7.
- **p3 compatibility.** Anything outside this repository that calls
  `--native-text-only`, or reads `flow --json` as `pdfdelta-flow/1`, now
  needs `pdfdelta flow` or `--flow-json`. `CHANGELOG.md` records this.
- **p0 scope.** p0 used the 12 pairs with reviewed quotes, not the 36-pair
  channel panel.
- **pymupdf.** `flow_eval.py` needs pymupdf, which is not in the repo venv;
  it ran through `uv run --with pymupdf --with ijson`.
