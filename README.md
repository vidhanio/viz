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
just build
./target/bin/viz --help
just gate
```

The shell supplies Blood 0.0.27 and stages its `verify` test library in `vendor/`.
`just check` checks package boundaries and types, including test sources. `just test` runs the project's
Blood tests. `just gate` also runs `just lint`, checks Nix formatting and runs `just test-cli` against
the local build. Use `just fmt` to format Nix files.

Use isolated test data and explicit build paths. The CLI check sets private state and configuration
paths in a temporary directory. No recipe installs viz or contacts an installed service.
Leave the installed state, configuration and service alone.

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
