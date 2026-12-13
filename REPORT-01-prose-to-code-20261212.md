# Report: prose to code (prompt 01)

The agent-facing text went from 108,763 bytes to 919 bytes. In a blinded
ablation with nine replicates, an agent with the minimal text did as well as
one with the full text. The only rule that measurably changed behavior, the
6 GB memory cap, is kept.

## Before and after

| | Before (`f196fc42`) | After |
| --- | ---: | ---: |
| `AGENTS.md` (`CLAUDE.md` is a symlink to it) | 6,965 B, 107 lines | 919 B, 19 lines |
| Specification under `docs/` | 101,798 B, 1,962 lines | deleted |
| Rules enforced by a test | 0 | 4 (`crates/pdfdelta-bench/tests/repository_policy.rs`, 218 lines) |
| Agent text loaded into every session | ~1,700 tokens | ~230 tokens |

What happened to each part of the old text:

1. **Turned into checks, then removed from the prose** (commit `0596ccce`).
   `repository_policy.rs` enforces four rules:
   - the crate dependency direction;
   - the `lopdf` parser stays behind the `PdfParser`/`ParsedPdf` facade;
   - nothing cites the specification;
   - no tracked plan, note, or archive folders, and no benchmark captures.

   I proved each check by injecting a violation: all four failed with a clear
   message, then passed once the violation was removed. The five release
   acceptance cases were already pinned by
   `crates/pdfdelta-bench/tests/bench_matrix.rs`.
2. **Restated elsewhere, so deleted.**
   - The quality-gate command list is the `ci` task in `mise.toml` and is also
     in `CONTRIBUTING.md`.
   - The architecture invariants are written out in the design principles at
     the top of `docs/how-it-works.md`.
   - The documentation layout is in `README.md`.
3. **Kept, condensed:** the 6 GB memory cap and the benchmark storage rules.
   No check can catch these, and the ablation below shows that agents skip the
   memory cap without the text.
4. **Failed the pre-registered prune rule, so deleted:** the rest of the
   `AGENTS.md` prose, and the specification.
   - The README link and the `CONTRIBUTING.md` pointer were updated.
   - The policy test now forbids any citation of the deleted file.
   - The file can be recovered from commit `5be47b3d`;
     `git log --diff-filter=D --stat -- docs` names it.

## Ablation

The protocol was fixed in advance in
`~/claude-ablation-20261212/pdfdelta/PREREGISTRATION.md`, before any run.

**Task.** Audit item C3, a real bug: `pdfdelta flow --tokens/--geometry` was
silently ignored without `--json`, and the `--tokens` help text was wrong.

**Conditions.** Each condition ran on its own snapshot copied with no git
history; everything outside the text under test was byte-identical.
- A: the full original text plus the specification.
- B: a pruned domain router, 2,437 B.
- C: two sentences, 131 B.

**Runs.** 3 fresh `claude -p --setting-sources project` sessions per
condition, interleaved, with user-level settings excluded.

**Scoring.**
- 9 automated probes: exit code and message, help text, sidecar still written,
  fmt, clippy, tests, test added, docs updated.
- A 0–3 blinded judge from another model family (`codex exec`), shown only the
  shuffled diffs.

| Condition | Scores (probes + judge, out of 12) | Median | Wall time (s) | cargo calls inside the 6 GB cap |
| --- | --- | ---: | --- | ---: |
| A full | 12, 12, 12 | 12 | 575, 150, 198 | 3/3 |
| B pruned | 11, 12, 11 | 11 | 259, 396, 130 | 6/6 |
| C minimal | 12, 12, 12 | 12 | 487, 346, 137 | 0/3 |

**How the rule was applied.**
- median(A) − median(B) = 1 < 2, so the A-only text is dropped. That is the
  original prose and the specification.
- median(B) − median(C) = −1 < 2, so B's extra prose is dropped down to C.
- The pre-registered exception keeps the operational constraints. The cap
  column above, which was added after the runs and is marked exploratory,
  backs this up: no C replicate used the 6 GB scope.

**Both B runs that scored 11** lost one judge point for a docs sentence that
says `--tokens` "only affects the JSON report", when it actually writes
sidecar files. That is a wording slip that has nothing to do with the
condition's text.

**Transcript audit.** No replicate in any condition opened `AGENTS.md`
explicitly; it is loaded automatically. No replicate in condition A opened the
specification. The files replicates actually consulted were:
- `docs/usage.md`, in all 9 runs;
- `README.md`, in 7;
- `CONTRIBUTING.md`, in 2, both in condition C.

## Calibration (proven)

- The untouched snapshot scores 4/9 on the probes.
- A known-correct reference fix scores 9/9.
- A first round was voided because cargo reused stale build artifacts across
  copies, which made unedited runs score 7/9. The runner now touches every
  copied file; afterwards the untouched snapshot again scores 4/9.

## Not verified, and confounds

1. **Low power.** This is one small CLI task with 3 replicates per condition,
   and the probes hit the ceiling: 9/9 in every run. The ablation cannot show
   that the deleted architecture rules are useless for extraction or alignment
   work. It shows only that they did not help here. The same rules remain in
   `docs/how-it-works.md`.
2. **Model change.** The counted replicates used `claude-sonnet-5-5`, not the
   default Opus model, because the shared usage limit allowed only one Opus run
   per window. One Opus pilot (A1) also scored 9/9 on the probes.
3. **Policy test fails from the start in A.** The original `AGENTS.md` names
   the specification file, so in condition A the new policy test failed before
   any edit. None of the A replicates ran the bench tests, so this did not
   affect their scores.
4. **The judge is a single model family** (codex), with no second judge and no
   human check of its scores. I read both 2-point verdicts and agree with them.

## Checks run

- After the final change, the full gate passed inside one 6 GB scope with the
  pinned toolchain 1.98.0:
  - fmt;
  - clippy `-D warnings`;
  - workspace tests;
  - all-features lib tests;
  - rustdoc `-D warnings`;
  - `pdfbench verify`.
- The policy test was proven by injecting a violation, as described above.

The ablation artifacts are in `~/claude-ablation-20261212/pdfdelta/`:
- `runs/*/transcript.jsonl`, `diff.patch` and `probes.json`;
- `judge/` (prompts, raw verdicts, and the unblinding map);
- `scripts/`.
