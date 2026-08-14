# Contributing

## Building and testing

```bash
cargo test --all-features
cargo test --no-default-features
cargo clippy --all-features --all-targets -- -D warnings
cargo fmt --all --check
```

CI (`.github/workflows/ci.yml`) runs the same checks, plus `cargo doc
--no-deps --all-features` with `RUSTDOCFLAGS=-D warnings`, `cargo check` on
the declared `rust-version` (1.71.1), `cargo machete`, and
`cargo semver-checks`. Match the crate's declared `rust-version` to the MSRV
job's pinned toolchain if either one changes — they must stay consistent.

`cargo fmt --all --check` runs against this fork's own `rustfmt.toml`, and is
clean on `main`. Run it before sending a change so it stays that way.

## Upstream sync process

This crate is a fork of `metrics-exporter-prometheus`
(<https://github.com/metrics-rs/metrics>), forked at commit
[`bf1729b`][fork-base]. It kept the collection and aggregation engine and
removed every export path (see the README's divergence table). Bug fixes to
the logic this fork retained can still apply here; nothing currently notices
when upstream makes one.

### What can receive upstream fixes

The `upstream` git remote points at `metrics-rs/metrics`. Six upstream files
cover the logic this fork kept:

| Upstream path | This fork's equivalent | What it covers |
|---|---|---|
| `metrics-exporter-prometheus/src/distribution.rs` | `src/distribution.rs` | Summary/classic-histogram accumulation |
| `metrics-exporter-prometheus/src/native_histogram.rs` | `src/native_histogram.rs` | Native histogram bucketing |
| `metrics-exporter-prometheus/src/registry.rs` | `src/registry.rs` | Metric registry and recorder wiring |
| `metrics-exporter-prometheus/src/formatting.rs` | `src/naming.rs` | Name/label/description sanitization (this fork dropped the exposition-line-writing half of `formatting.rs`; only the sanitization functions have a live counterpart) |
| `metrics-exporter-prometheus/src/recorder.rs` | `src/collector.rs` and `src/snapshot.rs` | `Inner::get_recent_metrics`, the idle-eviction loop, `drain_histograms_to_distributions`, and the `Recorder` impl carry over to `src/collector.rs` nearly verbatim. `render_to_write`'s three-way counters/gauges/distributions walk — resolving each family's help text, unit, and type before emitting per-metric output — is the direct ancestor of `build_snapshot`/`render_metric` in `src/snapshot.rs`, retargeted to build structured `MetricFamily`/`Metric` values instead of writing Prometheus text lines |
| `metrics-exporter-prometheus/src/common.rs` | `src/matcher.rs` and `src/collector.rs` | `Matcher` and `LabelSet::from_key_and_global`, both retained nearly verbatim. `LabelSet::from_key_and_global` is some of the most bug-prone retained logic, since it merges per-metric and global labels |

Fixes to protobuf encoding, the HTTP listener, or the push gateway
(`protobuf.rs` and the `exporter/` transport/listener modules) don't apply —
this fork has no code in those areas to receive them.

`src/snapshot.rs::make_buckets` is a deliberate exception to the table above:
it is *not* descended from `protobuf.rs`'s own `make_buckets`, even though
the two converge on the same output. Per `NOTICE`, it is an independent
transcription of `client_golang`'s Go implementation, so an upstream Rust fix
to `protobuf.rs::make_buckets` does not automatically apply to it — check a
`client_golang` fix and an upstream `protobuf.rs` fix against it separately.

### Why the comparison is manual, not scripted

This repository's history was rewritten with `git filter-repo` when the fork
was created, so **no upstream commit hash survives in this repository's
ancestry** — not even the fork-base commit itself. A comparison rooted at
`HEAD` (`git log HEAD..upstream/main -- <paths>`) will therefore always list
the *entire* history of a file, every time it's run, because `HEAD` and
`upstream/main` never share ancestry here. That command cannot be trusted as
a delta and must not be used for this check.

Upstream's paths are also prefixed `metrics-exporter-prometheus/`; this fork
puts the same files at the repository root. `git log`'s path filter needs the
upstream-side path, not this repo's.

Instead, track a **last-synced upstream commit** below and diff from that
fixed point, which upstream itself keeps in its own unrewritten history:

```bash
cd metrics-collector-prometheus
git fetch upstream
git log --oneline <last-synced-commit>..upstream/main -- \
    metrics-exporter-prometheus/src/distribution.rs \
    metrics-exporter-prometheus/src/native_histogram.rs \
    metrics-exporter-prometheus/src/registry.rs \
    metrics-exporter-prometheus/src/formatting.rs \
    metrics-exporter-prometheus/src/recorder.rs \
    metrics-exporter-prometheus/src/common.rs
```

Replace `<last-synced-commit>` with the value recorded in the sync log below.

### Process

Run the check **quarterly and before every release**:

1. `git fetch upstream`, then run the command above against the current
   `<last-synced-commit>`.
2. Triage every commit it lists. For each one, either port the fix (as its
   own commit, referencing the upstream commit it came from) or decide it
   doesn't apply.
3. Append an entry to the sync log below: the date, the upstream commit range
   considered, and — for anything **not** adopted — a one-line reason. A
   commit with no recorded reason is not considered triaged.
4. Update `<last-synced-commit>` to the upstream commit the check reached
   (usually `upstream/main`'s tip at the time), regardless of whether
   anything was adopted, so the next check starts from a known baseline
   instead of re-triaging the same history.

### Sync log

**Last-synced upstream commit:** [`bf1729b`][fork-base]

| Date | Range considered | Result |
|---|---|---|
| 2026-08-13 | fork base ([`bf1729b`][fork-base]) → `upstream/main` | `upstream/main` is still at `bf1729b` — the fork's base commit. No commits have landed upstream since the fork was taken, so there was nothing to triage. Verified with `git merge-base --is-ancestor bf1729badcde1f10dd1c7abeea5c26ac2a2153f2 upstream/main` (true) and by confirming `git rev-parse upstream/main` also resolves to `bf1729b`. |

[fork-base]: https://github.com/metrics-rs/metrics/commit/bf1729badcde1f10dd1c7abeea5c26ac2a2153f2
