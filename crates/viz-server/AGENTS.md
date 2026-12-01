# viz-server

Follow the root `AGENTS.md` first.

- **Migrations.** Every SQLite schema change is the next numbered file under `toasty/migrations/`, registered by ID and filename in `toasty/history.toml` for `toasty::embed_migrations!("toasty")`. Existing databases must upgrade cleanly. Check this against a copy of a real state database, never the original.
- **Wire schema.** After any protocol change, regenerate the schema and commit it with the change:

  ```sh
  cargo run -p viz -- server schema --output protocol/schema.json
  ```
- **Local runs.** `.envrc` exports `VIZ_CONFIG` and `STATE_DIRECTORY` for the gitignored `.viz.local/{config,state}`:

  ```sh
  cargo run -p viz -- server
  cargo run -p viz -- status
  ```

  To verify a change, give the run its own temporary state directory, config, and socket. Kill only processes you started.

- **ACP smoke test.** Run `cargo test -p viz --test acp_smoke` in the dev shell. It starts the real server with `viz server` on a private temporary socket, drives it through `viz-client`, and checks prompt delivery, replay after reconnect, and automatic permission approval. The fixture is `crates/viz/tests/fixtures/echo_acp.py`.
