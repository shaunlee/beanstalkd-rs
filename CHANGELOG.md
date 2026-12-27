# Changelog

All notable user-facing changes to beanstalkd-rs are recorded here. The
format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
the project uses [Semantic Versioning](https://semver.org/) (before 1.0, a
minor version may change behavior; such changes are called out here).

Release tags are `v<version>` and match the workspace version in
`Cargo.toml`. 0.5.0 is the first tagged release; the `vN` labels in
`docs/DESIGN.md` §10 are revisions of the design document, not releases.

## [Unreleased]

## [0.6.0] - 2026-12-27

Throughput with `-f0` and with pipelined commands. No protocol, binlog,
cluster or command line changes: 0.5.x binlogs and clusters upgrade with a
plain (rolling) restart, tested from 0.5.4.

### Changed

- `-f0` (`fsync = "always"`) commits as a group: connections waiting during
  one fsync share the next one. Every reply still waits until its change is
  on disk. On a disk that syncs about 4,000 times a second, 100 connections
  went from 4,254 to 122,580 operations per second and 1,000 connections
  from 4,206 to 366,322.
- Pipelined commands that arrive together run as one batch, with their
  replies in one write: 3.4 times the throughput at 100 connections with 16
  commands pipelined (1.3 times with `-b`). Not in cluster mode. If a client
  disconnects in the middle of a pipeline, more of its commands may have run
  than before (docs/COMPAT.md D15).

Workloads that use neither are as fast as before.

## [0.5.4] - 2026-12-22

Documentation, tests and a dependency update: no protocol, binlog, cluster
or command line changes, so every 0.5.x release is interchangeable and a
rolling upgrade between them is a plain restart.

### Changed

- serde_json is updated to 1.0.157 for RUSTSEC-2026-0649. beanstalkd-rs does
  not use the affected API (`RawValue`), so earlier 0.5.x releases are not
  exposed.
- serde (1.0.230) and pin-project-lite (0.2.19) replace versions their
  authors have yanked.

### Documentation

- The post-quantum key exchange (`X25519MLKEM768`) that TLS listeners and
  the cluster port already negotiate by default is now documented
  (`docs/OPERATIONS.md` section 4) and covered by tests.

## [0.5.3] - 2026-11-09

Container image changes: no protocol, binlog, cluster or command line
changes, so every 0.5.x release is interchangeable and a rolling upgrade
between them is a plain restart. Deployments that relied on the image's
`HEALTHCHECK` or on running a shell in the container need the changes
below.

### Changed

- **The container image is a static musl binary `FROM scratch`**: about
  6 MB compressed instead of 35 MB (Debian 13 slim), with throughput and
  latency within 2% of it on linux/amd64 and linux/arm64. musl's allocator
  returns freed memory to the kernel, so after a large backlog is drained
  the container's memory falls back to a few MB; with glibc it stayed at
  the peak. It still runs as uid 10001 with data in `/data`, so existing
  volumes work unchanged.
- **The image has no `HEALTHCHECK` and no shell**: probe `/healthz` and
  `/readyz` on the `[http]` listener from the orchestrator instead (see
  `docs/OPERATIONS.md` section 1.2). `docker exec` into the container no
  longer finds a shell or other tools.

## [0.5.2] - 2026-10-29

Logging, packaging and test changes: no protocol, binlog, cluster or
command line changes, so 0.5.0, 0.5.1 and 0.5.2 are interchangeable and a
rolling upgrade between them is a plain restart.

### Added

- **Container image on ghcr.io**: `ghcr.io/shaunlee/beanstalkd-rs`, the
  same image as `shonhen/beanstalkd-rs` on Docker Hub. A release tag now
  builds both architectures, smoke-tests each and pushes the image
  (`.github/workflows/image.yml`); it was pushed by hand before. 0.5.1 is
  available there as well.
