# viz-server

Follow the root [AGENTS.md](../../AGENTS.md) first.

- **Migrations.** Keep the schema squashed in one file under `migrations/` (`0001_schema.sql`), applied with `sqlx::migrate!`. During single-user development, squash changes directly and recreate sandbox databases rather than accreting migrations.
- **Keep SQLite small.** Enforce relational FKs, basic status `CHECK`s, and `one running turn per thread`. Let Rust `serde` types own JSON column shapes — do not add JSON-field `CHECK` trees or lifecycle triggers.
- **Crash recovery.** On startup, mark any `running` turns `interrupted`. Do not add replay state machines, frozen deliveries, or durable receipts.
- **Local runs.** Never point a development build at the real daemon or `~/.local/state/viz`. Debug builds default to an isolated `dev` channel, and `just dev` manages isolated sandboxes with `viz-mock-acp` as the default harness. Always pass explicit `--config` when invoking manually, never target `~/.local/state/viz`.
- **End-to-end tests.** Run `just smoke` in the dev shell (or run `cargo build -p viz-mock-acp` before a direct `cargo test -p viz --no-default-features --test e2e`). Tests spawn the real `viz server` on a private temporary socket against the dev-only `viz-mock-acp` binary.
