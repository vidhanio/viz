# viz

A persistent terminal workspace for coding agents, for one person. All Blood. [PLAN.md](PLAN.md) has the design and what's next.

- Read Blood's own guides before writing it: `blood guide list`, then `language`, `style`, `naming`, `effects`, `testing`.
  Follow them over habits from other languages.
- Protocol and state logic does no I/O and is tested as plain values. Real processes, sockets and files sit in thin loops around it.
- `pkg/` holds libraries that know nothing about viz (`acp`, `discord`). `src/` is viz.
- Let Blood prove it: linear types for anything that must be released, `requires`/`ensures` for contracts, `pkg/verify` to
  explore a state machine exhaustively and replay it against the real code, property tests for parsers.
  Plant a bug and watch the check catch it before trusting it.
- A crash marks a running turn interrupted and the owner retries. Don't build recovery for anything rarer.
- Search `blood map --sig 'std.*word*'` and `blood guide packages` before writing a helper.
- Never name a source file `workspace.blood` or `package.blood`: Blood silently skips it.
- Never touch `~/.local/state/viz` or a running viz.

## Tools

- `blood test`: the inner loop. `blood test -k TEXT` for one test.
- `tools/gate`: run before every commit; must be all `ok`. `--deep` adds sanitizers, more seeds and the crash test; run it
  before merging anything with tasks, processes or storage in it.
- `tools/crash`: kills a process mid-write 60 times and checks the database with stock SQLite.

When you check something by hand twice, make it a tool here.