- **PHP client in the smoke tests**: Pheanstalk 8, the client Laravel's
  beanstalkd queue driver uses, runs the full flow against the reference
  and beanstalkd-rs (plain, binlog and cluster) and the transcripts must be
  identical, like the Python and Go clients (`SMOKE_CLIENTS=php
  clients/run-smoke.sh`; in CI on every push).

### Changed

- **Startup and shutdown are logged at every level**: `beanstalkd-rs
  starting` (version, pid), `binlog replayed` (jobs recovered), `waiting
  for a leader` in cluster mode, `ready: accepting connections`
  (listeners, storage, startup time), the signal received and `shutdown
  complete` now appear with the default `warn` level too, so `docker logs`
  shows whether the server is up and whether it exited cleanly. They use
  the target `beanstalkd_rs::lifecycle`; the rest of `info` stays hidden
  by default.

### Fixed

- **`cargo binstall bstkd`**: the `bin-dir` in `[package.metadata.binstall]`
  named the directory holding the binary instead of the binary, so binstall
  fell back to compiling from source. Only the metadata is wrong and 0.5.1
  is immutable, so the fix first takes effect in this release.

## [0.5.1] - 2026-10-24

Packaging, documentation and dependency updates: no protocol, binlog,
cluster or command line changes, so 0.5.0 and 0.5.1 are interchangeable and
a rolling upgrade between them is a plain restart.

### Added

- **crates.io**: the server is published as the `bstkd` package
  (`cargo install bstkd`; the binary is still `beanstalkd-rs`), and
  `cargo binstall bstkd` installs it too. The package is `bstkd` because
  `beanstalkd-rs` on crates.io is
  an unrelated client library. The crates it builds on (`bstk-proto`,
  `bstk-engine`, `bstk-store`, `bstk-net`, `bstk-raft`, plus
  `bstk-engine-oracle`, the frozen engine its tests compare against) are
  published too, in dependency order, by `scripts/publish.sh`.
- **`scripts/demo.sh`**: a demo with no dependencies beyond bash, python3
  and curl. It runs a producer and a worker over the protocol, reads
  `/metrics`, sends SIGTERM and restarts on the same binlog to show that
  the jobs survived.
- **README**: a "Migrating from beanstalkd" section (the protocol and the
  command line are compatible; the binlog directory is not, plus the other
  behavior changes), "Is it ready?" (the test evidence) and "When
  something else fits better".
- crates.io metadata for every published crate (description, keywords,
  categories, README) and `[package.metadata.binstall]` for the server.

### Changed

- The server package is named `bstkd` instead of `bstk-server`. The binary,
  the release archives, the container image and the systemd unit are still
  `beanstalkd-rs`.
- Dependencies: rustls 0.23.46, rustls-webpki 0.103.16 and tokio 1.54.1,
  which fix RUSTSEC-2026-0346, -0347, -0382 and -0386.

## [0.5.0] - 2026-10-10

