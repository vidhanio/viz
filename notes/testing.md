# How viz is tested

Read this before writing or changing a test, or when the gate says something odd.

## Rule

**Test a promise at the lowest place that can break it. If the promise is about parts working together, tell a story.**

| Kind | Where | What it covers |
|---|---|---|
| Module test | `foo_tests.blood` beside `foo.blood` | Parsers, codecs, state machines and limits: whatever a module promises by itself |
| Contract test | Beside the service: `src/git/effect_tests.blood`, `pkg/discord/town_tests.blood` | One suite, run against both a stand-in and the real thing, so that stories can trust the stand-in |
| Story | `src/daemon/stories/`, `src/screen/stories/` | The whole of viz, as its user, an agent or the system meets it |

Every feature still needs a story. A module test comes on top, where a story would be slow to reach a case or vague about what broke.

Don't:

- test a `priv` helper that its callers cover;
- make anything `pub`, or add a service, only for a test;
- fake what runs in memory anyway: SQLite, `MemFs`, the workspace, the ACP scripts;
- model a toy: a model that never calls the real code proves nothing about it;
- assert colours, whole frames or the prose of a log line where there is a value that means the same.

The gate's `beside` step holds module tests to this. One needs the file it tests beside it, and may not name `viz.daemon` or start an
`InMemory`. Outside `src/screen` and `src/command` it may not name those two either.

## Stories

The CLI stories drive `viz.command` through `viz.daemon.InMemory`, with the workspace, SQLite, Git and scripted ACP agents.
The screen stories use the same daemon with keystrokes and rendered `tui.TestApp` frames. Shared drivers live in
`src/daemon/stories/cli_helpers_tests.blood` and `src/screen/stories/helpers_tests.blood`. Stories keep the namespace of their parent.
All `*_tests.blood` files belong to the test batch.

| Story under `src/` | Boundary tested end-to-end |
|---|---|
| `daemon/stories/sessions_tests.blood` | CLI turns, steering, ACP v1 and v2, permissions, harness settings and presets |
| `daemon/stories/orchestration_tests.blood` | Child threads, bots, timers, restart, tree costs and usage limits |
| `daemon/stories/history_tests.blood` | Search, undo and redo, child sessions, bounded output and paging |
| `daemon/stories/checkout_tests.blood` | Worktrees, diffs, commit, push, pull and failure sweeps |
| `daemon/stories/land_tests.blood` | Landing, clearing, pull requests, retries and recovery |
| `daemon/stories/attachments_tests.blood` | Files, images, size limits and file search |
| `daemon/stories/commands_tests.blood` | CLI coverage and daemon round trips for the request vocabulary |
| `screen/stories/conversation_tests.blood` | Prompts, retries, bot chat, forms, models, commands, plans and notices |
| `screen/stories/composer_tests.blood` | Selection, clipboard, external editor, Markdown and list continuation |
| `screen/stories/git_panel_tests.blood` | Git panel, mouse, commits, worktrees, landing and pull requests |
| `screen/stories/threads_tests.blood` | Tabs, remote threads, archiving, questions, costs and limits |
| `screen/stories/attachments_tests.blood` | File mentions, pictures, clipboard protocols and terminal replies |
| `screen/stories/history_tests.blood` | Paging, scrolling, tool output, child sessions and turn timing |
| `daemon/stories/machines_tests.blood` | Two daemons linked via `Links.InMemory`, including fault sweeps |
| `daemon/stories/discord_tests.blood` | Bots, CLI and `discord.Town.Memory` |
| `daemon/stories/serve_tests.blood` | Real Unix socket, SQLite, subprocess harnesses, signals and restarts |
| `daemon/stories/serve_git_tests.blood`, `daemon/stories/serve_worktrees_tests.blood` | Real Git and worktree scenarios run by the same socket and restart test |
| `daemon/stories/move_tests.blood` | Two in-memory daemons moving a branch between real repositories via `Git.Program` |
| `daemon/stories/providers_tests.blood` | Daemon polling local HTTP providers and notifying clients |
| `daemon/stories/ssh_tests.blood` | Two built binaries and a private `sshd` (gate `ssh`) |
| `daemon/stories/terminal_tests.blood` | Built TUI in private `tmux` with theme, clipboard, `$EDITOR`, mouse, resize and Herdr (gate `tui`) |

What only an installed binary can show (such as `SIGKILL` recovery) lives in `installCheckPhase` of `nix/viz.nix`.

## Dev loop

- `blood check`, then `blood test -k TEXT` for one test. `--show-output` prints what a passing test wrote to stderr.
- `tools/gate` before every commit; every line must say `ok`. `--deep` adds sanitizers and more seeds; run it
  before merging anything with tasks, processes or storage in it.
- `tools/tui --capture 140 34 C-p` prints a real terminal frame after sending keys to a private tmux session.
  Omit the keys for the initial frame. Set `ANSI=1` to inspect colours and `THEME=FILE` to try a theme.toml. Run `tools/tui` to explore by hand.
