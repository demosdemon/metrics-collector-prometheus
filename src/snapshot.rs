//! Format-agnostic structured representation of a Prometheus metrics snapshot.
//!
//! The types in this module mirror the Prometheus data model (metric families,
//! individual metrics with labels, and typed values) without being tied to a
//! specific wire format. This crate does not itself render text exposition or
//! protobuf output -- these types are the product. A caller who wants either wire
//! format encodes a [`MetricSnapshot`] into it. Obtain one via
//! [`CollectorHandle::collect`].
//!
//! [`CollectorHandle::collect`]: crate::CollectorHandle::collect

use crate::collector::{DescriptionReadHandle, LabelSet, Snapshot};
use crate::distribution::Distribution;
use crate::naming::sanitize_metric_name;
use crate::naming::NamingOptions;
use crate::native_histogram::NativeHistogram as NativeHistogramAccumulator;

/// Bridges `metrics::Unit`, which implements no serde traits, through its
/// string form. [`metrics::Unit::as_str`] and [`metrics::Unit::from_string`]
/// round-trip, so the wire representation is the unit's canonical name (e.g.
/// `"seconds"`) rather than a derived enum encoding.
#[cfg(feature = "serde")]
mod unit_serde {
    use metrics::Unit;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    // serde's `with = "unit_serde"` calling convention always passes a
    // reference to the field, so this can't take `Option<Unit>` by value or
    // `unit: Option<&Unit>` as clippy::pedantic would otherwise prefer.
    #[allow(clippy::ref_option, clippy::trivially_copy_pass_by_ref)]
    pub fn serialize<S: Serializer>(unit: &Option<Unit>, s: S) -> Result<S::Ok, S::Error> {
        unit.as_ref().map(Unit::as_str).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Unit>, D::Error> {
        let raw = Option::<String>::deserialize(d)?;
        match raw {
            None => Ok(None),
            Some(s) => Unit::from_string(&s)
                .map(Some)
                .ok_or_else(|| serde::de::Error::custom(format!("unknown unit: {s}"))),
        }
    }
}

/// An owned, ordered snapshot of every metric held by the collector.
///
/// # A sharp edge: the by-value `IntoIterator` takes `naming` with it
///
/// [`MetricSnapshot`]'s by-value [`IntoIterator`] impl moves the whole snapshot to build its
/// iterator, so a `for family in snapshot` loop moves `snapshot` -- including
/// [`naming`](Self::naming) -- before the loop body runs.
/// `naming::exposition_name(&family.name, family.unit, .., &snapshot.naming)` cannot be called
/// from inside that loop: `snapshot` is already gone.
///
/// Iterate `&snapshot` instead -- the `&MetricSnapshot` impl below borrows and yields
/// `&MetricFamily`, leaving `snapshot.naming` reachable for the whole loop:
///
/// ```
/// use metrics_collector_prometheus::naming::exposition_name;
/// use metrics_collector_prometheus::snapshot::{MetricKind, MetricSnapshot};
///
/// fn decorated_names(snapshot: &MetricSnapshot) -> Vec<String> {
///     let mut names = Vec::new();
///     for family in snapshot {
///         names.push(exposition_name(
///             &family.name,
///             family.unit,
///             family.kind == MetricKind::Counter,
///             &snapshot.naming,
///         ));
///     }
///     names
/// }
/// ```
///
/// Or clone `naming` out before the loop, if consuming the families by value is what's
/// actually wanted.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct MetricSnapshot {
    /// The metric families, sorted by `(name, kind)`.
    ///
    /// `name` alone is **not** a unique key: the same name may be registered as
    /// more than one kind, in which case each appears as its own family. The
    /// obvious `families.into_iter().map(|f| (f.name, f)).collect::<HashMap<_,
    /// _>>()` silently drops one of them on collision. Key by `(name, kind)`
    /// instead, or, if only one kind is ever expected for a given name, assert
    /// on the count rather than indexing straight into a map.
    ///
    /// ```
    /// use metrics_collector_prometheus::PrometheusCollectorBuilder;
    ///
    /// let recorder = PrometheusCollectorBuilder::new().build();
    /// metrics::with_local_recorder(&recorder, || {
    ///     metrics::counter!("ambiguous").increment(1);
    ///     metrics::gauge!("ambiguous").set(1.0);
    /// });
    ///
    /// let snapshot = recorder.handle().collect();
    /// let matching: Vec<_> =
    ///     snapshot.families.iter().filter(|f| f.name == "ambiguous").collect();
    /// assert_eq!(matching.len(), 2, "name is not a unique key; kind disambiguates");
    /// ```
    pub families: Vec<MetricFamily>,
    /// The naming options configured on the builder, so exposition-time
    /// decoration does not require plumbing configuration separately.
    #[cfg_attr(feature = "serde", serde(default))]
    pub naming: NamingOptions,
}

impl MetricSnapshot {
    /// Creates a snapshot from already-ordered families.
    pub fn new(families: Vec<MetricFamily>, naming: NamingOptions) -> Self {
        Self { families, naming }
    }
}

