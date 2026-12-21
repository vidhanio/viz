# viz-server

Follow the root [AGENTS.md](../../AGENTS.md) first.

- **Migrations.** Keep the schema squashed in one file under `migrations/` (`0001_schema.sql`), applied with `sqlx::migrate!`. During single-user development, squash changes directly and recreate sandbox databases rather than accreting migrations.
- **Keep SQLite small.** Enforce relational FKs, basic status `CHECK`s, and `one running turn per thread`. Let Rust `serde` types own JSON column shapes — do not add JSON-field `CHECK` trees or lifecycle triggers.
- **Crash recovery.** On startup, mark any `running` turns `interrupted`. Do not add replay state machines, frozen deliveries, or durable receipts.
- **Local runs.** Never point a development build at the real daemon or `~/.local/state/viz`. Debug builds default to an isolated `dev` channel (once W1 lands), and `just dev` (replacing `scripts/sandbox`) manages isolated sandboxes with `echo_acp.py` as the default harness. Always pass explicit `--config` when invoking manually, never target `~/.local/state/viz`.
- **End-to-end tests.** Run `cargo test -p viz --no-default-features --test e2e` in the dev shell. Tests spawn the real `viz server` on a private temporary socket against `crates/viz/tests/fixtures/echo_acp.py`.