- `tools/gate --deep` also asks the real Discord if `.discord-test/` in the main checkout, which Git ignores, holds
  `ava.token`, `ben.token` and `channel` (or `DISCORD_TEST_DIR` names another place). It posts a few messages there. Otherwise it says `skip`.
- All tests are written in Blood. Shell is only for real external programs (`git`, `sshd`, `tmux`), started from those tests.
- Tests run one after another, on one core, and most of a simulated story's time goes into opening its database. So don't tell a story twice:
  a sweep over failures splits them among its seeds, as in `machines_tests.blood`, and keeps one database that
  `viz.store.wipe_for_tests` empties for each round. `--slowest 20` shows where the time goes.
- Merge tests only when they are about one behaviour: a failing name must say what broke.
- `blood-lint.json` enables the lexicon and allows no findings. The gate runs `blood lint src pkg tools` and keeps its exit status.
- The `unwired_export` ceiling is **0**. Put stand-ins and shared fixtures in `*_tests.blood` so the test batch owns them.
  Remove unused production exports or narrow their visibility.
- `unmarked_copy` surfaces one struct at a time, from the inside out. Fix and rerun until it stops.
- Suspicious of an easy `ok`? Check that the file was loaded: `blood map 'viz.name.*'` must list your functions.
- When you check something by hand twice, make it a test.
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

## Stand-ins

Reach for the in-memory layers to run whole stories deterministically in milliseconds, and use `serve_tests`, `ssh_tests`,
and `terminal_tests` for real OS/process boundaries.

| Stand-in | Use it for |
|---|---|
| `acp.v1.Script` / `acp.v2.Script` | The agent's side of ACP v1 or v2 inside `InMemory`. The prompt says what it does: `ask`, `wait-cancel`, `hang`, `crash`, `brief`, `compact`, `shrink`, `plans`, `visit`, `run CMD`, `work CMD`, `title`, `notice`, `flood TOOLS LINES`, `delegate CMD`, etc. What isn't in it is `Effect.Improvise`: `viz.run.Scripted` repeats it, with `[image image/png, 70 bytes]` or `[link NAME URI]` for what is attached, or says `Change FILE` of the first file when asked for a commit message |
| `viz.daemon.InMemory(config, seed)` | A whole viz behind `viz.client.Daemon`: the real workspace, store, bridge, git, timers and scripts (ACP v1 when the command has `--v1`, no images with `--blind`). Drive it with `sh("send $id hi")` or the real `Screen`. Provide it twice over one database for a restart |
| `viz.daemon.Links.InMemory(machine, config, seed)` | Another machine's whole viz, with its own database and files, for an `InMemory` to be linked with. `Links.None` is no other machines |
| `viz.blobs.Blobs.Memory` | The files of what is attached. Each machine needs its own |
| `viz.screen.Tty.Memory(pen, picture)` | The clipboard, with `picture` on it until something is copied, and `$EDITOR`. The editor adds `pen` to what it is given, and fails when `pen` is empty |
| `viz.limits.Limits.Memory(quotas)` | Providers of subscriptions that always say this. An `InMemory` asks them once time passes, about harnesses in its config only. `Limits.None` is nobody logged in |
| `viz.git.Git.Memory(dir)` | Repositories, worktrees and snapshots over `MemFs`. `src/git/effect_tests.blood` holds it and the real Git to one contract; extend that first. `viz.git.MemRepo.around(dir)` commits, switches, pushes and sets a base; a scripted agent does so with `run git commit SUMMARY`, `run git switch BRANCH` and `run git push`. `push_elsewhere` is someone else's push, a repository has somewhere to push once `.git/origin` exists, and a file `.git/hooks/pre-commit` is what that hook refuses with |
| `tools/fake-agent` | The same ACP script as a real process (v1 with `--v1`, no images with `--blind`), for `tools/tui`, `ssh_tests.blood` and `terminal_tests.blood` |
| `discord.Town.Memory(scene)` | A Discord with people, bots, channels and breaking connections, behind `InMemory`'s bots. `pkg/discord/town_tests.blood` holds it and the real one to the same promises; extend that first |
| `viz.fault.Fate` + `*.Faulty` | Injects a failure at each call in turn, for fault sweeps (`machines_tests.blood`, `conversation_tests.blood`, `history_tests.blood`, `checkout_tests.blood`, `land_tests.blood`) |

A failing seed prints a `blood test --replay` line that repeats it exactly.

## Prove it

- Rules with states and orders go in a pure type, explored exhaustively with `verify`. The model's `step` must call the real functions,
  and `check` pushes `verify.FailureId.invariant("state", .Custom(rule))`. A model of its own logic only proves itself.
  `src/workspace/lane_tests.blood` and `src/away/away_tests.blood` are the pattern.
- Plant a bug and assert that the check catches it (`assert_violated()`). A check that has never failed proves nothing.
- What must happen in the end is a `verify.Temporal` property, such as that whatever waits is sent or taken back.
- A property over random input takes `(seed: u64)` and hands it to `verify.property`, or `blood test --seeds 50` won't sweep it.
- Anything done in steps gets a fault sweep: fail at the first call, then the second, until nothing fails, and check each time that
  trying again works and loses nothing. `src/git/undo_tests.blood` is the smallest one.
