# systemd

A standalone, pure (`caps: []`), zero-FFI systemd service protocol package in Blood.

This package owns no sockets, environment reads, or ambient clocks. Host adapters pass
raw environment values and explicit monotonic microsecond timestamps (`now_usec: u64`),
while `pkg/systemd` validates endpoints, formats safe `sd_notify(3)` payloads, parses
`sd_listen_fds_with_names(3)` socket activation and `sd_watchdog_enabled(3)` schedules,
and drives the `Type=notify-reload` lifecycle state machine.

## API Overview

- **`NotifyEndpoint`** — Validates `NOTIFY_SOCKET` (`/` filesystem path or `@` Linux abstract
  socket, length `>= 2`, no NUL bytes).
- **`NotifyEvent` & `format_payload`** — Formats newline-separated `sd_notify` assignments
  (`READY=1`, `RELOADING=1` + `MONOTONIC_USEC=...`, `STOPPING=1`, `WATCHDOG=1`, `STATUS=...`,
  `MAINPID=...`, `ERRNO=...`) while sanitizing embedded newlines and control characters in
  `STATUS` values so line injection is impossible.
- **`SocketActivation` & `parse_activation`** — Parses `LISTEN_PID`, `LISTEN_FDS`, and
  optional colon-delimited `LISTEN_FDNAMES` starting at `SD_LISTEN_FDS_START` (`3`),
  returning `.None` when unset or when `LISTEN_PID != current_pid` and rejecting malformed,
  zero, excessive (`> 64`), or mismatched values with `systemd.Error`.
- **`WatchdogSchedule` & `parse_watchdog`** — Parses `WATCHDOG_USEC` and optional
  `WATCHDOG_PID`, computing `heartbeat_usec = max(timeout_usec / 2, 1)`.
- **`Session`** — Pure sans-I/O state machine enforcing
  `Starting -> Ready -> Reloading -> Ready -> Stopping` transitions and deterministic
  watchdog heartbeat scheduling.
- **`FakeSystemd`** — In-memory test double capturing emitted payloads and lifecycle
  transitions.

## Example

```blood
let ep = systemd.NotifyEndpoint.parse("/run/systemd/notify")?
let wd = systemd.parse_watchdog(1234, .Some("10000000"), .Some("1234"))?
let act = systemd.parse_activation(1234, .Some("1234"), .Some("2"), .Some("ipc:http"))?

let fake = systemd.FakeSystemd.with_endpoint(ep, wd, act)
let ready_payload = fake.mark_ready(1_000_000, .Some("Serving"))?
// "READY=1\nSTATUS=Serving"

let hb = fake.tick_watchdog(6_000_000)
// .Some("WATCHDOG=1")

let reload_payload = fake.begin_reload(7_000_000, .Some("Reloading config"))?
// "RELOADING=1\nMONOTONIC_USEC=7000000\nSTATUS=Reloading config"

let done_payload = fake.finish_reload(7_250_000, .Some("Serving"))?
// "READY=1\nSTATUS=Serving"

let stop_payload = fake.begin_stop(9_000_000, .Some("Shutting down"))?
// "STOPPING=1\nSTATUS=Shutting down"
```
