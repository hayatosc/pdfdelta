# AGENTS.md

pdfdelta is a Rust workspace that diffs the content of two PDFs. Run
`mise run ci` before you consider a change done; it is the gate CI runs.
Design principles are in `docs/how-it-works.md`.

## Resources and storage

These rules protect the shared host and repository; no check can catch them.

- Run every build, test, or benchmark inside one shared 6 GB cap:
  `systemd-run --user --scope -p MemoryMax=6000000000 -p MemorySwapMax=0 -- CMD`,
  with `CARGO_BUILD_JOBS=1`, `RUST_TEST_THREADS=1`, and one benchmark pair at a
  time. Record OOM and timeout outcomes; never raise the cap or drop failed
  pairs.
- Benchmark captures, experiment logs, and notes stay out of git (the
  gitignored `benchmark/realworld/results/` is for captures). Store compressed
  compact reports (`--native-text-only --json report.json.gz`), read large
  reports with a streaming parser, and keep input hashes and provenance.