impl std::ops::Deref for MetricSnapshot {
    type Target = [MetricFamily];
    fn deref(&self) -> &Self::Target {
        &self.families
    }
}

impl IntoIterator for MetricSnapshot {
    type Item = MetricFamily;
    type IntoIter = std::vec::IntoIter<MetricFamily>;
    fn into_iter(self) -> Self::IntoIter {
        self.families.into_iter()
    }
}

impl<'a> IntoIterator for &'a MetricSnapshot {
    type Item = &'a MetricFamily;
    type IntoIter = std::slice::Iter<'a, MetricFamily>;
    fn into_iter(self) -> Self::IntoIter {
        self.families.iter()
    }
}

/// A single label key-value pair attached to a metric sample.
///
/// `label` and `value` hold **raw** user data, exactly as recorded through the
/// `metrics` facade -- the same rawness contract as
/// [`MetricFamily::name`](MetricFamily::name). Nothing here replaces an invalid
/// character or escapes a quote. [`exposition_label`](Self::exposition_label) and
/// [`exposition_value`](Self::exposition_value) sanitize for Prometheus on
/// demand; a consumer targeting a different wire format uses the fields
/// directly and is never forced to undo Prometheus-specific escaping.
///
/// ```
/// use metrics_collector_prometheus::snapshot::LabelPair;
///
/// let pair = LabelPair::new("__reserved", "a\"b");
///
/// // Raw values are preserved -- this is the point.
/// assert_eq!(pair.label, "__reserved");
/// assert_eq!(pair.value, "a\"b");
///
/// // Sanitized on demand: a leading `__` gains a third underscore (Prometheus
/// // reserves that prefix for itself), and the quote is escaped.
/// assert_eq!(pair.exposition_label(), "___reserved");
/// assert_eq!(pair.exposition_value(), "a\\\"b");
/// ```
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct LabelPair {
    /// The label name (e.g. `"method"`).
    pub label: String,
    /// The label value (e.g. `"GET"`).
    pub value: String,
}

impl LabelPair {
    /// Creates a label key-value pair.
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self { label: label.into(), value: value.into() }
    }

    /// The label key with characters invalid in Prometheus replaced, and a
    /// leading `__` prefixed with a third underscore.
    ///
    /// Takes no [`NamingOptions`]: unlike
    /// suffixing, sanitization is not configurable — Prometheus either
    /// accepts a key or it does not.
    pub fn exposition_label(&self) -> String {
        crate::naming::exposition_label_key(&self.label)
    }

    /// The label value with backslashes, quotes, and newlines escaped.
    pub fn exposition_value(&self) -> String {
        crate::naming::sanitize_label_value(&self.value)
    }
}

/// The Prometheus metric type of a [`MetricFamily`].
///
/// Carried explicitly so the type is known even for an empty family, rather
/// than inferred from a sample. Mirrors `io.prometheus.client.MetricType`.
///
/// Variant declaration order is part of this type's public API: families sort
/// by `(name, kind)` via the derived [`Ord`], so reordering these variants
/// would silently change collection order for callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum MetricKind {
    /// A monotonically increasing counter.
    Counter,
    /// A gauge that can go up and down.
    Gauge,
    /// A client-side summary with pre-computed quantiles.
    Summary,
    /// A classic or native Prometheus histogram.
    Histogram,
}

/// A named group of metrics that share the same metric name, help text, and
/// value type — corresponding to a single Prometheus `MetricFamily`.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct MetricFamily {
    /// The metric name -- **raw**, with no unit suffix or counter suffix applied.
    ///
    /// Collector output always sanitizes this to be a valid Prometheus identifier before
    /// storing it here -- but that sanitization is a property of *collection*, not an
    /// invariant [`MetricFamily::new`](Self::new) enforces. A hand-built or deserialized
    /// `MetricFamily` can carry an unsanitized `name`, which is exactly why
    /// [`naming::exposition_name`](crate::naming::exposition_name) sanitizes on every call
    /// rather than trusting this field. Decoration -- the unit suffix, the counter suffix --
    /// is a separate, explicit step regardless. Call `exposition_name` with a
    /// [`NamingOptions`] to get the name Prometheus expects:
    ///
    /// ```
    /// use metrics::Unit;
    /// use metrics_collector_prometheus::naming::{exposition_name, NamingOptions};
    /// use metrics_collector_prometheus::snapshot::MetricKind;
    /// use metrics_collector_prometheus::PrometheusCollectorBuilder;
    ///
    /// let recorder =
    ///     PrometheusCollectorBuilder::new().with_naming(NamingOptions::prometheus()).build();
    /// metrics::with_local_recorder(&recorder, || {
    ///     metrics::describe_counter!("http_requests", Unit::Seconds, "");
    ///     metrics::counter!("http_requests").increment(1);
    /// });
    ///
    /// let snapshot = recorder.handle().collect();
    /// let family = &snapshot.families[0];
    ///
    /// assert_eq!(family.name, "http_requests");
    ///
    /// // `kind_is_counter` and the options come from the family and the snapshot itself --
    /// // never a hardcoded `true` or a freshly built `NamingOptions` -- or a gauge copying
    /// // this idiom would silently pick up a `_total` suffix it should never get.
    /// assert_eq!(
    ///     exposition_name(
    ///         &family.name,
    ///         family.unit,
    ///         family.kind == MetricKind::Counter,
    ///         &snapshot.naming,
    ///     ),
    ///     "http_requests_seconds_total",
    /// );
    /// ```
    ///
    /// A consumer targeting a different wire format uses this field directly.
    pub name: String,
    /// The `HELP` description, if one was registered.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub help: Option<String>,
    /// The registered unit, if one was provided at registration.
    #[cfg_attr(
        feature = "serde",
        serde(default, with = "unit_serde", skip_serializing_if = "Option::is_none")
    )]
    pub unit: Option<metrics::Unit>,
    /// The Prometheus metric type of this family.
    pub kind: MetricKind,
    /// The individual time-series samples within this family, each
    /// distinguished by its label set.
    pub metrics: Vec<Metric>,
}

