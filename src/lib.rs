//! Collects Prometheus-compatible metrics and returns them as structured Rust values.
//!
//! ## Basics
//!
//! `metrics-collector-prometheus` is a [`metrics`]-compatible recorder that collects metrics and renders them in
//! Prometheus's text or protobuf exposition formats on demand. It does not expose an HTTP endpoint and it does not
//! push to a push gateway — callers are responsible for delivering the rendered output however they see fit.
//!
//! ## High-level features
//!
//! - ability to push histograms as either aggregated summaries or aggregated histograms, with configurable
//!   quantiles/buckets
//! - ability to control bucket configuration on a per-metric basis
//! - configurable global labels (applied to all metrics, overridden by metric's own labels if present)
//! - protobuf format support
//!
//! ## Behavior
//!
//! In general, interacting with the exporter should look and feel like interacting with any other implementation of a
//! Prometheus scrape endpoint or push gateway implementation, but there are some small caveats around metric naming.
//!
//! We strive to match both the Prometheus [data model] and follow the [exposition format] specification, but due to the
//! decoupled nature of [`metrics`][metrics], the exporter makes some specific trade-offs when ensuring compliance with
//! the specification when it comes to metric names and label keys.  Below is a matrix of scenarios where the exporter
//! will modify a metric name or label key:
//!
//! - metric name starts with, or contains, an invalid character: **replace character with underscore**
//! - label key starts with, or contains, an invalid character: **replace character with underscore**
//! - label key starts with two underscores: **add additional underscore** (three underscores total)
//!
//! This behavior may be confusing at first since [`metrics`][metrics] itself allows any valid UTF-8 string for a metric
//! name or label, but there is no way to report to the user that a metric name or label key is invalid only when using
//! the Prometheus exporter, so we must cope with these situations by replacing invalid characters at runtime.
//!
//! ## Usage
//!
//! Using the collector is straightforward:
//!
//! ```no_run
//! # use metrics_collector_prometheus::PrometheusCollectorBuilder;
//! // First, create a builder.
//! //
//! // The builder can configure many aspects of the recorder, such as adjusting how
//! // histograms will be reported, changing how long metrics can be idle before being
//! // removed, and more.
//! let builder = PrometheusCollectorBuilder::new();
//!
//! // Most users will want to "install" the recorder, which sets it as the global
//! // recorder for all `metrics` calls, and hands back a handle that can be used to
//! // generate Prometheus-formatted output on demand:
//! let handle = builder.install().expect("failed to install recorder");
//!
//! // Maybe you have a more complicated setup and want to combine recorders, or want
//! // to control exactly when and how the global recorder gets installed.. no problem!
//! // You can build the recorder directly and do with it as you please:
//! # let builder = PrometheusCollectorBuilder::new();
//! let recorder = builder.build();
//! ```
//!
//! ## Upkeep and maintenance
//!
//! This crate performs no maintenance on your behalf automatically: it spawns no background thread or
//! asynchronous task of its own during `build()` or `install()`. Some internal data structures, such as
//! histogram buckets, can grow over time and consume a large amount of memory if never pruned. Callers are
//! responsible for keeping a handle to the recorder ([`CollectorHandle`]) and calling the
//! [`run_upkeep`][CollectorHandle::run_upkeep] method at a regular interval to perform this maintenance —
//! either directly, or by handing the interval to [`spawn_upkeep`][CollectorHandle::spawn_upkeep], which
//! runs it on a dedicated `std::thread` until the returned [`UpkeepGuard`] is dropped or
//! [shut down](UpkeepGuard::shutdown).
//!
//! [metrics]: https://docs.rs/metrics/latest/metrics/
//! [data model]: https://prometheus.io/docs/concepts/data_model/
//! [exposition format]: https://prometheus.io/docs/instrumenting/exposition_formats/#text-based-format
#![deny(clippy::all)]
#![deny(clippy::pedantic)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::module_name_repetitions)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg), deny(rustdoc::broken_intra_doc_links))]
mod builder;
mod collector;
mod distribution;
mod error;
mod matcher;
mod native_histogram;
pub mod naming;
mod registry;
pub mod snapshot;
mod upkeep;

pub use self::builder::PrometheusCollectorBuilder;
pub use self::collector::{CollectorHandle, PrometheusCollector};
pub use self::error::BuildError;
pub use self::matcher::Matcher;
pub use self::native_histogram::NativeHistogramConfig;
pub use self::upkeep::UpkeepGuard;
