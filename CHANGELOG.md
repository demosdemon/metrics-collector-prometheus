# Changelog

## 0.1.0 — unreleased

Initial release.

`metrics-collector-prometheus` is a fork of `metrics-exporter-prometheus` 0.18.3. It
derives from `metrics-rs/metrics@bf1729b`, together with a structured-output change
developed alongside this fork that was never merged upstream. It retains the metric
collection and aggregation machinery and removes every export path: the text
exposition format, the protobuf encoder, the HTTP listener, and the push gateway.

Because the fork changes what the crate is for, this changelog starts fresh rather than
continuing upstream's. See the README for the full list of behavioral divergences and
migration notes.