impl MetricFamily {
    /// Creates an empty family. Set `help`, `unit`, and `metrics` afterward.
    pub fn new(name: impl Into<String>, kind: MetricKind) -> Self {
        Self { name: name.into(), help: None, unit: None, kind, metrics: Vec::new() }
    }
}

/// A single time-series sample: a set of labels and a typed value.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct Metric {
    /// Labels that identify this particular time series.
    pub labels: Vec<LabelPair>,
    /// The typed metric value.
    pub value: MetricValue,
}

impl Metric {
    /// Creates a metric sample from its labels and typed value.
    pub fn new(labels: Vec<LabelPair>, value: MetricValue) -> Self {
        Self { labels, value }
    }
}

/// The typed payload of a metric sample.
///
/// `#[non_exhaustive]`, so adding a variant is not a breaking change to code that
/// matches on it -- with a wildcard arm, which `#[non_exhaustive]` requires. It
/// is not a breaking change on the `serde` wire going forward either, but an
/// **older** reader encountering a variant it does not know about fails to
/// deserialize with a hard `unknown variant` error, rather than silently
/// dropping the sample:
///
/// ```
/// # #[cfg(feature = "serde")]
/// # fn demo() {
/// use metrics_collector_prometheus::snapshot::MetricValue;
///
/// let err = serde_json::from_str::<MetricValue>(r#"{"state_set":{"a":1}}"#).unwrap_err();
/// assert!(err.to_string().contains("unknown variant"), "got: {err}");
/// # }
/// # #[cfg(feature = "serde")]
/// # demo();
/// ```
///
/// A hard error was chosen deliberately over a `#[serde(other)]` fallback
/// variant: `#[serde(other)]` requires a unit variant, and every variant here
/// but one carries a payload, so a fallback would either fail anyway on the
/// variants that matter or serialize back out to content-free noise. Adding a
/// **field** to an existing variant's payload, by contrast, is safe in both
/// directions -- new fields are `#[serde(default)]`.
///
/// ## Self-describing formats only
///
/// [`Gauge`](Self::Gauge) and every other `f64` field reachable from this type encode a
/// non-finite value (`NaN`/`±Infinity`) as a string instead of a number, which requires a
/// self-describing wire format (JSON, YAML, CBOR) to deserialize. A non-self-describing binary
/// format -- `bincode`, `postcard`, compact `MessagePack` -- fails to deserialize a value of this
/// type, and serializing one *succeeds* while producing a stream whose per-value shape isn't
/// stable. See the `serde` feature section on the crate root for the full explanation.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum MetricValue {
    /// A monotonically increasing counter, stored as a raw `u64` count.
    Counter(u64),
    /// A gauge that can go up and down.
    ///
    /// Serializes through a bridge that encodes a non-finite value as a string -- see
    /// [`MetricValue`]'s "Self-describing formats only" section.
    Gauge(#[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))] f64),
    /// A client-side computed summary with pre-calculated quantiles.
    Summary(Summary),
    /// A classic Prometheus histogram with fixed upper-bound buckets.
    ClassicHistogram(ClassicHistogram),
    /// A Prometheus native (exponential) histogram with sparse bucket spans.
    NativeHistogram(NativeHistogram),
}

/// A single quantile measurement within a [`Summary`].
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct Quantile {
    /// The quantile rank in `[0.0, 1.0]` (e.g. `0.99` for the 99th percentile).
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub quantile: f64,
    /// The observed value at this quantile.
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub value: f64,
}

impl Quantile {
    /// Creates a quantile measurement.
    pub fn new(quantile: f64, value: f64) -> Self {
        Self { quantile, value }
    }
}

/// A Prometheus summary: pre-computed quantiles plus total count and sum.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct Summary {
    /// Total number of observations.
    pub sample_count: u64,
    /// Sum of all observed values.
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub sample_sum: f64,
    /// Pre-computed quantile values.
    pub quantiles: Vec<Quantile>,
}

