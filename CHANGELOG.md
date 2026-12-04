# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Versions follow CalVer: `vYYYY.M.PATCH` (year, non-zero-padded month, and a patch number that
resets to `0` at the start of each new year/month). `v0.1.0` was released under the project's
original SemVer scheme, before this switch; every version from `v2026.9.0` onward is CalVer.

## [Unreleased]

## [2026.12.4] - 2026-12-04

### Changed

- The default of `timeouts.data_idle_timeout_secs` is now 300 (was 60), so that devices on mobile
  networks can sit out a longer loss of coverage mid-upload. A data connection that has really
  died also holds its PASV port and connection slots that much longer; set it back to 60 if that
  matters more. Deployments that set the value explicitly are unaffected.

### Fixed

- Uploads lasting longer than `timeouts.data_idle_timeout_secs` (then 60 by default) were cut off even
  while data was still flowing, logged as `data connection idle timeout` with `side=backend`: the
  backend-to-client direction, which is naturally silent during a `STOR`, had its own idle timer.
  That timer now starts only after the upload direction finishes. A client that goes quiet
  mid-upload is reported as `side=client`, and a backend that stops receiving, or never closes
  after the upload, as `side=backend`. If you raised the timeout to work around this, you can
  drop that setting.

## [2026.12.3] - 2026-12-02

### Changed

- JSON logs (`GATEWAY_LOG_FORMAT=json`) no longer carry the `spans` array. The gateway has one,
  never-nested `session` span, so `spans` only repeated `span` on every line. Read the session's
  fields (`session_id`, `client_ip`, `source_ip`, ...) from `span`; any query or metric filter
  that used `spans` needs to switch to it. Text-format logs are unchanged.

## [2026.12.2] - 2026-12-02

### Added

- The `upload failed: data relay error` log line now carries `side=client|backend`, the end of
  the transfer the error came from (a client that reset the connection or went quiet, versus a
  backend write failure). It stays at WARN.
- New metrics: `ftp_gateway_client_disconnects_total` (control sessions ended by the client
  going away) and `ftp_gateway_upload_data_errors_total{side="client"|"backend"}`. The
  [CloudWatch sample](samples/cloudwatch_metrics.py) publishes both, and its README says which to
  alarm on.

## [2026.12.1] - 2026-12-02

### Changed

- The `filename_log` field on upload log lines now carries the file's full path as the client
  sees it (e.g. `foo/bar/20261202/182139.log`) instead of just the `STOR`
  argument. The gateway tracks the working directory from the `CWD` commands the backend
  accepted; a path stays relative (no leading `/`) unless the client used an absolute `CWD`.

## [2026.12.0] - 2026-12-01

### Changed

- The `Dockerfile` builder image moved from `rust:1.100.0-bookworm` to `rust:1.100.1-bookworm`,
  now that the official image exists, so it matches `rust-toolchain.toml` again. No behavior
  change.

## [2026.11.2] - 2026-11-30

v2026.11.1 was never released: its image build failed (see the Rust toolchain entry below) and
its tag was removed. Its changes are part of this release.

### Added

- `timeouts.shutdown_timeout_secs` / `GATEWAY_SHUTDOWN_TIMEOUT_SECS` (default `30`) sets how long
  the gateway drains in-flight sessions after SIGTERM/SIGINT; it was a fixed 30s.

### Changed

- Graceful shutdown now suits replacing the container with `docker compose up -d`: the listening
  socket is closed as soon as the signal arrives (new connections are refused instead of waiting
  in the backlog until the process exits), and idle sessions are ended at once with
  `421 Service shutting down` instead of holding up the drain until its timeout. A session in the
  middle of a command, such as an upload, still finishes it first.
- `samples/docker-compose.transfer-family.yml` and the README's EC2 example set
  `stop_grace_period: 45s`. Docker's default stop timeout is 10s, which killed the gateway before
  the 30s drain could finish; keep it above `shutdown_timeout_secs`.
