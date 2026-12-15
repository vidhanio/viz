# viz-server

Follow the root [AGENTS.md](../../AGENTS.md) first.

- **Migrations.** Keep the schema squashed in one file under `migrations/` (`0001_schema.sql`), applied with `sqlx::migrate!`. During single-user development, squash changes directly and recreate sandbox databases rather than accreting migrations.
- **Keep SQLite small.** Enforce relational FKs, basic status `CHECK`s, and `one running turn per thread`. Let Rust `serde` types own JSON column shapes — do not add JSON-field `CHECK` trees or lifecycle triggers.
- **Crash recovery.** On startup, mark any `running` turns `interrupted`. Do not add replay state machines, frozen deliveries, or durable receipts.
- **Local runs.** Never point a development build at the real daemon or `~/.local/state/viz`. `scripts/sandbox` creates an isolated `/tmp/viz-dev.*` directory with its own socket, state, working directory, and `echo_acp.py` as the default harness:

  ```sh
  config=$(scripts/sandbox)
  cargo run -p viz -- server --config "$config" &
  cargo run -p viz -- status --config "$config"
  cargo run -p viz -- tui --config "$config"
  ```

  Always pass `--config`, not `$VIZ_CONFIG` (`$VIZ_SOCKET` outranks `$VIZ_CONFIG` and reaches the real daemon). Reuse a sandbox with `scripts/sandbox <dir>`, kill only processes you started, and delete the directory afterward.
- **End-to-end tests.** Run `cargo test -p viz --no-default-features --test e2e` in the dev shell. Tests spawn the real `viz server` on a private temporary socket against `crates/viz/tests/fixtures/echo_acp.py`.
