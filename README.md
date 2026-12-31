# viz

viz is a persistent workspace for coding agents. The [rebuild plan](plan.md) starts with a headless
server, client library and CLI. The [stories](stories.md) describe the workflows they will support.
Today only help works. Bare `viz`, `viz server run` and other unavailable commands print a diagnostic
to stderr and exit 2. There is no running server or interactive interface in this build.

## Develop

From a clean checkout or source archive with Nix flakes enabled, run these commands at the project root.

```sh
nix develop
just check
just test
just test tools/lab/main_tests.blood
just test tools/lab/local_tests.blood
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

## Local transport checkpoint

Run `just test tools/lab/local_tests.blood` for the Unix socket and SQLite cases. Compare
[the pure story](tools/lab/values_tests.blood) and [the scripted link](tools/lab/main_tests.blood).
The host tests provide live Blood services in a private temporary directory. They drive the two
ends in explicit order. There is no background service or agent process in this step.

`Connection.open` sends the handshake. After `Runtime.accept`, each `Runtime.step` handles
at most one request for that peer, returning false on incomplete input. `Connection.receive`
delivers the result to the caller's `Client`. Use `submit` for an issued command or a retry,
`subscribe` for a snapshot and `next` for one more update. Close failed streams. The client
retains unresolved operations across disconnects. A different machine or store requires a
fresh client. The caller supplies fresh session IDs and the runtime caller supplies acceptance time.

### Wire version 1

A frame is a big-endian u32 body length, a one-byte message tag and the fields below.
The length includes the tag. Numbers are big-endian u64. Text is a byte count followed by
UTF-8. Intent and decision use one-byte tags. Unknown tags, invalid UTF-8, trailing bytes,
truncation and out-of-order messages fail the stream. The [codec](src/transport/codec.blood)
is private to transport.

| Fields | Executable reason |
| --- | --- |
| Length and tag | [Socket tests](src/transport/socket_tests.blood) split and combine frames. [Codec tests](src/transport/codec_tests.blood) reject bad tags and truncated fields. |
| Hello version, welcome machine and durable store ID | [Local tests](tools/lab/local_tests.blood) refuse incompatible versions, accept restarts and reject a replacement with the same machine number. |
| Submit and reply carry session, sequence, machine, project, thread, create or send and prompt on send | The codec varies each ID and distinguishes create from empty send. The lost reply, conflicting payload and stale delivery cases require matching the complete intent. |
| Reply adds accepted revision or refusal reason | The retry resolves revision 2. [Store tests](src/runtime/store_tests.blood) preserve an earlier refusal after creation. The codec exercises all four reasons. |
| Snapshot and event carry machine, revision and target when present. Turns carry session, sequence, acceptance time and prompt | Lag recovery compares complete histories. Crash tests distinguish original and retry timestamps. Revision zero is empty, revision one creates the target and each further revision adds one turn. This lets a snapshot omit a separate count and per-turn revisions. |
| Subscribe, Next, Idle, Incompatible, Busy and Limit carry no payload | The lag, handshake, stream capacity and full transcript cases exercise these outcomes. |

Each listener admits eight streams. A stream has one request outstanding, one partial input
frame (at most 70,000 body bytes) and one subscription cursor. Subscribe replaces the cursor
at the snapshot revision. Next returns Idle, one ordered event or a replacement snapshot when
more than four revisions behind. Commits between snapshot and Next remain in the transcript.
Server writes are nonblocking. A failed or partial write retires that peer. No per-peer event
queue grows while a reader is absent.

This single-thread story admits 1,024 UTF-8 bytes per prompt, 64 turns and 256 receipts
including refusals. Overload is explicit. Existing receipts remain available at capacity.
These bounds keep a complete snapshot within one frame until paging is introduced.

### Durability

The runtime acquires the database's sibling file lock before opening SQLite or binding a socket.
Bind refuses existing paths. Shutdown checks file identity before unlinking in the private directory.
The lock sentinel remains available for reuse until directory cleanup.

The [store](src/runtime/store.blood) opens SQLite in WAL mode with FULL synchronization for
each write. A transaction checks the store ID and read version, advances the version, and writes
the receipt including the full command, decision, revision, acceptance time and delivery state.
Accepted rows are the history. Startup reconstructs and verifies the projection in receipt order.
Refusals and delivery changes advance the internal version independently of the visible revision.
A stale proposal is decided again. Only committed changes reach subscribers.

The crash cases inject a rollback after SQL writes, interrupt after commit before projection,
or interrupt after projection before replying. Each discards the runtime and reopens the file.
Delivery moves from pending to attempted before external work, then to completed on matching
completion. An attempted item surviving restart needs external reconciliation. Retrying a send
never claims work again. ACP execution is still pending.
