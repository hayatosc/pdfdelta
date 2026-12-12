# Report: prose to code (prompt 01), in progress

Status: **partial**. The session's usage limit was reached before the ablation
replicates ran.

## Done
1. Inventory (agent-facing text): `AGENTS.md` (6,965 bytes, `CLAUDE.md` is a
   symlink to it) and the specification in `docs/` (101,798 bytes, 1,962 lines).
   The other Markdown files are user docs, fixture provenance, or licenses. All
   GitHub issues are closed (read only). The specification holds no undelivered
   plan: it has a "not in the first increment" list and a history section that
   git already records.
2. Enforcement before pruning (commit `0596ccce`):
   `crates/pdfdelta-bench/tests/repository_policy.rs` checks four rules:
   - crate dependency direction;
   - `lopdf` stays inside `pdf::backend` (and the fuzzing synthesizer);
   - only `README.md` links the specification, and nothing cites its section numbers;
   - no tracked plan, note, or archive folders, and no benchmark captures.
   I proved each check by injecting a violation (all 4 failed) and then removing
   it (all 4 passed). `AGENTS.md` shrank by the 3 lines these checks replace.
   The five acceptance cases were already pinned by
   `crates/pdfdelta-bench/tests/bench_matrix.rs`, so they need no new check.
3. Ablation set up and pre-registered outside the repository in
   `~/claude-ablation-20261212/pdfdelta/`:
   - `PREREGISTRATION.md`;
   - the condition texts: A is the original text (6,965 B) plus the
     specification, B is pruned (2,437 B), C is minimal (131 B);
   - the task (audit item C3);
   - 9 automated probes plus a blinded codex judge (0-3), with the prune rule
     fixed in advance.
4. Probe calibration (proven): the untouched snapshot scores 4/9 and a
   known-correct reference fix scores 9/9.

## Left
- Run the 9 replicates (`scripts/run_one.sh A 1` ... `C 3`, interleaved), then
  `scripts/judge.py`. Apply the prune rule, audit which files the transcripts
  opened, and only then rewrite `AGENTS.md` and decide whether to delete the
  specification.
- Prompt 02 (master prompt) has not started.

## Not verified
- How a condition-A replicate behaves: its original `AGENTS.md` still names the
  specification file, so in A the new policy test fails before any edit. This is
  a known confound to report with the results.
