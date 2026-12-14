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

### Removed

- The `--engine` and `--strict` flags, which had no effect.
