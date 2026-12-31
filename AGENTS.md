# viz

Never touch `~/.local/state/viz` or a running viz. Use isolated test data.

For Blood work, use the `$blood` skill (`~/.agents/skills/blood/SKILL.md`).
Verify version-specific details with the pinned toolchain in `nix develop` using `blood guide list` and `blood map --sig`.

Before writing a reusable helper or a large amount of new code (parsers, CLI handling/help/completions, codecs, path or IO helpers, config/secrets, simulation or test harnesses, caching, schedules, time, Git, logging, HTTP, images, queues, etc.), check both places first:
- The Blood standard library: run `blood guide std`, `blood map --sig 'std.*<keyword>*'` (and top-level `cli.*` / `bind.*`) and `blood map --docs --sig 'std.<namespace>.*'` (for example `cli` with `@derive(cli.Command)`, `bind.Pack`, `std.io`, `std.path`, `std.sim`, `std.tape`, `std.gen`, `std.tasks`, `std.Redacted`, `std.time`, `std.url`, `std.mime`). Standard library modules need no manifest dependency.
- Blood packages: run `blood pkg search <keyword>`, read the matching catalog entries/READMEs, and preview `blood pkg add <name> --dry-run` (for example `config`, `cache`, `schedule`, `time`, `git`, `diff`, `walk`, `log`, `verify`, `jsonrpc`, `sql.sqlite`, `http`, `tls`, `ratelimit`, `image`, `decimal`).

Use the matching std type/package instead of duplicating it. If you still handroll something with material overlap, say why in the change/report (package unsuitable, capabilities, semantics or size) and keep it small.

[README.md](README.md) describes the product. The [justfile](justfile) lists the repository commands.
