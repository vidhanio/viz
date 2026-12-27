# How viz is tested

Read this before writing or changing a test, or when the gate says something odd.

## Rule: zero unit tests — only end-to-end tests

Every test in this repository is a **Blood end-to-end test** driving the whole system through a real user or daemon boundary.
Do **not** write unit tests for internal modules, helpers, parsers, or isolated structs. Test every feature, bug fix, edge case, and
failure mode end-to-end through one of the E2E suites:

The CLI suites drive `viz.command` through `viz.daemon.InMemory`, with the workspace, SQLite, Git and scripted ACP agents.
The screen suites use the same daemon with keystrokes and rendered `tui.TestApp` frames. Shared drivers live in
`src/daemon/cli_helpers_tests.blood` and `src/screen/helpers_tests.blood`. All `*_tests.blood` files belong to the test batch.

| Suite under `src/` | Boundary tested end-to-end |
|---|---|
| `daemon/sessions_tests.blood` | CLI turns, steering, ACP v1 and v2, permissions, harness settings and presets |
| `daemon/orchestration_tests.blood` | Child threads, bots, timers, restart, tree costs and usage limits |
| `daemon/history_tests.blood` | Search, undo and redo, child sessions, bounded output and paging |
| `daemon/checkout_tests.blood` | Worktrees, diffs, commit, push, pull and failure sweeps |
| `daemon/land_tests.blood` | Landing, clearing, pull requests, retries and recovery |
| `daemon/attachments_tests.blood` | Files, images, size limits and file search |
| `daemon/commands_tests.blood` | CLI coverage and daemon round trips for the request vocabulary |
| `screen/conversation_tests.blood` | Prompts, retries, bot chat, forms, models, commands, plans and notices |
| `screen/composer_tests.blood` | Selection, clipboard, external editor, Markdown and list continuation |
| `screen/git_panel_tests.blood` | Git panel, mouse, commits, worktrees, landing and pull requests |
| `screen/threads_tests.blood` | Tabs, remote threads, archiving, questions, costs and limits |
| `screen/attachments_tests.blood` | File mentions, pictures, clipboard protocols and terminal replies |
| `screen/history_tests.blood` | Paging, scrolling, tool output, child sessions and turn timing |
| `daemon/machines_tests.blood` | Two daemons linked via `Links.InMemory`, including fault sweeps |
| `daemon/discord_tests.blood` | Bots, CLI and `discord.Town.Memory`, plus optional live Discord |
| `daemon/serve_tests.blood` | Real Unix socket, SQLite, subprocess harnesses, signals and restarts |
| `daemon/serve_git_tests.blood`, `daemon/serve_worktrees_tests.blood` | Real Git and worktree scenarios run by the same socket and restart test |
| `daemon/move_tests.blood` | Two in-memory daemons moving a branch between real repositories via `Git.Program` |
| `daemon/providers_tests.blood` | Daemon polling local HTTP providers and notifying clients |
| `daemon/ssh_tests.blood` | Two built binaries and a private `sshd` (gate `ssh`) |
| `daemon/terminal_tests.blood` | Built TUI in private `tmux` with theme, clipboard, `$EDITOR`, mouse, resize and Herdr (gate `tui`) |

What only an installed binary can show (such as `SIGKILL` recovery) lives in `installCheckPhase` of `nix/viz.nix`.

## Dev loop

- `blood check`, then `blood test -k TEXT` for one test. `--show-output` prints what a passing test wrote to stderr.
- `tools/gate` before every commit; every line must say `ok`. `--deep` adds sanitizers and more seeds; run it
  before merging anything with tasks, processes or storage in it.
- `tools/tui --capture 140 34 C-p` prints a real terminal frame after sending keys to a private tmux session.
  Omit the keys for the initial frame. Set `ANSI=1` to inspect colours and `THEME=FILE` to try a theme.toml. Run `tools/tui` to explore by hand.
- `tools/gate --deep` also asks the real Discord if `.discord-test/` in the main checkout, which Git ignores, holds
  `ava.token`, `ben.token` and `channel` (or `DISCORD_TEST_DIR` names another place). It posts a few messages there. Otherwise it says `skip`.
- All tests are written in Blood. Shell is only for spawning real external programs (`sshd`, `tmux`) inside those Blood E2E tests.
- Tests run one after another, on one core, and most of a simulated story's time goes into opening its database. So don't tell a story twice:
  a sweep over failures splits them among its seeds, as in `machines_tests.blood`, and keeps one database that
  `viz.store.wipe_for_tests` empties for each round. `--slowest 20` shows where the time goes.
