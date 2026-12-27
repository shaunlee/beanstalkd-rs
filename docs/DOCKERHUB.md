# beanstalkd-rs

A drop-in replacement for [beanstalkd](https://github.com/beanstalkd/beanstalkd), the simple work queue, written in Rust. It speaks the beanstalkd protocol byte for byte, so existing clients work unmodified; it is faster with many connections, adds TLS and monitoring, and can replicate the queue across a 3- or 5-node Raft cluster.

Source, documentation and release archives: https://github.com/shaunlee/beanstalkd-rs

## Tags

- `latest`: the newest release
- `<major>.<minor>`, such as `0.6`: the newest release of that line
- `<version>`, such as `0.6.0`: one release ([changelog](https://github.com/shaunlee/beanstalkd-rs/blob/main/CHANGELOG.md))

Every tag is built for linux/amd64 and linux/arm64. The same image is on the GitHub Container Registry as `ghcr.io/shaunlee/beanstalkd-rs`.

## Usage

In memory:

```sh
docker run -d -p 11300:11300 shonhen/beanstalkd-rs
```

With a write-ahead log in a volume:

```sh
docker run -d --init -p 11300:11300 -v bstk-data:/data \
    shonhen/beanstalkd-rs -l 0.0.0.0 -p 11300 -b /data
```

With a configuration file (TLS listeners, HTTP monitoring, cluster mode):

```sh
docker run -d --init -p 11300:11300 \
    -v "$PWD/etc:/etc/beanstalkd-rs:ro" -v bstk-data:/data \
    shonhen/beanstalkd-rs --config /etc/beanstalkd-rs/config.toml
```

Arguments replace the default command (`-l 0.0.0.0 -p 11300`), so repeat `-l` / `-p` when adding flags. The server runs as the non-root uid 10001, keeps its data in `/data`, exposes 11300 and stops gracefully on SIGTERM. Run cluster nodes with `--restart on-failure`.

The image is a static binary `FROM scratch`, about 6 MB compressed, with no shell. It therefore has no `HEALTHCHECK`: enable the `[http]` listener and probe `/healthz` and `/readyz` from the orchestrator.

Every configuration key: [beanstalkd-rs.example.toml](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/beanstalkd-rs.example.toml). Operations guide (clusters, TLS, backups, upgrades, monitoring): [OPERATIONS.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/OPERATIONS.md).

## Performance

Against beanstalkd on Linux: 1.2–1.4× the throughput at 10 and 100 connections with 15–22% less CPU per operation. At 100 connections, 2.2× with a binlog, 4.5× with 16 commands pipelined, and 30× with an fsync on every write (`-f0`; depends on the disk). It is slightly slower at one connection (0.96×) and with a binlog at 10 connections (0.88×). Details in [BENCH.md](https://github.com/shaunlee/beanstalkd-rs/blob/main/docs/BENCH.md).

## License

MIT
