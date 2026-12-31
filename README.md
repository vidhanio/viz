# viz

viz is a persistent workspace for coding agents. The [rebuild plan](plan.md) starts with a headless
server, client library and CLI. The [stories](stories.md) describe the workflows they will support.
The local CLI creates threads, streams answers and inspects durable history.
Bare `viz`, `viz tui` and `viz desktop` remain unavailable.

## Develop

From a clean checkout or source archive with Nix flakes enabled, run these commands at the project root.

```sh
nix develop
just check
just test
just test tools/lab/main_tests.blood
just test tools/lab/local_tests.blood
just test pkg/acp
just test src/server
just test changed
just build
./target/bin/viz --help
just gate
```

The shell supplies Blood 0.0.27 and stages its `verify` test library in `vendor/`. It uses one Blood
store per checkout under `$XDG_CACHE_HOME/viz-blood` (default `~/.cache/viz-blood`) unless you set
`BLOOD_DB` yourself.
`just check` checks package boundaries and types, including test sources. `just test` runs the project's
Blood tests. `just gate` also runs `just lint`, checks Nix formatting and runs `just test-cli` against
the local build. Use `just fmt` to format Nix files.

Use isolated test data and explicit build paths. The CLI check sets private state and configuration
paths in a temporary directory. No recipe installs viz or contacts an installed service.
Leave the installed state, configuration and service alone.

### Focus and replay

- `just test` and `just test all` run every owned Blood test. `just gate` always runs this full suite.
- `just test PATH` accepts a file or package directory. A `*_tests.blood` file selects its own tests.
  Other paths use Blood's `--all-reaching` to include transitive callers. A path without tests or
  consumers can give Blood's “no matching tests” error.
- `just test changed` compares the working tree to HEAD, including staged edits, deletions, both
  sides of renames and non-ignored untracked files. It batches changed packages and reaching tests
  in one Blood invocation. Direct Blood sources in `src/{contract,server,client}` also select all
  Lab fixtures. Server and contract changes add runtime tests, and contract changes add transport tests. Direct sources in `src/cli` and `tools/lab` select their whole package. Any other
  path, a manifest or build change, an empty diff or unavailable Git metadata selects the full suite.

A failed Lab scenario prints its first mismatch and saves the entire trace under ignored
`target/lab/`. Run the printed command, for example `just replay target/lab/retry-after-lost-reply.json`.
It rebuilds Lab and runs the recorded expectations against the current checkout, printing each step,
virtual time, revisions, pending slots, attempts, completions and client outcomes. A mismatch exits 1.

To add a case, pass typed [steps](tools/lab/trace.blood) to `check` as in
[retry-after-lost-reply](tools/lab/main_tests.blood). The JSON file contains the fixture values,
seed and ordered steps, including assertions. The seed is metadata for these scripted cases.
Command and reply slots start at zero in issue and commit order respectively. A pending command
stays listed through an attempt until the server accepts its completion. Use synthetic prompts
because failures include the full trace.

## Workspace

| Path | Blood package | Role |
| --- | --- | --- |
| `app/` | `viz` | Entry point and host layers |
| `pkg/acp/` | `acp` | [Standalone protocol client and scripted agent](pkg/acp/README.md) |
| `src/contract/` | `viz.contract` | Shared values |
| `src/server/` | `viz.server` | Pure server decisions |
| `src/client/` | `viz.client` | Pure client view and requests |
| `src/transport/` | `viz.transport` | Wire format and streams |
| `src/runtime/` | `viz.runtime` | Server effects |
| `src/connection/` | `viz.connection` | Client connection driver |
| `src/cli/` | `viz.cli` | Command parsing, output and status |
| `tools/lab/` | `lab` | Development executable for both sides, built at `target/bin/lab` |

