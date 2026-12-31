# viz

viz is a persistent workspace for coding agents. The [rebuild plan](plan.md) starts with a headless
server, client library and CLI. The [stories](stories.md) describe the workflows they will support.
The local CLI manages projects and conversations, streams answers and searches durable history.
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
  v=target/bin/viz
  mkdir "$scratch/first" "$scratch/second"
  "$v" project create Atlas --dir "$scratch/first"
  "$v" thread create Parent --project Atlas
  "$v" thread create Child --project Atlas --parent Parent
  "$v" send Child "first question"
  "$v" project move Atlas --dir "$scratch/second"
  "$v" list --project Atlas --tree
  "$v" thread archive Child
  "$v" thread restore Child
  "$v" send Child hold --detach
  until "$v" show Child | grep -Fq '[running]'; do sleep 0.01; done
  "$v" show Child --limit 3 --json
  "$v" show Child --before 4 --limit 3
  "$v" search question --thread Child
  "$v" show Child --at 1 --limit 3 --json
  "$v" stop Child
  until "$v" show Child | grep -Fq '[cancelled]'; do sleep 0.01; done
  "$v" show Child
  "$v" project delete Atlas  # Preview only
)
```

`viz server run` reads a TOML string, `harness`, naming an ACP executable.
Set `acp_version = 2` to offer v2 and accept a v1 reply. The default is 1.
Other values fail startup. The worker declines permission, form and URL requests
explicitly. Only assistant text chunks become transcript output. V2 insertion
acknowledges a prompt and idle ends it. V1 ends on the prompt response.
Use an absolute path or a program on PATH. For arguments use a wrapper executable.
The server starts one child per thread on first use. Both the process and ACP
session use the thread's effective working directory. All threads use the same
configured command. The scripted agent echoes ordinary prompts and waits for
cancellation on `hold`. Use only trusted harnesses with synthetic data. History
contains prompts, output and bounded stderr diagnostics. Recognized credential
markers suppress stderr, but arbitrary sensitive text cannot be reliably detected.

State defaults to `$XDG_STATE_HOME/viz` or `~/.local/state/viz`. Configuration
defaults to `$XDG_CONFIG_HOME/viz/config.toml` or `~/.config/viz/config.toml`.
`VIZ_STATE` and `VIZ_CONFIG` override those paths. Keep both overrides set for
development. The server owns `viz.db` and `viz.sock` in its state directory.
SIGINT and SIGTERM close the socket and reap children. Startup refuses an occupied
socket path, including a stale socket after an unclean exit. An existing database
must match format 2. Use its matching build or point this build at fresh isolated
state. There is no automatic migration or reset.

## CLI reference

Run `viz --help` for all argument forms, examples and exit codes. Commands below
follow `viz`. The server assigns positive decimal IDs automatically for new
projects and threads; pass `--id ID` when you need a specific unused number.
Each project number permanently identifies its one lead. Thread numbers are
global within the store. Neither kind of number can be reused after deletion.
Project 1, initially named `local`, starts in the server's first working
directory. Targets accept an ID or exact case-sensitive name. Names and titles
must be nonblank, nonnumeric and at most 128 UTF-8 bytes. Duplicate names are
allowed. A lookup includes archived threads and refuses multiple matches. A
command addresses the number resolved from that snapshot, even if a name later
changes. Commands print human-readable output by default; pass `--json` for
structured machine output. Stdout carries data only; stderr carries diagnostics.

| Command | Standard output and effect |
| --- | --- |
| `run [PROMPT \| -] [--project PROJECT] [--title TITLE] [--parent THREAD] [--id ID] [--stdin] [--detach] [--json]` | Create a thread (auto-assigned ID unless `--id`, project defaults to `1`/`local`, title to `Thread <id>`) and send the prompt in one step. Pass `-` or `--stdin` to read UTF-8 stdin. With `--detach`, print the new thread ID (or JSON `{"project":...,"thread":...}`) after durable acceptance. Without `--detach`, stream answer bytes followed by a newline (or a JSON result object with `--json`). |
| `send THREAD [PROMPT \| -] [--stdin] [--detach]` | Stream new answer bytes followed by a newline on completion. Pass `-` or `--stdin` instead of `PROMPT` to read UTF-8 stdin. With `--detach`, exit silently after durable acceptance. Ctrl-C also leaves work running. |
| `stop THREAD` | Silently request cancellation of the observed running turn. A completion can win the race. |
| `show THREAD [--before ENTRY \| --after ENTRY \| --at ENTRY \| --turn TURN] [--limit N] [--json]` | Read the full readable transcript (default) or a bounded page (oldest first; default limit 48 for latest JSON, 24 with a cursor flag). With `--json`, emit a JSON array of entries. |
| `search TERM [--thread THREAD \| --project PROJECT] [--before CURSOR] [--limit N] [--json]` | Search all conversations or the specified scope, newest first. Use the last result's cursor with `--before` to continue (`0` starts fresh). |
| `list [--project PROJECT] [--tree] [--archived] [--json]` | List threads as a readable table or indented tree (`--tree`). Human output hides archived threads unless `--archived` is passed; `--json` always emits all threads in scope in creation/parent-first order. |
| `project create NAME --dir PATH [--id ID] [--json]` | Create a project (auto-assigned ID unless `--id`) and print the new project number (or JSON object with `--json`). |
| `project list [--json]`, `project show PROJECT [--json]` | List or inspect projects. `--json` emits a JSON array of `project`, `lead`, `name` and `cwd`. |
| `project rename PROJECT NAME`, `project move PROJECT --dir PATH` | Update the name or working directory silently. |
| `project delete PROJECT [--confirm KEY] [--json]` | Print a human summary with the confirmation command (or JSON preview with `--json`). Pass `--confirm KEY` to apply silently. |
| `thread create [TITLE] [--project PROJECT] [--parent THREAD] [--id ID] [--json]` | Create a thread (auto-assigned ID unless `--id`, project defaults to `1`/`local`, title to `Thread <id>` if omitted) and print the new thread number (or JSON object with `--json`). |
| `thread list [--project PROJECT] [--tree] [--json]`, `thread show THREAD [--json]` | List or inspect threads (including archived) with `project`, `thread`, `title`, `parent`, `archived`, `cwd` and `inherits`. |
| `thread rename THREAD TITLE`, `thread move THREAD [--dir PATH \| --inherit]` | Change title, override the working directory (`--dir`), or return to the project directory (`--inherit`). |
| `thread archive THREAD`, `thread restore THREAD` | Change state silently. Archived threads remain readable and searchable. Restore before sending. |
| `thread delete THREAD [--confirm KEY] [--json]` | Preview removal (human summary or JSON with `--json`). Pass `--confirm KEY` to apply silently. |
| `completions SHELL` | Print a shell completion script for `bash`, `zsh`, or `fish`. |

**Moves and removal.** Directories must already exist and be absolute paths
of at most 1,024 bytes. A move changes where new work runs. It never moves files.
Project moves preserve explicit thread overrides and retire idle workers whose
directory changes. Moves, archive and deletion refuse pending or active work in
scope. Individual thread deletion requires a leaf. Project deletion includes
every listed conversation, archived or active, and the lead identity.
The preview key binds the store, revision and target. Preview again if anything
changed. Deletion reaps idle workers and removes catalog identities and transcript
entries from the live view, history and search. External files, working directories
and viz-owned files stay on disk. **The internal retry and recovery journal retains
the original commands and delivery data, including text.** Deletion provides
no secure erasure.

**Reading.** Pages and search share JSON fields `project`, `name`, `thread`,
`title`, `turn` (acceptance revision), `entry` (thread position), `cursor`
(global search position), `kind` and `text`. The three positions per turn hold
the prompt, assistant text and a status with any interruption diagnostic.
Assistant text grows in place and status changes in place. New turns append.
Repeat an anchored read to refresh its contents. Page limits are 1–48 entries.
Search defaults to 24 and returns the entire bounded matching entry as its
preview. A term is a literal substring of up to 256 bytes with ASCII case
folding. Search covers prompts, output and diagnostics. An in-progress entry
can start matching as more text arrives. Restart the search to include matches
newer than a continuation cursor.

Diagnostics go to stderr. Exit codes are 0 for success, 1 for server or local
failure, 2 for usage or unavailable commands, 3 for refusal or capacity, 4 for
connection loss, 5 for a cancelled send and 6 for an interrupted send. After a
lost reply, inspect history. Each new CLI submission is a fresh intent.

## Local transport and durability

Compare the [pure lifecycle stories](tools/lab/projects_tests.blood),
[scripted link](tools/lab/main_tests.blood), [Unix socket and SQLite tests](tools/lab/local_tests.blood)
and [process checks](tools/process-tests.py). The latter run under `just test-cli`
and `just gate` and use the same [ACP double](pkg/acp/README.md) as the pure SDK tests.

The [private v3 codec](src/transport/codec.blood) frames a big-endian u32 body
length before a `VIZ` + version header and derived `bind.Pack` payload. Hello
negotiates the version. Welcome identifies the machine and durable store.
Submit and reply carry the complete intent and operation ID. Stop names
the send being stopped. Subscribe establishes a snapshot cursor over the
catalog and up to 48 live or recent turns. Next returns Idle, an ordered
event or a replacement snapshot for catalog changes, progress, eviction or lag
over four revisions. Read returns a separate revisioned page without advancing
the subscription. The [client](src/client/history.blood) owns the reading position,
rejects stale pages and updates visible text and labels without moving the anchor.
The connection drives `query` and `receive` separately or together via `read`.

The server admits eight peers, eight projects and eight threads. Each peer
has one outstanding request and one partial input frame. Failed nonblocking
writes retire only that peer. Frames are bounded at 170,000 body bytes.
The store admits 48 pending turns and 4,096 receipts including refusals.
Prompts and answers each allow 1,024 UTF-8 bytes per turn, diagnostics 384
bytes. Excess output interrupts the turn. Completed turns can leave the live
window while remaining available through the [SQLite index](src/runtime/history.blood).

The [store](src/runtime/store.blood) takes a sibling lock before opening SQLite
or binding a socket. Transactions check store identity and version and commit
receipts or delivery records with their transcript changes using FULL
synchronization. Recovery replays the journal through the same server decisions,
including the original directory validation result. A send receipt establishes
pending work. A separate durable claim precedes external I/O. Running means the
prompt was written to the child. Subsequent chunks and terminal outcomes advance
the visible revision. A restart interrupts unresolved attempts with an explicit
unknown outcome and never resends them. Unclaimed work remains eligible. The started
record privately saves the agent session ID, configured executable, working
directory and negotiated version. A replacement child resumes the last session
when these match and the agent supports resume or load. Replayed history stays
out of the transcript. Otherwise the child opens a fresh session. A refused
resume interrupts the attempt. Context reconstruction and discovery remain open.