impl Summary {
    /// Creates a summary from its count, sum, and quantiles.
    pub fn new(sample_count: u64, sample_sum: f64, quantiles: Vec<Quantile>) -> Self {
        Self { sample_count, sample_sum, quantiles }
    }
}

/// Bridges an `f64` that may be non-finite through a representation that
/// survives JSON.
///
/// JSON has no `Infinity`/`NaN` token, so `serde_json`'s default `f64`
/// encoding writes `null` for a non-finite value -- which then fails to
/// decode, because `f64`'s `Deserialize` rejects `null`. This is not a
/// hypothetical for [`Bucket::upper_bound`](Bucket::upper_bound): the final
/// bucket of every classic histogram this crate produces carries
/// [`f64::INFINITY`] by design.
///
/// It also is not confined to that one field. None of the other `f64`
/// fields this bridge is applied to are validated against non-finite input
/// on the write path: [`MetricValue::Gauge`] is set directly from a raw
/// bit pattern with no check, [`Summary::sample_sum`] and
/// [`ClassicHistogram::sample_sum`] accumulate with unchecked `+=`,
/// [`NativeHistogram::sample_sum`] filters `NaN` but not infinity, and
/// [`NativeHistogram::zero_threshold`] is only checked for `< 0.0`, which is
/// `false` for both `NaN` and infinity. Every one of these is applied here
/// for the same reason as `Bucket::upper_bound`: a `null` on the wire that
/// cannot decode back.
#[cfg(feature = "serde")]
mod extended_f64_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    // serde's `with = "extended_f64_serde"` calling convention always passes
    // a reference to the field, so this can't take `f64` by value as
    // clippy::pedantic would otherwise prefer.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub fn serialize<S: Serializer>(value: &f64, s: S) -> Result<S::Ok, S::Error> {
        if value.is_finite() {
            value.serialize(s)
        } else if value.is_nan() {
            "NaN".serialize(s)
        } else if value.is_sign_negative() {
            "-Infinity".serialize(s)
        } else {
            "Infinity".serialize(s)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Number(f64),
            Text(String),
        }
        match Repr::deserialize(d)? {
            Repr::Number(n) => Ok(n),
            Repr::Text(s) => match s.as_str() {
                "Infinity" => Ok(f64::INFINITY),
                "-Infinity" => Ok(f64::NEG_INFINITY),
                "NaN" => Ok(f64::NAN),
                other => Err(serde::de::Error::custom(format!("invalid float literal: {other}"))),
            },
        }
    }
}

/// A single bucket in a classic histogram.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct Bucket {
    /// Cumulative count of observations that fall at or below [`upper_bound`](Self::upper_bound).
    pub cumulative_count: u64,
    /// The inclusive upper bound of this bucket. The final bucket uses
    /// [`f64::INFINITY`] to represent the `+Inf` boundary.
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub upper_bound: f64,
}

impl Bucket {
    /// Creates a histogram bucket with the given cumulative count and upper bound.
    pub fn new(cumulative_count: u64, upper_bound: f64) -> Self {
        Self { cumulative_count, upper_bound }
    }
}

/// A classic (fixed-bucket) Prometheus histogram.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct ClassicHistogram {
    /// Total number of observations.
    pub sample_count: u64,
    /// Sum of all observed values.
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub sample_sum: f64,
    /// The histogram buckets, including the `+Inf` sentinel.
    pub buckets: Vec<Bucket>,
}

impl ClassicHistogram {
    /// Creates a classic histogram from its count, sum, and buckets.
    pub fn new(sample_count: u64, sample_sum: f64, buckets: Vec<Bucket>) -> Self {
        Self { sample_count, sample_sum, buckets }
    }
}

/// A contiguous run of populated buckets in a native histogram, encoded as an
/// offset from the previous span's end and a length.
///
/// See the [Prometheus native histogram design doc][nhd] for details.
///
/// [nhd]: https://docs.google.com/document/d/1cLNv3aufPZb3fNfaJgdCRBnkiEEMBufqCMm1Yj7LSEI
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct BucketSpan {
    /// Signed offset from the expected next bucket index to the start of this
    /// span.
    pub offset: i32,
    /// Number of consecutive populated buckets in this span.
    pub length: u32,
}

impl BucketSpan {
    /// Creates a bucket span with the given offset and length.
    pub fn new(offset: i32, length: u32) -> Self {
        Self { offset, length }
    }
}

