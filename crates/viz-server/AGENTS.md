# viz-server

Follow the root `AGENTS.md` first.

- **Migrations.** Every SQLite schema change is the next numbered file under `migrations/`, listed in `workspace/db.rs` and applied with `rusqlite_migration` (tracked in `PRAGMA user_version`). Name tables and files for what they hold, never with version suffixes; a table rebuild uses a temporary `new_<table>` name. Existing databases must upgrade cleanly. Check this against a copy of a real state database in a sandbox (see Local runs), never the original.
- **Wire schema.** After any protocol change, regenerate the schema and commit it with the change:

  ```sh
  cargo run -p viz -- server schema --output protocol/schema.json
  ```
- **Local runs.** Never point a development build at the real daemon or `~/.local/state/viz`; the dev shell sets no viz config. `scripts/sandbox` creates an isolated `/tmp/viz-dev.*` directory with its own socket, state, working directory, and the echo fixture as the default harness, and prints its config path:

  ```sh
  config=$(scripts/sandbox)
  cargo run -p viz -- server --config "$config" &
  cargo run -p viz -- status --config "$config"
  cargo run -p viz -- tui --config "$config"
  ```

  Always pass `--config`, not `$VIZ_CONFIG`: inside a viz harness, `$VIZ_SOCKET` outranks `$VIZ_CONFIG` and reaches the real daemon. Append real `[server.harnesses.*]` tables to the sandbox config for provider-specific behavior. Reuse a sandbox with `scripts/sandbox <dir>`. Track the server's PID, kill only processes you started, and delete the directory afterward. To test a migration, copy a real state database into the sandbox's `state/<environment>/` rather than opening the original.

- **ACP smoke test.** Run `cargo test -p viz --no-default-features --test acp_smoke` in the dev shell; it needs neither the desktop app nor the TUI. It starts the real server with `viz server` on a private temporary socket, drives it through `viz-client`, and checks prompt delivery, replay after reconnect, and automatic permission approval. The fixture is `crates/viz/tests/fixtures/echo_acp.py`.