- The pinned Rust toolchain in `rust-toolchain.toml` moved from 1.100.0 to 1.100.1. The
  `Dockerfile` builder image stays on `rust:1.100.0-bookworm`, because the official `rust` image
  has no `1.100.1` tag yet (building from it failed with "not found"); it is not affected by
  `rust-toolchain.toml`, which the `Dockerfile` does not copy. Move the `Dockerfile` forward once
  the official `1.100.1` image exists. No behavior change.

## [2026.11.0] - 2026-11-13

### Added

- `.cargo/config.toml` sets `registry.global-min-publish-age = "3 days"` (stable in Cargo 1.100),
  so dependency resolution (`cargo update`, new lockfile entries) skips crate versions published
  less than 3 days ago. The `Dockerfile` copies `.cargo/` too, so the image build honors it if it
  ever has to re-resolve; with an in-sync `Cargo.lock` the locked versions are used as before.
- A `cargo audit` workflow (`.github/workflows/audit.yml`) checks `Cargo.lock` against the RustSec
  advisory database on changes to the manifests and weekly. Vulnerabilities fail it; warnings such
  as `unsafe-libyaml` being unmaintained (pulled in by `serde_yaml`) do not.

### Changed

- Updated all dependencies in `Cargo.lock`. This fixes RUSTSEC-2026-0346 to -0349 (`rustls`
  0.23.46), RUSTSEC-2026-0382 (`rustls-webpki` 0.103.16), RUSTSEC-2026-0381 (`webpki-roots`
  1.0.11) and the RUSTSEC-2026-0386 `tokio` warning (1.54.1).
- The pinned Rust toolchain moved from 1.98.1 to 1.100.0 (`rust-toolchain.toml` and the
  `Dockerfile` builder image). No behavior change.
- The saturating counter helper uses `AtomicU64::try_update` in place of `fetch_update`, which
  1.99 deprecates.
- `samples/docker-compose.transfer-family.yml` now pins image tag `2026.11.0` (it still pointed
  at `2026.10.2`). It is updated together with each release from now on.

## [2026.10.4] - 2026-10-09

### Changed

- The gateway now opens data connections to a backend with `EPSV` first (`PASV` only if the
  backend rejects `EPSV` with a `5xx` reply). `EPSV`'s reply carries only a port, and the gateway
  connects to the address of its control connection, so a backend cannot send it to a wrong
  address. `limits.backend_passive_mode: pasv` (`GATEWAY_BACKEND_PASSIVE_MODE`) restores the old
  behavior of sending only `PASV`. What clients send the gateway is unchanged.

### Added

- `limits.backend_pasv_fallback_to_control_ip` (`GATEWAY_BACKEND_PASV_FALLBACK_TO_CONTROL_IP`,
  **on by default**): when a backend's `PASV` reply names `0.0.0.0` -- vsftpd does when it cannot
  work out its own address, e.g. with `listen_ipv6=YES` -- the gateway connects to the data port
  at the address its control connection goes to, as most FTP clients do, and logs a warning.
  Before, such a reply made every upload fail with `Connection refused`, because `0.0.0.0` reaches
  the gateway's own host. Set it to `false` to take the reply literally.

## [2026.10.3] - 2026-10-09

### Changed

- With `RUST_LOG=debug`, the backend's reply to the gateway's `PASV` is now logged
  (`backend PASV reply`, with the raw reply line and the address the gateway will connect to).
- The error logged when the gateway cannot connect to the backend's data port now names the
  address (`failed to connect to backend data port 10.0.0.5:30000: ...`), so a backend that
  announces an unreachable address can be spotted without debug logging.

## [2026.10.2] - 2026-10-06

### Fixed

