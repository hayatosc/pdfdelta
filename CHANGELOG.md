# Changelog

pdfdelta is unreleased; this file records changes to its command line and
report shapes that scripts reading the output must follow.

## Unreleased

### Output shape

- The default `--channels` set is `text,forms`. Identical and reflowed
  documents exit 0; pass `--channels text,visual,forms,relations` for the
  previous default.
- The proof-engine report fields `not_produced_by_engine`,
  `superseded_by_flow`, and `text_change_proof` are gone. The flow engine
  never computed them, and no reader in this repository consumes them.
- An encrypted PDF is held to the same load-time limits as an unencrypted one
  (object count, object-stream index and Flate validation, and the aggregate
  object-stream byte budget). An over-limit encrypted input is now refused
  the way an unencrypted one is, instead of being compared.

### Command line

- The text-only comparison has one spelling, `pdfdelta flow OLD NEW`. It takes
  the options `--native-text-only` took (`-j`, `--compact-json`,
  `--full-json`, `-o`, `-q`, `--trace-json`, `--agent-review`,
  `--agent-case-budget`, `--limit-scale`, password files, font identities,
  `--extraction-cache-dir`), and its text report opens with the
  `text engine: flow` line.
- `pdfdelta flow --json` now writes the native text report (the compact
  schema-13 envelope `--native-text-only --json` wrote). The token-level
  `pdfdelta-flow/1` report moved to `--flow-json`, which `--tokens` and
  `--geometry` now require.

### Removed

- The `--native-text-only` flag: use `pdfdelta flow`.
- The `--engine` and `--strict` flags, which had no effect.
