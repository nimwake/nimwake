# Contract — what Nimwake Core promises

Everything a manifest author, a host layer or a script may rely on. **From
`v1.0.0` this page follows [SemVer](https://semver.org/).** Until then it is the
list `v1.0.0` will freeze, and it may still change — see
[§90](.docs/prd/03-delivery/09-v1-decision.md#90-100-결정) for what is left.

- **Major** — removing anything here, changing its meaning or default, or
  refusing a manifest that used to work.
- **Minor** — adding to it: a new optional key, flag, field, status value or
  command. Also supporting something listed under
  [Not promised](#not-promised).
- **Any version** — refusing at startup a setting that could never have worked.

Something about to go away stays for at least one minor version first. During
that time it still works, the daemon logs a `WARN` when it is used, and this page
says what replaces it.

**Upgrade the daemon before the manifests.** An old manifest runs on a newer
daemon. The reverse does not hold: an unknown key stops the daemon from starting,
so a manifest that uses a new key needs a daemon that knows it. To go back to an
older daemon, take the new keys out first.

> `scripts/check-docs.py` compares the manifest keys, their defaults and the
> flags on this page with the code. `crates/nimwaked/tests/contract.rs` runs them
> against the real binaries.

## Manifest

`nimwaked <dir>` reads `<dir>/nimwake.toml` if it exists, otherwise every
`<dir>/*/nimwake.toml`. Every manifest is checked before anything starts; one bad
manifest stops the daemon (exit `78`), or leaves the current set untouched on a
reload.

| Key | Default | Meaning |
| --- | --- | --- |
| `name` | required | unique name |
| `server.host` | required | hostname that reaches the application. Case and port are ignored; unique |
| `server.aliases` | `[]` | more hostnames for the same process. No wildcards |
| `server.port` | required | port the application listens on, on `127.0.0.1`. Unique, and not the gateway's |
| `server.allow` | `[]` | CIDR ranges that may reach it, judged by the TCP peer only. Empty allows everyone |
| `runtime.command` | required | program and arguments, run without a shell |
| `runtime.working_dir` | required | must exist. A relative path starts at the manifest's directory |
| `runtime.env` | `{}` | added on top of the daemon's own environment |
| `schedule.wake` | required in `[schedule]` | five-field cron expression, read as **UTC** |
| `schedule.keep_awake_seconds` | `0` | how long to keep the application awake after a scheduled wake |
| `schedule.path` | none | path requested once after a scheduled wake |
| `lifecycle.idle_timeout_seconds` | `60` | sleep after this long without a request |
| `lifecycle.startup_timeout_seconds` | `5` | how long the port may take to accept a connection |
| `lifecycle.shutdown_timeout_seconds` | `5` | time between `SIGTERM` and `SIGKILL` |
| `lifecycle.response_header_timeout_seconds` | `60` | how long the application may take to send response headers. The body has no limit |
| `lifecycle.max_pending_requests` | `256` | requests that may wait for one start |

Fields of `schedule.wake` accept `*`, a value, a list, a range and a step.
Restricting both day-of-month and day-of-week is refused. A wake missed while the
daemon was down, or while the previous one was still running, is not made up for.

## What the application gets

- At most one process at a time, started on demand and ready once
  `127.0.0.1:<port>` accepts a connection.
- To stop, `SIGTERM` to its process group, then `SIGKILL` after
  `shutdown_timeout_seconds`. It never outlives a daemon that shuts down normally.
- `X-Forwarded-For` with the observed peer appended. **Only the rightmost value is
  trustworthy.**
- `Nimwake-Scheduled: 1` on a scheduled request, and never on a request from
  outside: the gateway strips it. A scheduled request is not subject to `allow`.
- A request in flight, including a response body still being sent, keeps the
  application awake.

## HTTP

HTTP/1.1 with `GET`, `HEAD`, `POST`, `PUT`, `DELETE` and `PATCH`. Bodies are
streamed in both directions. The gateway answers these itself; anything else comes
from the application.

| Status | When | Wakes the application |
| --- | --- | --- |
| `400` | no `Host` | no |
| `403` | the peer is outside `allow` | no |
| `404` | no application has this host. **Safe as a health probe** | no |
| `413` | the declared body is larger than `--max-request-body-mb` | no |
| `502` | the application did not start, or the connection to it failed | — |
| `503` | too many waiting requests, or not enough free memory | no new start |
| `503` with `Retry-After` | the application keeps crashing and is not being retried yet | no |
| `504` | no response headers within `response_header_timeout_seconds` | — |

## `nimwaked`

| Flag | Default | |
| --- | --- | --- |
| `--apps <DIR>` | `apps` | manifest directory; also the positional argument |
| `--listen <ADDR>` | `127.0.0.1:8080` | gateway address. `NIMWAKE_LISTEN` changes the default |
| `--port <PORT>` | — | replaces only the port of the address; `0` picks a free one |
| `--min-free-memory-mb <MB>` | `0` (off) | free memory needed to start an application. Below it, idle applications are stopped |
| `--header-read-timeout-seconds <SECONDS>` | `15` | time to receive the request headers, then the connection is closed. `0` turns it off |
| `--max-request-body-mb <MB>` | `0` (off) | largest request body |
| `--control-socket <PATH>` | off | opens the status socket, mode `0600`. The directory must exist |
| `--version`, `-V` | | prints `nimwaked <version>` |
| `--help`, `-h` | | |

| Exit code | Meaning |
| --- | --- |
| `0` | stopped by a signal |
| `78` | wrong arguments, manifests or socket directory — retrying will not help |
| `69` | the address or the socket is in use — retry later |
| `1` | anything else |

`SIGTERM` and `SIGINT` stop every application, then the daemon. `SIGHUP` reads the
manifests again and leaves unchanged applications running. `SIGUSR1` logs the
current state for people to read.

Once it accepts requests, a line starting with `listening on http://<address>`
goes to standard output.

## `nimwake`

| | |
| --- | --- |
| `nimwake status` | a table for people |
| `nimwake status --json` | the daemon's reply, unchanged |
| `--socket <PATH>` | the socket to ask. Without it, `NIMWAKE_SOCKET` |
| `--version`, `-V` · `--help`, `-h` | |

| Exit code | Meaning |
| --- | --- |
| `0` | answered |
| `69` | could not reach the daemon |
| `70` | the daemon answered with an error |
| `78` | wrong arguments, or no socket path |

## Status JSON

Send `{"command":"status"}` and a newline to the socket; one line of JSON comes
back and the connection closes. An error is `{"contract":1,"error":"…"}`.

```json
{
  "contract": 1,
  "version": "x.y.z",
  "apps": [
    {
      "name": "blog", "host": "blog.example.com", "state": "RUNNING",
      "active": 0, "pending": 0, "pid": 12971, "since_ms": 60000, "idle_ms": 3100,
      "error": null,
      "schedule": {
        "next_at": "2026-01-02T18:00:00Z",
        "last": { "due_at": "2026-01-01T18:00:00Z", "started_at": "2026-01-01T18:00:00Z", "result": "ok", "status": 200 }
      }
    }
  ],
  "last_reload": { "seq": 1, "at": "2026-01-01T00:00:00Z", "ok": true, "error": null }
}
```

- `contract` goes up only when a field is removed or changes meaning, and that is a
  major version.
- `state` is `SLEEPING`, `STARTING`, `RUNNING`, `STOPPING` or `FAILED`. An entry
  with `"state":"unreachable"` has only `name`, `host`, `state` and `error`.
- `pid`, `since_ms`, `idle_ms`, `error`, `schedule`, `schedule.last` and
  `last_reload` are `null` when there is nothing to say.
- `schedule.last.result` is `ok`, `start_failed`, `request_failed`, `skipped`, or
  `null` while it runs. `status` is the application's HTTP status, if it answered.
- `last_reload.seq` counts finished reloads, refused ones included, and starts over
  with the daemon. To learn the result of a `SIGHUP`, wait for it to rise.
- Times are UTC. **Ignore fields you do not know, accept new `state` and `result`
  values, and do not rely on the order of fields or applications.**

## Release files

A release has `nimwake-aarch64-linux-musl.tar.gz`, holding `nimwaked`, `nimwake` and
`BUILD_INFO`. `BUILD_INFO` has a `commit=` line with the commit the release tag
points to.

## Not promised

- Wording of logs, error messages and response bodies; the `nimwake status` table;
  the output of `SIGUSR1`.
- **WebSocket** — refused with `501` today. **Server-Sent Events, very large uploads
  and long-lived requests** — they pass through, but an open stream keeps the
  application awake.
- Performance figures, the benchmark tools, `--trace-json` and its output.
- The Rust crates as libraries, and the minimum Rust version.
- Backoff timing, memory eviction order, and anything under `.docs/`.

Authentication, TLS and rate limiting are out of scope, not missing. See
[SECURITY.md](SECURITY.md).