- With `backend_tls`, every session shared one TLS resumption store, so a data connection could
  resume a ticket another session's control connection had left there, and a new session's
  control connection would resume a stranger's session. Backends that require a data connection
  to resume *its own* control connection's session (vsftpd's `require_ssl_reuse`, for one) could
  refuse such a transfer. Each session now has a resumption store of its own, shared only by its
  control and data connections and dropped with the session. A session can make many uploads on
  one store (tested with a dozen in a row on TLS 1.3 and 1.2); if a backend sends too few TLS 1.3
  tickets for that, `backend_tls.max_version: "1.2"` avoids the limit.
- With `backend_source` rotation, an address the OS reports under an alias label (`ens5:1`, as
  produced by `ip addr add ... label ens5:1` or a legacy `ifcfg-ens5:1` secondary-IP alias) was
  not matched by `include_interfaces: [ens5]`, and `exclude_interfaces: [ens5]` did not drop
  it. Aliases now belong to their interface for include/exclude and for the built-in
  virtual-interface skip (`docker0:1`, `lo:1`, ...); a pattern naming the alias itself
  (`ens5:1`, `ens5:*`) still singles it out.

### Changed

- README: how to use one ENI with several secondary private IPs as the sources — the simplest
  EC2 setup — including that the addresses must be configured in the OS, not only assigned to
  the ENI.

## [2026.10.1] - 2026-10-06

### Added

- More metrics on `/metrics`: `ftp_gateway_uploads_started_total`, `_completed_total` and
  `_failed_total`; `ftp_gateway_backend_pasv_failures_total`,
  `ftp_gateway_backend_data_connection_failures_total`, `ftp_gateway_backend_timeouts_total`,
  `ftp_gateway_data_connections_rejected_total`, `ftp_gateway_session_idle_timeouts_total` and
  `ftp_gateway_pasv_ports_capacity`; and, with source rotation on, per-source series
  (`ftp_gateway_backend_source_unhealthy`, `..._transfers_active`, `..._transfers_capacity`,
  `..._transfers_total`, `..._slot_timeouts_total`) showing whether a source address has reached
  the backend's concurrency limit.

### Security

- A client's data connection is now only accepted from the same IP address as its control
  connection (`limits.require_data_ip_match`, **on by default**; `GATEWAY_REQUIRE_DATA_IP_MATCH`).
  The PASV port the gateway announces is open to the whole network until the client connects to
  it, so previously any host that reached the port first became the data connection for that
  client's upload — its bytes stored under the real client's filename. Connections from other
  addresses are closed and logged, and the gateway keeps waiting for the real one. **Upgrade
  note:** devices whose control and data connections leave from different addresses (some
  carrier-grade NAT pools) are refused with the default; set the option to `false` for them. It
  does nothing behind a load balancer that does not preserve the client IP.

### Fixed

- A backend that stopped answering `PASV` could hold a gateway session, the PASV port and (with
  source rotation) the source-address slot forever, because the reply was awaited without any
  timeout, line-length limit, or a timeout on connecting to the data port it announced. The reply
  now gets `timeouts.command_timeout_secs` and the `limits.max_command_line_bytes` cap, and the
  data port connection `timeouts.connection_timeout_secs`.

### Changed

- When the backend's `PASV` reply does not arrive, is cut off, or is overlong, or the backend
  closes its control connection, the session now ends with `421` instead of answering the
  upload with `425` and carrying on: the backend connection can no longer be trusted to be in
  step with the commands sent, since a late reply would be read as the answer to the next one.
  (A complete reply that is not a PASV address, or a data port that cannot be reached, still
  fails only that upload with `425`.)

## [2026.10.0] - 2026-10-06

### Added

- Optional Explicit FTPS (RFC 4217) between the gateway and the backends:
  `backend_tls.mode: explicit` (`GATEWAY_BACKEND_TLS=explicit`) makes the gateway negotiate
  `AUTH TLS` / `PBSZ 0` / `PROT P` with each backend, encrypting both the control and data
  connections, while clients keep speaking plain FTP. Supports a private CA
  (`backend_tls.ca_file`), a certificate name override (`backend_tls.server_name`), and pinning
  TLS 1.2 (`backend_tls.max_version`). Data connections resume the control connection's TLS
  session for backends that require session reuse. Fails closed: a backend that can't complete
  the negotiation ends the session with `421`, never falling back to plain FTP. Off by default;
  existing deployments are unaffected.
