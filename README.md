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
  Lab fixtures. Direct sources in `src/cli` and `tools/lab` select their whole package. Any other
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