/// A Prometheus native (exponential) histogram.
///
/// Native histograms use a logarithmic bucket scheme defined by a `schema`
/// exponent, with sparse encoding via [`BucketSpan`]s and delta-encoded counts.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub struct NativeHistogram {
    /// Total number of observations.
    pub sample_count: u64,
    /// Sum of all observed values.
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub sample_sum: f64,
    /// Observations with an absolute value at or below this threshold are
    /// counted in [`zero_count`](Self::zero_count) instead of a regular bucket.
    #[cfg_attr(feature = "serde", serde(with = "extended_f64_serde"))]
    pub zero_threshold: f64,
    /// The exponential schema controlling bucket boundaries (e.g. `3` for
    /// `2^(2^-3)` growth factor). Lower values produce wider buckets.
    pub schema: i32,
    /// Count of observations within the zero bucket.
    pub zero_count: u64,

    /// Spans describing contiguous runs of positive-value buckets.
    pub positive_spans: Vec<BucketSpan>,
    /// Delta-encoded counts for positive-value buckets (one per bucket across
    /// all positive spans).
    pub positive_deltas: Vec<i64>,

    /// Spans describing contiguous runs of negative-value buckets.
    pub negative_spans: Vec<BucketSpan>,
    /// Delta-encoded counts for negative-value buckets.
    pub negative_deltas: Vec<i64>,
}

impl NativeHistogram {
    /// Creates a native histogram with no buckets. Set the span, delta, and
    /// zero-bucket fields afterward.
    pub fn new(sample_count: u64, sample_sum: f64, schema: i32) -> Self {
        Self {
            sample_count,
            sample_sum,
            zero_threshold: 0.0,
            schema,
            zero_count: 0,
            positive_spans: Vec::new(),
            positive_deltas: Vec::new(),
            negative_spans: Vec::new(),
            negative_deltas: Vec::new(),
        }
    }
}

pub(crate) fn build_snapshot(
    snapshot: Snapshot,
    descriptions_rd: &DescriptionReadHandle,
    naming: NamingOptions,
    distribution_kind: impl Fn(&str) -> MetricKind,
) -> MetricSnapshot {
    let mut families = Vec::new();

    for (name, by_labels) in snapshot.counters {
        families.push(render_metric(
            &name,
            by_labels,
            descriptions_rd,
            MetricKind::Counter,
            MetricValue::Counter,
        ));
    }
    for (name, by_labels) in snapshot.gauges {
        families.push(render_metric(
            &name,
            by_labels,
            descriptions_rd,
            MetricKind::Gauge,
            MetricValue::Gauge,
        ));
    }
    for (name, by_labels) in snapshot.distributions {
        let kind = distribution_kind(&name);
        families.push(render_metric(
            &name,
            by_labels,
            descriptions_rd,
            kind,
            render_distribution_value,
        ));
    }

    // Level 3, then level 2 — the metric sort key is the sorted label vector,
    // so ordering depends on label content, not insertion order.
    for family in &mut families {
        for metric in &mut family.metrics {
            metric.labels.sort_by(|a, b| a.label.cmp(&b.label));
        }
        family.metrics.sort_by(|a, b| {
            a.labels
                .iter()
                .map(|l| (&l.label, &l.value))
                .cmp(b.labels.iter().map(|l| (&l.label, &l.value)))
        });
    }
    // Level 1.
    families.sort_by(|a, b| (&a.name, a.kind).cmp(&(&b.name, b.kind)));

    MetricSnapshot { families, naming }
}

fn get_help_and_unit(
    name: &str,
    descriptions_rd: &DescriptionReadHandle,
) -> (Option<String>, Option<metrics::Unit>) {
    match descriptions_rd.get_one(name).as_deref() {
        Some((desc, unit)) => {
            let help = Some(desc.clone().into_owned()).filter(|desc| !desc.is_empty());
            // `metrics::Unit` is `Copy`.
            (help, *unit)
        }
        None => (None, None),
    }
}

fn get_labels(labels: LabelSet) -> Vec<LabelPair> {
    labels.labels.into_iter().map(|(label, value)| LabelPair { label, value }).collect()
}

fn render_metric<T>(
    name: &str,
    by_labels: impl IntoIterator<Item = (LabelSet, T)>,
    descriptions_rd: &DescriptionReadHandle,
    kind: MetricKind,
    mut render_value: impl FnMut(T) -> MetricValue,
) -> MetricFamily {
    let (help, unit) = get_help_and_unit(name, descriptions_rd);
    MetricFamily {
        name: sanitize_metric_name(name),
        help,
        unit,
        kind,
        metrics: by_labels
            .into_iter()
            .map(|(labels, value)| Metric {
                labels: get_labels(labels),
                value: render_value(value),
            })
            .collect(),
    }
}

// Takes the value by move to match the FnMut signature render_metric expects.
#[allow(clippy::needless_pass_by_value)]
fn render_distribution_value(distribution: Distribution) -> MetricValue {
    match &distribution {
        Distribution::Summary(summary, quantiles, sum) => render_summary(summary, quantiles, *sum),
        Distribution::Histogram(histogram) => render_classic_histogram(histogram),
        Distribution::NativeHistogram(histogram) => render_native_histogram(histogram),
    }
}

fn render_summary(
    summary: &crate::distribution::RollingSummary,
    quantiles: &[metrics_util::Quantile],
    sum: f64,
) -> MetricValue {
    let snapshot = summary.snapshot(quanta::Instant::now());
    MetricValue::Summary(Summary {
        sample_count: summary.count() as u64,
        sample_sum: sum,
        quantiles: quantiles
            .iter()
            .map(|q| Quantile {
                quantile: q.value(),
                value: snapshot.quantile(q.value()).unwrap_or(0.0),
            })
            .collect(),
    })
}

