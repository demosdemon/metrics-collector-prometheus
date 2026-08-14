# metrics-collector-prometheus

Collects [`metrics`][metrics]-facade metrics — counters, gauges, summaries, classic
histograms, and Prometheus native histograms — and hands them back as owned, ordered,
optionally-serializable Rust values. It renders nothing.

Status: unreleased (`0.1.0`).

## What this crate is not

- **Not an exporter.** There is no Prometheus text exposition format and no protobuf
  encoder. `MetricSnapshot` is the product; turning it into bytes on a wire is left to
  the caller.
- **Not a transport.** No HTTP listener, no push gateway, no socket of any kind.
- **Not a runtime.** Building and installing the collector are synchronous and spawn
  nothing. The only background thread this crate can start is opt-in and explicit (see
  [Upkeep](#upkeep-and-ordering)).
- **Not API-compatible with [`metrics-exporter-prometheus`][upstream].** Migration is
  documented below, not automatic.

## Why this exists

Rust's Prometheus ecosystem tends to assume that *collecting* metrics and *serializing*
them to Prometheus's wire formats are the same act. `metrics-exporter-prometheus`'s
aggregation logic is genuinely good, but reaching it means depending on `hyper`,
`tokio`, `rustls`, and `prost`, and its output is a `String` or a `Vec<u8>`.

That is the wrong shape if you:

- already run an HTTP stack and want to serve metrics from your own router, without a
  second listener;
- forward metrics somewhere that is not Prometheus — OTLP, a log pipeline, a database, a
  test harness — and would otherwise have to parse Prometheus text back out of a string
  that was just serialized from structured data;
- want to assert on metric values in a test, not on substrings of scrape output.

`metrics-collector-prometheus` is a fork of `metrics-exporter-prometheus` that keeps the
collection and aggregation engine and discards every export path. It is not a competitor
to `metrics-exporter-prometheus` — it is the same engine with the transports removed and
its internal structured representation promoted to the public API.

## Quick start

```rust
use metrics_collector_prometheus::naming::{exposition_name, NamingOptions};
use metrics_collector_prometheus::snapshot::MetricKind;
use metrics_collector_prometheus::PrometheusCollectorBuilder;

// Installs the process-global `metrics::Recorder`. Call this once. `with_naming` is what
// makes `snapshot.naming` below carry Prometheus's `_total`/unit-suffix conventions --
// without it, the builder defaults to decorating nothing.
let handle = PrometheusCollectorBuilder::new()
    .with_naming(NamingOptions::prometheus())
    .install()
    .expect("failed to install collector");

metrics::counter!("http_requests", "route" => "/health").increment(1);

// Collect whenever you want a snapshot -- on a scrape, on a timer, in a test.
let snapshot = handle.collect();
let family = &snapshot.families[0];

// Names and labels are raw: no suffix has been added.
assert_eq!(family.name, "http_requests");

// Decorate on demand, only when you actually need Prometheus's naming rules. Take
// `kind_is_counter` from the family's actual kind and the options from `snapshot.naming` --
// never hardcode `true` or build a fresh `NamingOptions`, or a gauge copying this idiom
// would silently pick up a `_total` suffix it should never get.
assert_eq!(
    exposition_name(
        &family.name,
        family.unit,
        family.kind == MetricKind::Counter,
        &snapshot.naming,
    ),
    "http_requests_total",
);
```

Add `features = ["serde"]` to serialize a `MetricSnapshot` instead. Full API docs,
including the ordering guarantee and the upkeep contract, are on
[docs.rs][docs].

## Divergences from `metrics-exporter-prometheus`

Migrators hit these; the compiler only catches some of them.

| # | Divergence | Rationale |
|---|---|---|
| 1 | `MetricFamily::name` and `LabelPair`'s fields hold raw values; `exposition_*` helpers decorate on demand | Collection preserves information |
| 2 | `collect()` sorts families (by `(name, kind)`), metrics within a family (by sorted label vector), and labels within a metric (by key) | Upstream's structured path relied on `HashMap` iteration order |
| 3 | An unknown `serde` variant is a hard error; adding a field to an existing type is not a break | See the compatibility contract in the rustdoc on the `serde` feature |
| 4 | `Distribution`, `DistributionBuilder`, `LabelSet`, and the native-histogram accumulator are private | They were public upstream only because the exporter's rendering path needed them |
| 5 | Native histograms are first-class | Upstream's text exposition path skipped them entirely |
| 6 | `BuildError` carries 4 variants, not 8 | Five described transports that no longer exist here; one is new, for native histogram configuration |
| 7 | Upkeep is manual, with an opt-in `std::thread` helper | There is no runtime left to host a background task |
| 8 | `license = "MIT AND Apache-2.0"` retained, and the Apache-2.0 text is now actually shipped | The Apache-2.0 term covers code this fork retains, not just the deleted protobuf schema |
| 9 | No exposition, no transports | The point of the fork |
| 10 | `MetricKind` is read from configuration, not inferred by peeking at a sample | Keeps the type correct even for an empty family |
| 11 | A label key beginning with `__` gains a third underscore | Upstream's docs describe this; upstream's code never implemented it, and `__` is reserved by Prometheus |

## Migrating from `metrics-exporter-prometheus`

This crate is not a drop-in replacement. The renames and removals that matter most:

- `PrometheusBuilder` → [`PrometheusCollectorBuilder`][docs-builder];
  `PrometheusHandle` → [`CollectorHandle`][docs-handle];
  `PrometheusRecorder` → `PrometheusCollector`.
- `.build_recorder()` → `.build()`; `.install_recorder()` → `.install()`. Upstream's
  async `.build()` / `.install()` (which produced or spawned an HTTP-listener future)
  have no analogue — there is no HTTP listener to spawn.
- `handle.render()`, `.render_to_write()`, `.render_protobuf()`, and friends are gone.
  Call [`handle.collect()`][docs-collect] to get a `MetricSnapshot`, and encode it
  yourself (or with a downstream crate) if you need Prometheus text or protobuf output.
- `.with_recommended_naming()` and `.set_enable_unit_suffix(bool)` are replaced by
  `.with_naming(NamingOptions::prometheus())`, which sets both the counter suffix and
  the unit suffix at once, or a custom `NamingOptions` for anything in between.
- Upstream spawns an upkeep task on the Tokio runtime automatically during `build()`.
  There is no runtime here to spawn it on: call
  [`CollectorHandle::run_upkeep`][docs-upkeep] yourself, or use `spawn_upkeep(interval)`
  for a managed background thread.
- Every HTTP-listener and push-gateway configuration method (`with_http_listener`,
  allowlist, push-gateway endpoint, TLS config, …) is gone. There is no transport layer
  to configure.
- `BuildError` has 4 variants instead of 8 — see divergence #6 above.

## Upkeep and ordering

`collect()` drains buffered histogram samples as a side effect, so a process that
collects regularly needs nothing else. A process that collects rarely, or not at all,
should call `run_upkeep()` on its own schedule, or use `spawn_upkeep(interval)` for a
managed `std::thread`. Dropping the guard that `spawn_upkeep` returns **blocks** on a
thread join; see [`UpkeepGuard`][docs-guard]'s docs for the async-safe alternative.

`collect()` also guarantees a three-level sort — families, then metrics within a
family, then labels within a metric — so two snapshots of the same underlying state
compare equal. See the divergence table above and [`CollectorHandle::collect`][docs-collect]
for the full guarantee.

## Minimum supported Rust version

`1.71.1`, edition 2018, matching upstream's floor at fork time. See `Cargo.toml`.

## License and attribution

Dual-licensed, same as upstream: `MIT AND Apache-2.0`. Full texts in
[`LICENSE-MIT`](LICENSE-MIT) and [`LICENSE-APACHE`](LICENSE-APACHE); full attribution in
[`NOTICE`](NOTICE).

In short:

- This crate is a fork of `metrics-exporter-prometheus`, from the [`metrics`][metrics]
  project. It derives from upstream commit [`bf1729b`][fork-base], together with a
  structured-output change developed alongside this fork that was never merged
  upstream. Copyright (c) Toby Lawrence and the `metrics` contributors; licensed under
  MIT.
- Portions of the native histogram implementation — the bucket-bounds table and the
  span/delta encoder — are transcribed from [`prometheus/client_golang`][client-golang],
  which is licensed under Apache-2.0. That is why `LICENSE-APACHE` is shipped alongside
  `LICENSE-MIT`, rather than only the latter.

[metrics]: https://github.com/metrics-rs/metrics
[upstream]: https://docs.rs/metrics-exporter-prometheus
[fork-base]: https://github.com/metrics-rs/metrics/commit/bf1729badcde1f10dd1c7abeea5c26ac2a2153f2
[client-golang]: https://github.com/prometheus/client_golang
[docs]: https://docs.rs/metrics-collector-prometheus
[docs-builder]: https://docs.rs/metrics-collector-prometheus/latest/metrics_collector_prometheus/struct.PrometheusCollectorBuilder.html
[docs-handle]: https://docs.rs/metrics-collector-prometheus/latest/metrics_collector_prometheus/struct.CollectorHandle.html
[docs-collect]: https://docs.rs/metrics-collector-prometheus/latest/metrics_collector_prometheus/struct.CollectorHandle.html#method.collect
[docs-upkeep]: https://docs.rs/metrics-collector-prometheus/latest/metrics_collector_prometheus/struct.CollectorHandle.html#method.run_upkeep
[docs-guard]: https://docs.rs/metrics-collector-prometheus/latest/metrics_collector_prometheus/struct.UpkeepGuard.html