First release. A Rust reimplementation of
[beanstalkd](https://github.com/beanstalkd/beanstalkd) 1.13 that existing
clients can use unmodified.

### Added

- **Protocol compatibility**: every command, reply, error code and edge case
  of the beanstalkd text protocol, checked byte for byte against the
  reference server by differential tests and real clients (Python
  greenstalk, Go go-beanstalk). The few intentional differences are listed
  in [docs/COMPAT.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/COMPAT.md).
- **Reference command line**: `-l`, `-p`, `-z`, `-b`, `-f`, `-F`, `-s`,
  `-V`, `-v` with the reference's defaults; `--version` as an alias of `-v`.
  `-u` is rejected: run the server as the desired user (for example with the
  systemd unit in `packaging/systemd/`).
- **Write-ahead log** (`-b DIR`, `-f MS`, `-F`, `-s BYTES`): jobs survive
  restarts and crashes, and no reply is sent before its change reaches the
  log. The on-disk format is not the reference's: a reference binlog
  directory cannot be reused.
- **Graceful shutdown** on SIGTERM / SIGINT (syncs the log; the reference
  exits abruptly), and drain mode on SIGUSR1 as in the reference.
- **Configuration file** (`--config FILE`, TOML; `--check-config` validates
  it): several listeners, binlog, logging, HTTP and cluster settings. See
  [docs/beanstalkd-rs.example.toml](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/beanstalkd-rs.example.toml) and
  the ready-made files in [packaging/examples/](https://github.com/shaunlee/beanstalkd-rs/tree/main/packaging/examples).
- **TLS and mutual TLS** listeners, and an optional token authentication
  extension (`auth <token>`, needs client support) on TLS listeners, with
  limits on unauthenticated connections.
- **HTTP monitoring** (off by default): `/healthz`, `/readyz`, `/metrics`
  (Prometheus) and `/admin` (read-only JSON). Log lines carry ANSI colors
  only when stderr is a terminal.
- **Cluster mode** (`[cluster]`): 3 or 5 nodes replicate every job and
  connection through Raft over mutual TLS, keep serving through the loss of
  a minority of nodes, and look like one beanstalkd server to clients
  connected to any node. Bootstrap with `--cluster-init`
  (`cluster.initial_voters` chooses the first voters); `[[cluster.peer]]`
  lists seeds and address overrides. A node with an empty data directory
  rejoins against the current voters, one node at a time; a node whose id is
  not a member yet waits until it is added. See
  [docs/DESIGN.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/DESIGN.md)
  §8 and [docs/OPERATIONS.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/OPERATIONS.md).
- **Membership changes at runtime** with the `beanstalkd-rs cluster`
  operator command (`status`, `add`, `promote`, `remove`, `set-addr`) over
  the cluster port's authenticated admin channel (mTLS with the `bstk-admin`
  certificate from `scripts/mkcluster-certs.sh DIR admin`): grow from 1 to 3
  or 3 to 5 nodes, shrink, replace a node or disk, remove the leader, change
  an address, while the cluster serves. Guardrails: one voter added or
  removed per change, only a caught-up learner is promoted, node ids are
  never reused, fewer than 3 voters or a plaintext address off loopback only
  when forced. A removed node stops by itself (exit status 11) once a
  majority of the remaining voters confirm its removal; a node whose Raft
  core stops on a fatal error exits with status 21 so that the service
  manager restarts it.
- **Membership metrics** on `/metrics` and `/admin` (voters, learners,
  members, joint state, learner lag, joining and rejoining phases); cluster
  `/readyz` is 503 on a node that is isolated, not a member, or still
  starting.
- **Operations guide**
  ([docs/OPERATIONS.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/OPERATIONS.md)):
  install, configuration, persistence, security, cluster bootstrap, node
  loss and rejoin, membership runbooks, CA rotation, backup and restore,
  upgrades, monitoring and alerts, troubleshooting.
- **Performance**: 1.2–1.4× the reference's throughput at 10 and 100
  connections with 10–24% less CPU per operation, 2.2× with a binlog at 100
  connections; a 3-node cluster serves about 316k operations per second
  through the leader (tmpfs, Linux on an Apple M6). Worker threads are
  tunable with `--threads` / `server.threads`. See
  [docs/BENCH.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/BENCH.md).
- **Packaging**: release archives for Linux (x86_64, aarch64; glibc 2.34
  or newer, or fully static with musl) and macOS (aarch64) with SHA-256
  checksums, a container image (`Dockerfile`), a hardened systemd unit
  (`RestartPreventExitStatus=10 11`), example configurations
  ([packaging/](https://github.com/shaunlee/beanstalkd-rs/tree/main/packaging))
  and `scripts/mkcluster-certs.sh` for a cluster CA and node certificates.

[Unreleased]: https://github.com/shaunlee/beanstalkd-rs/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/shaunlee/beanstalkd-rs/compare/v0.5.4...v0.6.0
[0.5.4]: https://github.com/shaunlee/beanstalkd-rs/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/shaunlee/beanstalkd-rs/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/shaunlee/beanstalkd-rs/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/shaunlee/beanstalkd-rs/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/shaunlee/beanstalkd-rs/releases/tag/v0.5.0