- Optional source-address rotation for backend connections, for backends that serve data
  connections from a tiny port range (AWS Transfer Family: 8192–8200): with
  `backend_source.mode: rotate` (`GATEWAY_BACKEND_SOURCE=rotate`) the gateway connects to
  backends from each local IPv4 address in turn instead of the one the OS picks. A session keeps
  one source for its control and data connections; per backend, new sessions move on to the
  next source after as many data connections as the backend's data port range holds, and at most
  that many transfers run at once per source address (extra uploads wait, then get `425`).
  Sources are chosen with `backend_source.include_interfaces` / `exclude_interfaces` (wildcards
  allowed; by default every address except loopback, link-local and virtual interfaces),
  re-listed every `refresh_secs`, and a source that fails to connect is skipped for 60 seconds.
  Off by default; existing deployments are unaffected.
- A per-backend data port range, `backends[].passive_ports` (`GATEWAY_BACKENDS` entries accept
  `host:port@first:last`), default `8192:8200`. Only its size is used, and only with source
  rotation on.

## [2026.9.5] - 2026-09-16

### Changed

- Backend connections now resolve DNS through a 30-second cache instead of on every new
  session, and enable `TCP_NODELAY` on both the client and backend control connections to avoid
  Nagle-induced latency on their frequent small command/reply round trips.
- The client-to-backend data relay buffer grew from 8 KiB to 64 KiB, and its idle-timeout
  tracking switched from re-arming a timer on every read to a single timer reset on progress,
  cutting per-chunk overhead during uploads.
- PASV/EPSV port allocation now starts its search for a free port where the previous allocation
  left off, instead of always rescanning from the start of the configured range, keeping
  allocation cost low under a busy port pool.

## [2026.9.4] - 2026-09-14

### Added

- `GET /metrics` HTTP endpoint in Prometheus text exposition format, exposing
  `ftp_gateway_sessions_active`, `ftp_gateway_uploads_active`, `ftp_gateway_pasv_ports_active`,
  `ftp_gateway_sessions_total`, `ftp_gateway_upload_bytes_total`, and
  `ftp_gateway_connections_rejected_total`. Opt-in via `metrics.port` / `GATEWAY_METRICS_PORT`,
  on a separate TCP port from the FTP listener, bound to loopback by default
  (`metrics.address` / `GATEWAY_METRICS_ADDRESS`).

### Security

- The metrics HTTP responder bounds request-line and header sizes, applies a read timeout
  against slowloris-style clients, serves exactly one request per connection, and never panics
  on malformed input. All `*_total` counters use saturating addition so they hold at `u64::MAX`
  under sustained load instead of wrapping.

## [2026.9.3] - 2026-09-14

### Added

- `MKD` support, so clients like `curl --ftp-create-dirs` can create the directories a `STOR`
  path implies (it `CWD`s into each path component, `MKD` + retries `CWD` on a `550`, then
  `STOR`s the bare filename).

### Security

- Unrecognized commands (`RETR`, `DELE`, `LIST`, etc.) are now rejected with `502` instead of
  being forwarded to the Backend. Previously any command not special-cased for
  `PASV`/`EPSV`/`STOR` was relayed verbatim regardless of whether the Gateway recognized it;
  only the commands PROJECT_SECURITY.md section 2 lists as supported are now ever forwarded.

## [2026.9.2] - 2026-09-14

### Security

- The control-line reader now rejects any command whose argument still contains an embedded CR
  or LF after the trailing line terminator is stripped, responding `501` instead of forwarding
  it. Previously such a line was relayed to the Backend verbatim, so a crafted argument (e.g. a
  `STOR` filename) could smuggle a second command past the Backend (PROJECT_SECURITY.md section
  4).