fn render_classic_histogram(histogram: &metrics_util::storage::Histogram) -> MetricValue {
    let buckets = histogram
        .buckets()
        .into_iter()
        // Add +Inf bucket
        .chain(std::iter::once((f64::INFINITY, histogram.count())))
        .map(|(upper_bound, cumulative_count)| Bucket { cumulative_count, upper_bound })
        .collect();
    MetricValue::ClassicHistogram(ClassicHistogram {
        sample_count: histogram.count(),
        sample_sum: histogram.sum(),
        buckets,
    })
}

fn render_native_histogram(histogram: &NativeHistogramAccumulator) -> MetricValue {
    let (positive_spans, positive_deltas) = make_buckets(histogram.positive_buckets());
    let (negative_spans, negative_deltas) = make_buckets(histogram.negative_buckets());
    let mut native_histogram = NativeHistogram {
        sample_count: histogram.count(),
        sample_sum: histogram.sum(),
        zero_threshold: histogram.config().zero_threshold(),
        schema: histogram.schema(),
        zero_count: histogram.zero_count(),
        positive_spans,
        positive_deltas,
        negative_spans,
        negative_deltas,
    };

    // Add a no-op span if histogram is empty (matches Go implementation)
    if native_histogram.zero_threshold == 0.0
        && native_histogram.zero_count == 0
        && native_histogram.positive_spans.is_empty()
        && native_histogram.negative_spans.is_empty()
    {
        native_histogram.positive_spans.push(BucketSpan { offset: 0, length: 0 });
    }

    MetricValue::NativeHistogram(native_histogram)
}

