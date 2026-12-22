# viz

A persistent terminal workspace for coding agents, for one person. All Blood. [PLAN.md](PLAN.md) has the design and what's next.

- Read Blood's own guides before writing it: `blood guide list`, then `language`, `style`, `naming`, `effects`, `testing`.
  Follow them over habits from other languages.
- Protocol and state logic does no I/O and is tested as plain values. Real processes, sockets and files sit in thin loops around it.
- A crash marks a running turn interrupted and the owner retries. Don't build recovery for anything rarer.
- Search `blood map --sig 'std.*word*'` and `blood guide packages` before writing a helper.
- Never touch `~/.local/state/viz` or a running viz.

Inner loop: `blood test`. Before a commit: `blood check && blood lint src && blood test && blood build viz.main`, with no lint findings
(`unwired_export` is fine while a module waits for the daemon to use it).