## [2026.9.1] - 2026-09-13

### Added

- `limits.max_connections_per_ip` / `GATEWAY_MAX_CONNECTIONS_PER_IP` config option (default
  `10`): caps how many concurrent connections a single client IP may hold open, so one
  misbehaving or malicious source can't exhaust file descriptors/memory on its own. `0` disables
  the check.

## [2026.9.0] - 2026-09-13

### Added

- Per-session `session_id` and `client_ip` log fields, so every log line for one client
  connection can be grouped and filtered independently of its ephemeral source port.
- `limits.max_command_line_bytes` / `GATEWAY_MAX_COMMAND_LINE_BYTES` config option: caps how much
  a single control line (client command or backend reply) can grow before a terminating newline,
  closing an unbounded-memory-growth vector for a peer that never sends one.
- CI now runs a real Docker Compose integration test (gateway + 3 real FTP backends) alongside
  the existing `cargo test` suite.

### Changed

- Raw per-command logging (`received command`) moved from INFO to DEBUG to reduce log volume
  (and log-processor ingestion cost) for normal operation.
- Versioning policy switched from SemVer to CalVer (`vYYYY.M.PATCH`); this is the first CalVer
  release.

### Security

- Control characters in client-supplied strings (filenames, command arguments) are now escaped
  before being written to the human-readable text log format, preventing log/terminal injection
  via a crafted filename.

## [0.1.0] - 2026-09-13

### Added

- Minimal FTP gateway relaying `USER`/`PASS`/`SYST`/`TYPE`/`PWD`/`CWD`/`PASV`/`EPSV`/`STOR`/
  `QUIT`/`NOOP` from IoT clients to a backend FTP server (IPv4, passive mode only).
- Real PASV/EPSV data port allocation from a configurable port range, with bidirectional TCP
  relay to the backend's own passive data connection.
- Round-robin backend selection; a session's control connection and any PASV/EPSV data
  connections always stay on the same backend for the session's lifetime.
- Configuration layered as defaults -> YAML file -> environment variables, with environment
  variables taking highest priority.
- Configurable timeouts: backend connect, control-connection idle, backend command response,
  and data-connection idle (inactivity-based, not a total-transfer-time cap).
- Graceful shutdown on SIGTERM/SIGINT: stop accepting new connections, drain in-flight sessions.
- Structured logging via `tracing`, with client disconnects logged at INFO and backend
  failures/timeouts at WARN, upload duration and byte count on every transfer, and FTP passwords
  always redacted. Optional JSON output (`GATEWAY_LOG_FORMAT=json`) for log processors such as
  AWS CloudWatch Logs Insights.
- Docker multi-stage build (`rust:bookworm` -> `distroless/cc`) and a `docker-compose.yml` local
  test environment with real FTP backends.

[Unreleased]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.12.0...HEAD
[2026.12.0]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.11.2...v2026.12.0
[2026.11.2]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.11.0...v2026.11.2
[2026.11.0]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.10.4...v2026.11.0
[2026.10.4]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.10.3...v2026.10.4
[2026.10.3]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.10.2...v2026.10.3
[2026.10.2]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.10.1...v2026.10.2
[2026.10.1]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.10.0...v2026.10.1
[2026.10.0]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.9.5...v2026.10.0
[2026.9.5]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.9.4...v2026.9.5
[2026.9.4]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.9.3...v2026.9.4
[2026.9.3]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.9.2...v2026.9.3
[2026.9.2]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.9.1...v2026.9.2
[2026.9.1]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v2026.9.0...v2026.9.1
[2026.9.0]: https://github.com/higanworks/iot-ftp-upload-gateway/compare/v0.1.0...v2026.9.0
[0.1.0]: https://github.com/higanworks/iot-ftp-upload-gateway/releases/tag/v0.1.0