fn make_buckets(buckets: std::collections::BTreeMap<i32, u64>) -> (Vec<BucketSpan>, Vec<i64>) {
    if buckets.is_empty() {
        return (vec![], vec![]);
    }

    let mut spans = Vec::new();
    let mut deltas = Vec::new();
    let mut prev_count = 0i64;
    let mut next_i = 0i32;
    let mut first = true;

    for (i, count) in buckets {
        #[allow(clippy::cast_possible_wrap)]
        let count = count as i64;

        // Multiple spans with only small gaps in between are probably
        // encoded more efficiently as one larger span with a few empty buckets.
        // Following Go: gaps of one or two buckets should not create a new span.
        let i_delta = i - next_i;

        if first || i_delta > 2 {
            first = false;
            // Create a new span - either first bucket or gap > 2
            spans.push(BucketSpan { offset: i_delta, length: 0 });
        } else {
            // Small gap (or no gap) - insert empty buckets as needed
            for _ in 0..i_delta {
                if let Some(last_span) = spans.last_mut() {
                    last_span.length += 1;
                }
                deltas.push(-prev_count);
                prev_count = 0;
            }
        }

        // Add the current bucket
        if let Some(last_span) = spans.last_mut() {
            last_span.length += 1;
        }
        deltas.push(count - prev_count);
        prev_count = count;
        next_i = i + 1;
    }

    (spans, deltas)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::HashMap;

    use indexmap::IndexMap;
    use proptest::prelude::*;

    use super::*;
    use crate::collector::{new_description_handles, Snapshot};
    use crate::distribution::Distribution;
    use crate::PrometheusCollectorBuilder;

    fn buckets(pairs: &[(i32, u64)]) -> BTreeMap<i32, u64> {
        pairs.iter().copied().collect()
    }

    fn label_set(name: &str, k: &str, v: &str) -> LabelSet {
        LabelSet::from_key_and_global(
            &metrics::Key::from_parts(
                String::from(name),
                vec![metrics::Label::new(String::from(k), String::from(v))],
            ),
            &IndexMap::new(),
        )
    }

    fn classic_histogram() -> Distribution {
        let mut dist = Distribution::new_histogram(&[1.0, 5.0, 10.0]);
        let now = quanta::Instant::now();
        dist.record_samples(&[(0.5, now), (2.0, now), (7.0, now)]);
        dist
    }

    #[test]
    fn make_buckets_empty() {
        let (spans, deltas) = make_buckets(BTreeMap::new());
        assert!(spans.is_empty());
        assert!(deltas.is_empty());
    }

    #[test]
    fn make_buckets_single() {
        // One bucket at index 2, count 5.
        let (spans, deltas) = make_buckets(buckets(&[(2, 5)]));
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].offset, 2);
        assert_eq!(spans[0].length, 1);
        assert_eq!(deltas, vec![5]);
    }

    #[test]
    fn make_buckets_contiguous() {
        // Indices 0,1,2 with counts 1,2,3 -> deltas are 1,+1,+1.
        let (spans, deltas) = make_buckets(buckets(&[(0, 1), (1, 2), (2, 3)]));
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].offset, 0);
        assert_eq!(spans[0].length, 3);
        assert_eq!(deltas, vec![1, 1, 1]);
    }

    #[test]
    fn make_buckets_small_gap_merged() {
        // Gap of 2 (indices 0 and 3) is bridged with empty buckets in one span,
        // matching the Go encoder. Empty buckets emit -prev_count deltas.
        let (spans, deltas) = make_buckets(buckets(&[(0, 4), (3, 4)]));
        assert_eq!(spans.len(), 1, "gap of <=2 must not create a new span");
        assert_eq!(spans[0].offset, 0);
        assert_eq!(spans[0].length, 4); // bucket 0, two empties, bucket 3
                                        // bucket0: 4-0=4; empty: -4; empty: 0; bucket3: 4-0=4
        assert_eq!(deltas, vec![4, -4, 0, 4]);
    }

    #[test]
    fn make_buckets_large_gap_new_span() {
        // Gap of 3 (indices 0 and 4) creates a new span with offset = gap.
        let (spans, deltas) = make_buckets(buckets(&[(0, 4), (4, 7)]));
        assert_eq!(spans.len(), 2, "gap of >2 must create a new span");
        assert_eq!(spans[0].offset, 0);
        assert_eq!(spans[0].length, 1);
        assert_eq!(spans[1].offset, 4 - 1); // offset from next expected index (1) to 4
        assert_eq!(spans[1].length, 1);
        // prev_count is NOT reset across a new span: bucket0 delta = 4-0 = 4;
        // bucket4 delta = 7 - prev_count(4) = 3.
        assert_eq!(deltas, vec![4, 3]);
    }

    #[test]
    fn make_buckets_negative_indices() {
        let (spans, deltas) = make_buckets(buckets(&[(-2, 3), (-1, 5)]));
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].offset, -2);
        assert_eq!(spans[0].length, 2);
        assert_eq!(deltas, vec![3, 2]); // 3, then 5-3=2
    }

    proptest! {
        /// Spans and deltas must reconstruct the bucket map they encode.
        ///
        /// Indices are drawn from -30..30 (60 possible values) with 1 to 19
        /// populated buckets, so consecutive gaps of 0 (contiguous), 1, 2, and
        /// >2 buckets -- straddling the gap-merging threshold on both sides --
        /// and negative bucket indices all occur across the generated cases,
        /// not just incidentally as in the hand-written examples above.
        #[test]
        fn make_buckets_roundtrips(
            raw in prop::collection::btree_map(-30i32..30, 1u64..1000, 1..20)
        ) {
            let (spans, deltas) = make_buckets(raw.clone());

            // Decode independently of the encoder: walk the spans by hand,
            // accumulating deltas into absolute counts bucket by bucket. This
            // must not call back into make_buckets or any of its internals, or
            // the round trip proves nothing.
            let mut decoded = BTreeMap::new();
            let mut index = 0i32;
            let mut count = 0i64;
            let mut delta_iter = deltas.iter();
            for span in &spans {
                index += span.offset;
                for _ in 0..span.length {
                    count += delta_iter.next().expect("delta for every bucket in a span");
                    if count > 0 {
                        #[allow(clippy::cast_sign_loss)]
                        decoded.insert(index, count as u64);
                    }
                    index += 1;
                }
            }

            prop_assert_eq!(decoded, raw);
            prop_assert!(delta_iter.next().is_none(), "every delta must belong to a span");
        }
    }

    #[test]
    fn native_histogram_empty_yields_single_noop_span() {
        // zero_threshold: 0.0, matching the deleted protobuf test's premise that
        // an empty native histogram must still carry a single no-op span rather
        // than an empty span list, mirroring the Go implementation.
        let config = crate::native_histogram::NativeHistogramConfig::new(2.0, 160, 0.0).unwrap();
        let dist = Distribution::new_native_histogram(config);

        match render_distribution_value(dist) {
            MetricValue::NativeHistogram(hist) => {
                assert_eq!(hist.sample_count, 0);
                assert_eq!(hist.zero_count, 0);
                assert_eq!(
                    hist.positive_spans.len(),
                    1,
                    "empty histogram must carry the no-op span, not an empty span list"
                );
                assert_eq!(hist.positive_spans[0].offset, 0);
                assert_eq!(hist.positive_spans[0].length, 0);
                assert!(hist.negative_spans.is_empty());
            }
            other => panic!("expected NativeHistogram, got {:?}", other),
        }
    }

    #[test]
    fn native_histogram_populated_produces_spans_deltas_and_totals() {
        let config = crate::native_histogram::NativeHistogramConfig::new(2.0, 160, 0.001).unwrap();
        let mut dist = Distribution::new_native_histogram(config);
        let now = quanta::Instant::now();
        dist.record_samples(&[(1.0, now), (2.0, now), (-1.0, now)]);

        match render_distribution_value(dist) {
            MetricValue::NativeHistogram(hist) => {
                assert_eq!(hist.sample_count, 3);
                assert!(
                    (hist.sample_sum - 2.0).abs() < f64::EPSILON,
                    "1.0 + 2.0 + (-1.0) == 2.0, got {}",
                    hist.sample_sum
                );
                assert!(
                    !hist.positive_spans.is_empty(),
                    "positive observations must produce positive spans"
                );
                assert!(!hist.positive_deltas.is_empty());
                assert!(
                    !hist.negative_spans.is_empty(),
                    "negative observation must produce negative spans"
                );
                assert!(!hist.negative_deltas.is_empty());
            }
            other => panic!("expected NativeHistogram, got {:?}", other),
        }
    }

    #[test]
    fn build_snapshot_sorts_families_by_name_across_kinds() {
        let mut counters = HashMap::new();
        counters.insert("c".to_string(), {
            let mut m = HashMap::new();
            m.insert(label_set("c", "k", "v"), 1u64);
            m
        });
        let mut gauges = HashMap::new();
        gauges.insert("g".to_string(), {
            let mut m = HashMap::new();
            m.insert(label_set("g", "k", "v"), 1.0f64);
            m
        });
        let mut distributions = HashMap::new();
        distributions.insert("z".to_string(), {
            let mut m = IndexMap::new();
            m.insert(label_set("z", "k", "v"), classic_histogram());
            m
        });

        let snapshot = Snapshot { counters, gauges, distributions };
        let (mut wr, rd) = new_description_handles();
        wr.publish();

        let result =
            build_snapshot(snapshot, &rd, NamingOptions::default(), |_| MetricKind::Histogram);

        // Families are ordered by (name, kind), not by which map they were
        // drained from: "c" < "g" < "z" happens to also read as counter,
        // gauge, histogram here.
        let kinds: Vec<MetricKind> = result.families.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, vec![MetricKind::Counter, MetricKind::Gauge, MetricKind::Histogram]);
    }

    #[test]
    fn gauge_family_carries_kind_and_unit() {
        let mut gauges = HashMap::new();
        gauges.insert("mem_used".to_string(), {
            let mut m = HashMap::new();
            m.insert(label_set("mem_used", "host", "a"), 1.0f64);
            m
        });
        let snapshot = Snapshot { counters: HashMap::new(), gauges, distributions: HashMap::new() };

        let (mut wr, rd) = new_description_handles();
        wr.update(
            "mem_used".to_string(),
            (metrics::SharedString::const_str("Memory used"), Some(metrics::Unit::Bytes)),
        );
        wr.publish();

        let result =
            build_snapshot(snapshot, &rd, NamingOptions::default(), |_| MetricKind::Histogram);
        let family = result.families.first().expect("one gauge family");
        assert_eq!(family.kind, MetricKind::Gauge);
        assert_eq!(family.unit, Some(metrics::Unit::Bytes));
        assert_eq!(family.help.as_deref(), Some("Memory used"));
    }

    #[test]
    fn collect_is_deterministic_across_calls() {
        let recorder = PrometheusCollectorBuilder::new().build();
        let handle = recorder.handle();

        // Two label sets differing only in a LATER label, so the comparison
        // cannot pass on first-key ordering alone.
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!("requests", "region" => "us", "tier" => "b").increment(1);
            metrics::counter!("requests", "region" => "us", "tier" => "a").increment(2);
            metrics::gauge!("alpha").set(1.0);
        });

        let first = handle.collect();
        let second = handle.collect();
        assert_eq!(first, second, "collect() must be deterministic");

        let names: Vec<&str> = first.families.iter().map(|f| f.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "families must be sorted by name");

        let requests = first.families.iter().find(|f| f.name == "requests").unwrap();
        assert_eq!(requests.metrics.len(), 2);
        let tiers: Vec<&str> = requests
            .metrics
            .iter()
            .map(|m| m.labels.iter().find(|l| l.label == "tier").unwrap().value.as_str())
            .collect();
        assert_eq!(tiers, vec!["a", "b"], "metrics within a family must be sorted by labels");
    }

    #[test]
    fn label_pair_keeps_raw_and_sanitizes_on_demand() {
        let pair = LabelPair::new("__reserved", "a\"b\\c\nd");

        // Raw values are preserved -- this assertion is the point. A regression
        // that sanitizes at collection time fails HERE, not silently downstream.
        assert_eq!(pair.label, "__reserved");
        assert_eq!(pair.value, "a\"b\\c\nd");

        // A leading double underscore gains a third.
        assert_eq!(pair.exposition_label(), "___reserved");
        // Quotes, backslashes, and newlines are escaped.
        assert_eq!(pair.exposition_value(), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn same_name_different_kinds_yields_two_families() {
        let recorder = PrometheusCollectorBuilder::new().build();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!("ambiguous").increment(1);
            metrics::gauge!("ambiguous").set(1.0);
        });

        let snapshot = handle.collect();
        let matching: Vec<_> = snapshot.families.iter().filter(|f| f.name == "ambiguous").collect();
        assert_eq!(matching.len(), 2, "name is not a unique key; kind disambiguates");
        assert_eq!(matching[0].kind, MetricKind::Counter);
        assert_eq!(matching[1].kind, MetricKind::Gauge);
    }
}
