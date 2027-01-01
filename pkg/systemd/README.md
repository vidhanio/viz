# systemd

A standalone, pure (`caps: []`), zero-FFI systemd service protocol package in Blood.

This package owns no sockets, environment reads, or ambient clocks. Host adapters pass
raw environment values and explicit monotonic microsecond timestamps (`now_usec: u64`),
while `pkg/systemd` validates endpoints, formats safe `sd_notify(3)` payloads, parses
`sd_listen_fds_with_names(3)` socket activation and `sd_watchdog_enabled(3)` schedules,
and drives the `Type=notify` lifecycle state machine.

## API Overview

- **`NotifyEndpoint`** — Validates `NOTIFY_SOCKET` (`/` filesystem path or `@` Linux abstract
  socket, length `>= 2`, no NUL bytes).
- **`NotifyEvent` & `format_payload`** — Formats newline-separated `sd_notify` assignments
  (`READY=1`, `STOPPING=1`, `WATCHDOG=1`, `STATUS=...`, `MAINPID=...`, `ERRNO=...`)
  prioritizing control events ahead of `STATUS` while sanitizing embedded newlines and
  control characters so line injection is impossible.
- **`SocketActivation` & `parse_activation`** — Parses `LISTEN_PID`, `LISTEN_FDS`, and
  optional colon-delimited `LISTEN_FDNAMES` starting at `SD_LISTEN_FDS_START` (`3`),
  returning `.None` when unset or when `LISTEN_PID != current_pid` and rejecting malformed,
  zero, excessive (`> 64`), or mismatched values with `systemd.Error`.
- **`WatchdogSchedule` & `parse_watchdog`** — Parses `WATCHDOG_USEC` and optional
  `WATCHDOG_PID`, computing `heartbeat_usec = max(timeout_usec / 2, 1)`.
- **`Session`** — Pure sans-I/O state machine enforcing
  `Starting -> Ready -> Stopping` transitions and deterministic watchdog heartbeat
  scheduling (`watchdog_due` + `confirm_watchdog_sent`).

## Example

```blood
let ep = systemd.NotifyEndpoint.parse("/run/systemd/notify")?
let wd = systemd.parse_watchdog(1234, .Some("10000000"), .Some("1234"))?

let session = systemd.Session.new(.Some(ep), wd)
let ready_payload = session.format_if_enabled(session.mark_ready(1_000_000, .Some("Serving"))?)
// .Some("READY=1\nSTATUS=Serving")

let hb = session.format_if_enabled(session.watchdog_due(6_000_000))
// .Some("WATCHDOG=1")
session.confirm_watchdog_sent(6_000_000)

let stop_payload = session.format_if_enabled(session.begin_stop(.Some("Shutting down"))?)
// .Some("STOPPING=1\nSTATUS=Shutting down")
```