The server and client share only the contract. Lab can use both sides. Production packages cannot
depend on Lab. The package manifests and [boundary check](tools/check-boundaries.py) enforce the
[allowed dependencies](plan.md#package-boundaries).

## Try the CLI in isolation

Run `just build` in the development shell. This example uses a private directory,
the local executable and the scripted harness. Run the block in Bash.

```bash
(
  set -eu
  scratch=$(mktemp -d)
  export VIZ_STATE="$scratch/state" VIZ_CONFIG="$scratch/config.toml"
  printf 'harness = "%s/target/bin/scripted-agent"\n' "$PWD" > "$VIZ_CONFIG"
  target/bin/viz server run &
  server=$!
  trap 'kill "$server" 2>/dev/null || true; wait "$server" || true; rm -rf "$scratch"' EXIT
  until test -S "$VIZ_STATE/viz.sock"; do kill -0 "$server"; sleep 0.01; done
  target/bin/viz create 1
  target/bin/viz send 1 "hello"
  target/bin/viz send 1 hold --detach
  until target/bin/viz history 1 | grep -Fq '[running]'; do sleep 0.01; done
  target/bin/viz stop 1
  target/bin/viz send 1 "again"
  target/bin/viz history 1
)
```

`viz server run` reads one TOML string, `harness`, naming an ACP v1 executable.
Use an absolute path or a program on PATH. For arguments use a wrapper executable.
The server starts one child per thread on first use, in the server working directory,
and keeps its session for later prompts. All threads use that same configured command.
The scripted agent echoes ordinary prompts and waits for cancellation on `hold`.
Use only trusted harnesses with synthetic data. History contains prompts, output
and bounded stderr diagnostics. Recognized credential markers suppress stderr,
but arbitrary sensitive text cannot be reliably detected.

State defaults to `$XDG_STATE_HOME/viz` or `~/.local/state/viz`. Configuration
defaults to `$XDG_CONFIG_HOME/viz/config.toml` or `~/.config/viz/config.toml`.
`VIZ_STATE` and `VIZ_CONFIG` override those paths. Keep both overrides set for
development. The server owns `viz.db` and `viz.sock` in its state directory.
SIGINT and SIGTERM close the socket and reap children. Startup refuses an occupied
socket path, including a stale socket after an unclean exit. Use fresh private
state for this checkpoint. There is no migration or reset.

| Command | Observable result |
| --- | --- |
| `viz create N` | Create a positive numbered thread in the single local project and print N. |
| `viz send N TEXT` | Print new answer bytes as they arrive, then a newline on completion. Ctrl-C leaves the work running. |
| `viz send N TEXT --detach` | Exit silently after durable acceptance. Further sends wait in acceptance order within the thread. |
| `viz stop N` | Request cancellation of the observed running turn. Return after acceptance. A completion can win the race. |
| `viz history N` | Print the persisted prompts, output, statuses and interruption diagnostics at a fresh snapshot. |

Diagnostics go to stderr. Exit codes are 0 for success, 1 for server or local
failure, 2 for usage or unavailable commands, 3 for refusal or capacity, 4 for
connection loss, 5 for a cancelled send and 6 for an interrupted send. After a
lost reply, inspect history. Each new CLI submission is a fresh intent.

## Local transport and durability

Compare the [pure story](tools/lab/values_tests.blood), [scripted link](tools/lab/main_tests.blood),
[Unix socket and SQLite tests](tools/lab/local_tests.blood) and [process checks](tools/process-tests.py).
The latter run under `just test-cli` and `just gate` and use the same [ACP double](pkg/acp/README.md)
as the pure SDK tests.

The [private v2 codec](src/transport/codec.blood) uses a big-endian u32 body
length, one-byte tags, big-endian u64 numbers and length-prefixed UTF-8. Hello
negotiates the version. Welcome identifies the machine and durable store.
Submit and reply carry the complete intent and operation ID. Stop also names
the send being stopped. Snapshots contain counted targets and turns, with
acceptance time, revision, status, output and diagnostics. Subscribe establishes
a snapshot cursor. Next returns Idle, a reconstructible ordered event or a
replacement snapshot for progress changes or lag over four revisions. Only the
client library reconciles replies, snapshots and events.

The server admits eight peers and eight threads. Each peer has one outstanding
request and one partial input frame. Failed nonblocking writes retire only that
peer. The store admits 64 turns and 256 receipts including refusals. Prompts and
answers each allow 1,024 UTF-8 bytes per turn, diagnostics 384 bytes. Excess output
interrupts the turn. These temporary limits keep snapshots within 170,000 bytes.

The [store](src/runtime/store.blood) takes a sibling lock before opening SQLite
or binding a socket. Transactions check store identity and version and commit
receipts or delivery records with FULL synchronization. Recovery replays both
in commit order through the same server decisions. A send receipt establishes
pending work. A separate durable claim precedes external I/O. Running means the
prompt was written to the child. Subsequent chunks and terminal outcomes advance
the visible revision. A restart interrupts unresolved attempts with an explicit
unknown outcome and never resends them. Unclaimed work remains eligible. A new
child starts a fresh session. Full session restoration and discovery follow in 2b.