- Merge tests only when they are about one behaviour: a failing name must say what broke.
- `blood-lint.json` enables the lexicon and allows no findings. The gate runs `blood lint src pkg tools` and keeps its exit status.
- The `unwired_export` ceiling is **0**. Put stand-ins and shared fixtures in `*_tests.blood` so the test batch owns them.
  Remove unused production exports or narrow their visibility.
- `unmarked_copy` surfaces one struct at a time, from the inside out. Fix and rerun until it stops.
- Suspicious of an easy `ok`? Check that the file was loaded: `blood map 'viz.name.*'` must list your functions.
- When you check something by hand twice, make it an E2E test.
- `blood test` runs wait for each other, however many are started, so the gate's times for them include the wait.
- Blood refuses two builds of a workspace at once (`superseded by a newer owner`). `tools/build DIR` builds everything once;
  `BUILT=DIR` hands the result to `tools/tui`. Two agents need two worktrees.

## Tests by hand

- Unset inherited `VIZ_CONFIG` and `VIZ_THREAD` before testing. Give each test a private `VIZ_DIR`; `viz` on the `PATH` may be the installed Rust one.
- A test that takes `(seed: u64)` is a seeded test, the only kind `blood test --seeds N` runs; it runs once per seed.
- Under `--asan`, any test with real `PoolTasks` reports one 73,728-byte leak per worker. That is Blood's pool, which
  `tools/gate --deep` suppresses by name; it needs `llvm-symbolizer`.
- `nix develop` makes a `TMPDIR` of its own, and `blood test` long names in it: too long for the daemon's socket in `serve_tests`, where
  `serve` fails with `File name too long` and the client only sees `Down`. Run `nix develop -c env TMPDIR=/tmp tools/gate`.
- Try real agents outside `/tmp`: DeepSeek's sandbox hides it, and with it viz's socket and program.

## E2E environment layers

Reach for the in-memory effect layers to run full E2E scenarios deterministically in milliseconds, and use `serve_tests`, `ssh_tests`,
and `terminal_tests` for real OS/process boundaries.

| Stand-in | Use it for |
|---|---|
| `acp.v1.Script` / `acp.v2.Script` | The agent's side of ACP v1 or v2 inside `InMemory`. The prompt says what it does: `ask`, `wait-cancel`, `hang`, `crash`, `brief`, `compact`, `shrink`, `plans`, `visit`, `run CMD`, `work CMD`, `title`, `notice`, `flood TOOLS LINES`, `delegate CMD`, etc. What isn't in it is `Effect.Improvise`: `viz.run.Scripted` repeats it, with `[image image/png, 70 bytes]` or `[link NAME URI]` for what is attached, or says `Change FILE` of the first file when asked for a commit message |
| `viz.daemon.InMemory(config, seed)` | A whole viz behind `viz.client.Daemon`: the real workspace, store, bridge, git, timers and scripts (ACP v1 when the command has `--v1`, no images with `--blind`). Drive it with `sh("send $id hi")` or the real `Screen`. Provide it twice over one database for a restart |
| `viz.daemon.Links.InMemory(machine, config, seed)` | Another machine's whole viz, with its own database and files, for an `InMemory` to be linked with. `Links.None` is no other machines |
| `viz.blobs.Blobs.Memory` | The files of what is attached. Each machine needs its own |
| `viz.screen.Tty.Memory(pen, picture)` | The clipboard, with `picture` on it until something is copied, and `$EDITOR`. The editor adds `pen` to what it is given, and fails when `pen` is empty |
| `viz.limits.Limits.Memory(quotas)` | Providers of subscriptions that always say this. An `InMemory` asks them once time passes, about harnesses in its config only. `Limits.None` is nobody logged in |
| `viz.git.Git.Memory(dir)` | Repositories, worktrees and snapshots over `MemFs`. `viz.git.MemRepo.around(dir)` commits, switches, pushes and sets a base; a scripted agent does so with `run git commit SUMMARY`, `run git switch BRANCH` and `run git push`. `push_elsewhere` is someone else's push, a repository has somewhere to push once `.git/origin` exists, and a file `.git/hooks/pre-commit` is what that hook refuses with |
| `tools/fake-agent` | The same ACP script as a real process (v1 with `--v1`, no images with `--blind`), for `tools/tui`, `ssh_tests.blood` and `terminal_tests.blood` |
| `discord.Town.Memory(scene)` | A Discord with people, bots, channels and breaking connections, behind `InMemory`'s bots |
| `viz.fault.Fate` + `*.Faulty` | Injects failures at every call step in E2E fault-sweep tests (`machines_tests.blood`, `conversation_tests.blood`, `history_tests.blood`, `checkout_tests.blood`, `land_tests.blood`) |

A failing seed prints a `blood test --replay` line that repeats it exactly.
