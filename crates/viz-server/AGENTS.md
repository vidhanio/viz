# viz-server

Follow the root `AGENTS.md` first.

- **Migrations.** Every SQLite schema change is the next numbered file under `migrations/` and is applied with `sqlx::migrate!`. Name tables and files for what they hold, never with version suffixes. During active single-user development, squash the schema into one file rather than accreting migrations; existing databases may be recreated. Check a schema change against a copy of a state database in a sandbox (see Local runs), never the original.
- **Change capture.** Every table needs a disposition in `TABLES` (`src/workspace/capture.rs`): the columns that name what clients see change, or unobserved with a comment saying who reads it. Opening the database checks the list against the migrated schema by name, and a write to an unlisted table fails. Domain writes never open a nested savepoint; Clippy disallows `begin`. A table that is work for an owner names it with a `Work` key; owners wake on the work a commit publishes, never on a call made after it.
- **Recoverable work.** A new durable action must be discoverable after a fresh start with every notification discarded: its owner subscribes, then scans rows with the same predicate it uses after lag.
- **Local runs.** Never point a development build at the real daemon or `~/.local/state/viz`; the dev shell sets no viz config. `scripts/sandbox` creates an isolated `/tmp/viz-dev.*` directory with its own socket, state, working directory, and the echo fixture as the default harness, and prints its config path:

  ```sh
  config=$(scripts/sandbox)
  cargo run -p viz -- server --config "$config" &
  cargo run -p viz -- status --config "$config"
  cargo run -p viz -- tui --config "$config"
  ```

  Always pass `--config`, not `$VIZ_CONFIG`: `$VIZ_SOCKET`, when set, outranks `$VIZ_CONFIG` and reaches the real daemon. Append real `[server.harnesses.*]` tables to the sandbox config for provider-specific behavior. Reuse a sandbox with `scripts/sandbox <dir>`. Track the server's PID, kill only processes you started, and delete the directory afterward. To test a migration, copy a real state database into the sandbox's `state/<environment>/` rather than opening the original.

- **End-to-end tests.** Run `cargo test -p viz --no-default-features --test e2e` in the dev shell; they need neither the desktop app nor the TUI. They start the real server with `viz server` on a private temporary socket, drive it through `viz-client`, and check prompt delivery, replay after reconnect, automatic permission approval, and the other black-box workflows split across `crates/viz/tests/e2e/`. The fixture is `crates/viz/tests/fixtures/echo_acp.py`.
