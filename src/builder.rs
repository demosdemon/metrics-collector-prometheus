use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use indexmap::IndexMap;
use quanta::Clock;

use metrics_util::{
    parse_quantiles,
    registry::{GenerationalStorage, Recency, Registry},
    MetricKindMask, Quantile,
};

use crate::collector::{new_description_handles, Inner, PrometheusCollector};
use crate::distribution::DistributionBuilder;
use crate::error::BuildError;
use crate::matcher::Matcher;
use crate::naming::NamingOptions;
use crate::native_histogram::NativeHistogramConfig;
use crate::registry::AtomicStorage;
use crate::CollectorHandle;

/// Builder for creating and installing a Prometheus recorder.
#[derive(Debug)]
#[non_exhaustive]
pub struct PrometheusCollectorBuilder {
    quantiles: Vec<Quantile>,
    bucket_duration: Option<Duration>,
    bucket_count: Option<NonZeroU32>,
    buckets: Option<Vec<f64>>,
    bucket_overrides: Option<HashMap<Matcher, Vec<f64>>>,
    native_histogram_overrides: Option<HashMap<Matcher, NativeHistogramConfig>>,
    idle_timeout: Option<Duration>,
    recency_mask: MetricKindMask,
    global_labels: Option<IndexMap<String, String>>,
    naming: NamingOptions,
}

impl PrometheusCollectorBuilder {
    /// Creates a new [`PrometheusCollectorBuilder`].
    pub fn new() -> Self {
        let quantiles = parse_quantiles(&[0.0, 0.5, 0.9, 0.95, 0.99, 0.999, 1.0]);

        Self {
            quantiles,
            bucket_duration: None,
            bucket_count: None,
            buckets: None,
            bucket_overrides: None,
            native_histogram_overrides: None,
            idle_timeout: None,
            recency_mask: MetricKindMask::NONE,
            global_labels: None,
            naming: NamingOptions::default(),
        }
    }

    /// Sets the quantiles used to collect histograms as
    /// [`MetricValue::Summary`](crate::snapshot::MetricValue::Summary).
    ///
    /// Quantiles represent a scale of 0 to 1, where percentiles represent a scale of 1 to 100, so a quantile of 0.99 is
    /// the 99th percentile, and a quantile of 0.999 is the 99.9th percentile.
    ///
    /// Defaults to a hard-coded set of quantiles: 0.0, 0.5, 0.9, 0.95, 0.99, 0.999, and 1.0. This means every
    /// histogram is collected as a [`MetricValue::Summary`](crate::snapshot::MetricValue::Summary) by default.
    ///
    /// If buckets are set (via [`set_buckets`][Self::set_buckets] or
    /// [`set_buckets_for_metric`][Self::set_buckets_for_metric]) then those histograms are collected as
    /// [`MetricValue::ClassicHistogram`](crate::snapshot::MetricValue::ClassicHistogram) instead.
    ///
    /// ## Errors
    ///
    /// If `quantiles` is empty, an error variant will be thrown.
    pub fn set_quantiles(mut self, quantiles: &[f64]) -> Result<Self, BuildError> {
        if quantiles.is_empty() {
            return Err(BuildError::EmptyBucketsOrQuantiles);
        }

        self.quantiles = parse_quantiles(quantiles);
        Ok(self)
    }

    /// Sets the bucket width when using summaries.
    ///
    /// Summaries are rolling, which means that they are divided into buckets of a fixed duration (width), and older
    /// buckets are dropped as they age out. This means data from a period as large as the width will be dropped at a
    /// time.
    ///
    /// The total amount of data kept for a summary is the number of buckets times the bucket width.  For example, a
    /// bucket count of 3 and a bucket width of 20 seconds would mean that 60 seconds of data is kept at most, with the
    /// oldest 20 second chunk of data being dropped as the summary rolls forward.
    ///
    /// Use more buckets with a smaller width to roll off smaller amounts of data at a time, or fewer buckets with a
    /// larger width to roll it off in larger chunks.
    ///
    /// Defaults to 20 seconds.
    ///
    /// ## Errors
    ///
    /// If the duration given is zero, an error variant will be thrown.
    pub fn set_bucket_duration(mut self, value: Duration) -> Result<Self, BuildError> {
        if value.is_zero() {
            return Err(BuildError::ZeroBucketDuration);
        }

        self.bucket_duration = Some(value);
        Ok(self)
    }

    /// Sets the bucket count when using summaries.
    ///
    /// Summaries are rolling, which means that they are divided into buckets of a fixed duration (width), and older
    /// buckets are dropped as they age out. This means data from a period as large as the width will be dropped at a
    /// time.
    ///
    /// The total amount of data kept for a summary is the number of buckets times the bucket width.  For example, a
    /// bucket count of 3 and a bucket width of 20 seconds would mean that 60 seconds of data is kept at most, with the
    /// oldest 20 second chunk of data being dropped as the summary rolls forward.
    ///
    /// Use more buckets with a smaller width to roll off smaller amounts of data at a time, or fewer buckets with a
    /// larger width to roll it off in larger chunks.
    ///
    /// Defaults to 3.
    #[must_use]
    pub fn set_bucket_count(mut self, count: NonZeroU32) -> Self {
        self.bucket_count = Some(count);
        self
    }

    /// Sets the buckets used to collect histograms as
    /// [`MetricValue::ClassicHistogram`](crate::snapshot::MetricValue::ClassicHistogram).
    ///
    /// Bucket values represent the upper bound of each bucket. If buckets are set, every histogram is collected as a
    /// [`MetricValue::ClassicHistogram`](crate::snapshot::MetricValue::ClassicHistogram), instead of a
    /// [`MetricValue::Summary`](crate::snapshot::MetricValue::Summary).
    ///
    /// ## Errors
    ///
    /// If `values` is empty, an error variant will be thrown.
    pub fn set_buckets(mut self, values: &[f64]) -> Result<Self, BuildError> {
        if values.is_empty() {
            return Err(BuildError::EmptyBucketsOrQuantiles);
        }

        self.buckets = Some(values.to_vec());
        Ok(self)
    }

    /// Sets how [`exposition_name`](crate::naming::exposition_name) decorates
    /// names for callers that ask for it. Does not affect collected names --
    /// [`MetricFamily::name`](crate::snapshot::MetricFamily::name) is always raw.
    /// Defaults to [`NamingOptions::default`], which decorates nothing.
    #[must_use]
    pub fn with_naming(mut self, naming: NamingOptions) -> Self {
        self.naming = naming;
        self
    }

    /// Sets the buckets used to collect histograms matching a specific pattern as
    /// [`MetricValue::ClassicHistogram`](crate::snapshot::MetricValue::ClassicHistogram).
    ///
    /// The match pattern can be a full match (equality), prefix match, or suffix match.  The matchers are applied in
    /// that order if two or more matchers would apply to a single metric.  That is to say, if a full match and a prefix
    /// match applied to a metric, the full match would win, and if a prefix match and a suffix match applied to a
    /// metric, the prefix match would win.
    ///
    /// Bucket values represent the upper bound of each bucket. A matching histogram is collected as a
    /// [`MetricValue::ClassicHistogram`](crate::snapshot::MetricValue::ClassicHistogram) instead of a
    /// [`MetricValue::Summary`](crate::snapshot::MetricValue::Summary), overriding
    /// [`set_buckets`][Self::set_buckets] for metrics this pattern matches.
    ///
    /// ## Errors
    ///
    /// If `values` is empty, an error variant will be thrown.
    pub fn set_buckets_for_metric(
        mut self,
        matcher: Matcher,
        values: &[f64],
    ) -> Result<Self, BuildError> {
        if values.is_empty() {
            return Err(BuildError::EmptyBucketsOrQuantiles);
        }

        let buckets = self.bucket_overrides.get_or_insert_with(HashMap::new);
        buckets.insert(matcher.sanitized(), values.to_vec());
        Ok(self)
    }

    /// Sets native histogram configuration for a specific pattern.
    ///
    /// The match pattern can be a full match (equality), prefix match, or suffix match.  The matchers are applied in
    /// that order if two or more matchers would apply to a single metric.  That is to say, if a full match and a prefix
    /// match applied to a metric, the full match would win, and if a prefix match and a suffix match applied to a
    /// metric, the prefix match would win.
    ///
    /// Native histograms use exponential buckets and take precedence over regular histograms and
    /// summaries. Collection represents them as
    /// [`MetricValue::NativeHistogram`](crate::snapshot::MetricValue::NativeHistogram); turning
    /// that into a wire format is left to the caller.
    #[must_use]
    pub fn set_native_histogram_for_metric(
        mut self,
        matcher: Matcher,
        config: NativeHistogramConfig,
    ) -> Self {
        let overrides = self.native_histogram_overrides.get_or_insert_with(HashMap::new);
        overrides.insert(matcher.sanitized(), config);
        self
    }

    /// Sets the idle timeout for metrics.
    ///
    /// If a metric hasn't been updated within this timeout, it is removed from the registry and, in turn, stops
    /// appearing in the [`MetricSnapshot`](crate::snapshot::MetricSnapshot) that
    /// [`CollectorHandle::collect`](crate::CollectorHandle::collect) returns -- until the metric is emitted again.
    /// Eviction is driven by calls to `collect()`, so a metric is not actually removed until a collection happens
    /// recently enough to notice it has gone idle.
    ///
    /// Further, the metric kind "mask" configures which metrics will be considered by the idle timeout.  If the kind of
    /// a metric being considered for idle timeout is not of a kind represented by the mask, it will not be affected,
    /// even if it would have otherwise been removed for exceeding the idle timeout.
    ///
    /// Refer to the documentation for [`MetricKindMask`](metrics_util::MetricKindMask) for more information on defining
    /// a metric kind mask.
    #[must_use]
    pub fn idle_timeout(mut self, mask: MetricKindMask, timeout: Option<Duration>) -> Self {
        self.idle_timeout = timeout;
        self.recency_mask = if self.idle_timeout.is_none() { MetricKindMask::NONE } else { mask };
        self
    }

    /// Adds a global label to this collector.
    ///
    /// Global labels are applied to all metrics.  Labels defined on the metric key itself have precedence over any
    /// global labels.  If this method is called multiple times, the latest value for a given label key will be used.
    #[must_use]
    pub fn add_global_label<K, V>(mut self, key: K, value: V) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        let labels = self.global_labels.get_or_insert_with(IndexMap::new);
        labels.insert(key.into(), value.into());
        self
    }

    /// Builds the recorder, installs it as the global [`metrics::Recorder`], and returns a
    /// handle to it.
    ///
    /// The handle's [`collect`](CollectorHandle::collect) method returns a structured
    /// [`MetricSnapshot`](crate::snapshot::MetricSnapshot) -- this crate does not render it to
    /// any wire format.
    ///
    /// The caller is responsible for driving upkeep; see [`CollectorHandle::run_upkeep`] and
    /// [`CollectorHandle::spawn_upkeep`].
    ///
    /// ## Errors
    ///
    /// Returns an error if a global recorder has already been installed.
    pub fn install(self) -> Result<CollectorHandle, BuildError> {
        let recorder = self.build();
        let handle = recorder.handle();

        metrics::set_global_recorder(recorder)?;

        Ok(handle)
    }

    /// Builds the recorder and returns it.
    ///
    /// This does not install it as the global recorder, and it does not start any background
    /// work. The caller is responsible for driving upkeep; see
    /// [`CollectorHandle::run_upkeep`] and [`CollectorHandle::spawn_upkeep`].
    pub fn build(self) -> PrometheusCollector {
        self.build_with_clock(Clock::new())
    }

    pub(crate) fn build_with_clock(self, clock: Clock) -> PrometheusCollector {
        let (descriptions_wr, descriptions_rd) = new_description_handles();

        let inner = Inner {
            registry: Registry::new(GenerationalStorage::new(AtomicStorage)),
            recency: Recency::new(clock, self.recency_mask, self.idle_timeout),
            distributions: RwLock::new(HashMap::new()),
            distribution_builder: DistributionBuilder::new(
                self.quantiles,
                self.bucket_duration,
                self.buckets,
                self.bucket_count,
                self.bucket_overrides,
                self.native_histogram_overrides,
            ),
            descriptions_rd: Mutex::new(descriptions_rd),
            descriptions_wr: Mutex::new(descriptions_wr),
            global_labels: self.global_labels.unwrap_or_default(),
            naming: self.naming,
        };

        PrometheusCollector::from(inner)
    }
}

impl Default for PrometheusCollectorBuilder {
    fn default() -> Self {
        PrometheusCollectorBuilder::new()
    }
}

#[cfg(test)]
#[allow(clippy::approx_constant)]
mod tests {
    use std::time::Duration;

    use quanta::Clock;

    use metrics::{Key, Label, Recorder};
    use metrics_util::MetricKindMask;

    use super::{Matcher, NamingOptions, NativeHistogramConfig, PrometheusCollectorBuilder};
    use crate::snapshot::{Bucket, LabelPair, Metric, MetricFamily, MetricKind, MetricValue};

    static METADATA: metrics::Metadata =
        metrics::Metadata::new(module_path!(), metrics::Level::INFO, Some(module_path!()));

    /// Finds the family with the given name, panicking (with the full list of
    /// family names) if it is not present in the snapshot.
    fn find_family<'a>(families: &'a [MetricFamily], name: &str) -> &'a MetricFamily {
        families.iter().find(|f| f.name == name).unwrap_or_else(|| {
            let names: Vec<_> = families.iter().map(|f| f.name.as_str()).collect();
            panic!("missing family {:?}; present families: {:?}", name, names)
        })
    }

    /// Returns `true` when `labels` contains exactly the key/value pairs in
    /// `expected`, ignoring order.
    fn labels_match(labels: &[LabelPair], expected: &[(&str, &str)]) -> bool {
        labels.len() == expected.len()
            && expected
                .iter()
                .all(|(k, v)| labels.iter().any(|pair| pair.label == *k && pair.value == *v))
    }

    /// Finds the metric within `family` whose label set matches `expected_labels` exactly.
    fn find_metric<'a>(family: &'a MetricFamily, expected_labels: &[(&str, &str)]) -> &'a Metric {
        family.metrics.iter().find(|m| labels_match(&m.labels, expected_labels)).unwrap_or_else(
            || panic!("no metric in family {:?} with labels {expected_labels:?}", family.name),
        )
    }

    fn assert_counter(
        families: &[MetricFamily],
        name: &str,
        labels: &[(&str, &str)],
        expected: u64,
    ) {
        let family = find_family(families, name);
        assert_eq!(family.kind, MetricKind::Counter);
        let metric = find_metric(family, labels);
        assert!(
            matches!(metric.value, MetricValue::Counter(v) if v == expected),
            "expected Counter({expected}) for {name}, got {:?}",
            metric.value
        );
    }

    fn assert_gauge(families: &[MetricFamily], name: &str, labels: &[(&str, &str)], expected: f64) {
        let family = find_family(families, name);
        assert_eq!(family.kind, MetricKind::Gauge);
        let metric = find_metric(family, labels);
        match metric.value {
            MetricValue::Gauge(value) => assert!(
                (value - expected).abs() < f64::EPSILON,
                "expected Gauge({}) for {}, got Gauge({})",
                expected,
                name,
                value
            ),
            ref other => panic!("expected Gauge for {}, got {:?}", name, other),
        }
    }

    fn assert_summary(
        families: &[MetricFamily],
        name: &str,
        labels: &[(&str, &str)],
        expected_count: u64,
        expected_sum: f64,
        expected_quantiles: &[(f64, f64)],
    ) {
        let family = find_family(families, name);
        assert_eq!(family.kind, MetricKind::Summary);
        let metric = find_metric(family, labels);
        match &metric.value {
            MetricValue::Summary(summary) => {
                assert_eq!(summary.sample_count, expected_count);
                assert!((summary.sample_sum - expected_sum).abs() < f64::EPSILON);
                assert_eq!(summary.quantiles.len(), expected_quantiles.len());
                for (actual, (expected_quantile, expected_value)) in
                    summary.quantiles.iter().zip(expected_quantiles)
                {
                    assert!((actual.quantile - expected_quantile).abs() < f64::EPSILON);
                    assert!((actual.value - expected_value).abs() < f64::EPSILON);
                }
            }
            other => panic!("expected Summary for {}, got {:?}", name, other),
        }
    }

    /// Asserts that `family`'s single metric is a classic histogram whose buckets, sum, and count
    /// match. `expected_buckets` pairs an upper bound (use `f64::INFINITY` for the final bucket)
    /// with its cumulative count.
    fn assert_classic_histogram(
        families: &[MetricFamily],
        name: &str,
        expected_buckets: &[(f64, u64)],
        expected_sum: f64,
        expected_count: u64,
    ) {
        let family = find_family(families, name);
        assert_eq!(family.kind, MetricKind::Histogram);
        assert_eq!(family.metrics.len(), 1);
        match &family.metrics[0].value {
            MetricValue::ClassicHistogram(histogram) => {
                assert_eq!(histogram.sample_count, expected_count);
                assert!((histogram.sample_sum - expected_sum).abs() < f64::EPSILON);
                assert_bucket_bounds(&histogram.buckets, expected_buckets);
            }
            other => panic!("expected ClassicHistogram for {}, got {:?}", name, other),
        }
    }

    fn assert_bucket_bounds(actual: &[Bucket], expected: &[(f64, u64)]) {
        assert_eq!(actual.len(), expected.len());
        for (bucket, (expected_bound, expected_count)) in actual.iter().zip(expected) {
            assert_eq!(bucket.cumulative_count, *expected_count);
            if expected_bound.is_infinite() {
                assert!(bucket.upper_bound.is_infinite());
            } else {
                assert!((bucket.upper_bound - expected_bound).abs() < f64::EPSILON);
            }
        }
    }

    #[test]
    fn test_buckets() {
        const DEFAULT_VALUES: [f64; 3] = [10.0, 100.0, 1000.0];
        const PREFIX_VALUES: [f64; 3] = [15.0, 105.0, 1005.0];
        const SUFFIX_VALUES: [f64; 3] = [20.0, 110.0, 1010.0];
        const FULL_VALUES: [f64; 3] = [25.0, 115.0, 1015.0];

        let recorder = PrometheusCollectorBuilder::new()
            .set_buckets_for_metric(
                Matcher::Full("metrics.testing foo".to_owned()),
                &FULL_VALUES[..],
            )
            .expect("bounds should not be empty")
            .set_buckets_for_metric(
                Matcher::Prefix("metrics.testing".to_owned()),
                &PREFIX_VALUES[..],
            )
            .expect("bounds should not be empty")
            .set_buckets_for_metric(Matcher::Suffix("foo".to_owned()), &SUFFIX_VALUES[..])
            .expect("bounds should not be empty")
            .set_buckets(&DEFAULT_VALUES[..])
            .expect("bounds should not be empty")
            .build();

        let full_key = Key::from_name("metrics.testing_foo");
        let full_key_histo = recorder.register_histogram(&full_key, &METADATA);
        full_key_histo.record(FULL_VALUES[0]);

        let prefix_key = Key::from_name("metrics.testing_bar");
        let prefix_key_histo = recorder.register_histogram(&prefix_key, &METADATA);
        prefix_key_histo.record(PREFIX_VALUES[1]);

        let suffix_key = Key::from_name("metrics_testin_foo");
        let suffix_key_histo = recorder.register_histogram(&suffix_key, &METADATA);
        suffix_key_histo.record(SUFFIX_VALUES[2]);

        let default_key = Key::from_name("metrics.wee");
        let default_key_histo = recorder.register_histogram(&default_key, &METADATA);
        default_key_histo.record(DEFAULT_VALUES[2] + 1.0);

        let handle = recorder.handle();
        let families = handle.collect().families;

        assert_classic_histogram(
            &families,
            "metrics_testing_foo",
            &[(25.0, 1), (115.0, 1), (1015.0, 1), (f64::INFINITY, 1)],
            25.0,
            1,
        );
        assert_classic_histogram(
            &families,
            "metrics_testing_bar",
            &[(15.0, 0), (105.0, 1), (1005.0, 1), (f64::INFINITY, 1)],
            105.0,
            1,
        );
        assert_classic_histogram(
            &families,
            "metrics_testin_foo",
            &[(20.0, 0), (110.0, 0), (1010.0, 1), (f64::INFINITY, 1)],
            1010.0,
            1,
        );
        assert_classic_histogram(
            &families,
            "metrics_wee",
            &[(10.0, 0), (100.0, 0), (1000.0, 0), (f64::INFINITY, 1)],
            1001.0,
            1,
        );
    }

    #[test]
    fn test_idle_timeout_all() {
        let (clock, mock) = Clock::mock();

        let recorder = PrometheusCollectorBuilder::new()
            .idle_timeout(MetricKindMask::ALL, Some(Duration::from_secs(10)))
            .set_quantiles(&[0.0, 1.0])
            .unwrap()
            .build_with_clock(clock);

        let key = Key::from_name("basic_counter");
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(42);

        let key = Key::from_name("basic_gauge");
        let gauge1 = recorder.register_gauge(&key, &METADATA);
        gauge1.set(-3.14);

        let key = Key::from_name("basic_histogram");
        let histo1 = recorder.register_histogram(&key, &METADATA);
        histo1.record(1.0);

        let handle = recorder.handle();

        let families = handle.collect().families;
        assert_eq!(families.len(), 3);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);

        mock.increment(Duration::from_secs(9));
        let families = handle.collect().families;
        assert_eq!(families.len(), 3);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);

        mock.increment(Duration::from_secs(2));
        let families = handle.collect().families;
        assert!(families.is_empty(), "expected all metrics to have expired, got {:?}", families);
    }

    #[test]
    fn test_idle_timeout_partial() {
        let (clock, mock) = Clock::mock();

        let recorder = PrometheusCollectorBuilder::new()
            .idle_timeout(
                MetricKindMask::COUNTER | MetricKindMask::HISTOGRAM,
                Some(Duration::from_secs(10)),
            )
            .set_quantiles(&[0.0, 1.0])
            .unwrap()
            .build_with_clock(clock);

        let key = Key::from_name("basic_counter");
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(42);

        let key = Key::from_name("basic_gauge");
        let gauge1 = recorder.register_gauge(&key, &METADATA);
        gauge1.set(-3.14);

        let key = Key::from_name("basic_histogram");
        let histo1 = recorder.register_histogram(&key, &METADATA);
        histo1.record(1.0);

        let handle = recorder.handle();

        let families = handle.collect().families;
        assert_eq!(families.len(), 3);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);

        mock.increment(Duration::from_secs(9));
        let families = handle.collect().families;
        assert_eq!(families.len(), 3);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);

        mock.increment(Duration::from_secs(2));
        let families = handle.collect().families;
        assert_eq!(families.len(), 1, "expected only the gauge to survive, got {families:?}");
        assert_gauge(&families, "basic_gauge", &[], -3.14);
    }

    #[test]
    fn test_idle_timeout_staggered_distributions() {
        let (clock, mock) = Clock::mock();

        let recorder = PrometheusCollectorBuilder::new()
            .idle_timeout(MetricKindMask::ALL, Some(Duration::from_secs(10)))
            .set_quantiles(&[0.0, 1.0])
            .unwrap()
            .build_with_clock(clock);

        let key = Key::from_name("basic_counter");
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(42);

        let key = Key::from_name("basic_gauge");
        let gauge1 = recorder.register_gauge(&key, &METADATA);
        gauge1.set(-3.14);

        let key = Key::from_name("basic_histogram");
        let histo1 = recorder.register_histogram(&key, &METADATA);
        histo1.record(1.0);

        let handle = recorder.handle();

        let families = handle.collect().families;
        assert_eq!(families.len(), 3, "expected counter, gauge, and histogram, got {families:?}");
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);
        assert_eq!(
            find_family(&families, "basic_histogram").metrics.len(),
            1,
            "expected exactly one basic_histogram variant"
        );

        mock.increment(Duration::from_secs(9));
        let families = handle.collect().families;
        assert_eq!(families.len(), 3, "expected counter, gauge, and histogram, got {families:?}");
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);
        assert_eq!(
            find_family(&families, "basic_histogram").metrics.len(),
            1,
            "expected exactly one basic_histogram variant"
        );

        let key = Key::from_parts("basic_histogram", vec![Label::new("type", "special")]);
        let histo2 = recorder.register_histogram(&key, &METADATA);
        histo2.record(2.0);

        let families = handle.collect().families;
        assert_eq!(
            families.len(),
            3,
            "expected counter, gauge, and histogram (still one family), got {families:?}"
        );
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);
        assert_summary(&families, "basic_histogram", &[], 1, 1.0, &[(0.0, 1.0), (1.0, 1.0)]);
        assert_summary(
            &families,
            "basic_histogram",
            &[("type", "special")],
            1,
            2.0,
            &[(0.0, 2.0), (1.0, 2.0)],
        );
        assert_eq!(
            find_family(&families, "basic_histogram").metrics.len(),
            2,
            "expected exactly the default and type=special variants, no more"
        );

        mock.increment(Duration::from_secs(2));
        let families = handle.collect().families;
        assert_eq!(
            families.len(),
            1,
            "expected only the special-labeled histogram to survive, got {families:?}"
        );
        assert_summary(
            &families,
            "basic_histogram",
            &[("type", "special")],
            1,
            2.0,
            &[(0.0, 2.0), (1.0, 2.0)],
        );
    }

    #[test]
    fn test_idle_timeout_doesnt_remove_recents() {
        let (clock, mock) = Clock::mock();

        let recorder = PrometheusCollectorBuilder::new()
            .idle_timeout(MetricKindMask::ALL, Some(Duration::from_secs(10)))
            .build_with_clock(clock);

        let key = Key::from_name("basic_counter");
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(42);

        let key = Key::from_name("basic_gauge");
        let gauge1 = recorder.register_gauge(&key, &METADATA);
        gauge1.set(-3.14);

        let handle = recorder.handle();

        let families = handle.collect().families;
        assert_eq!(families.len(), 2);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);

        mock.increment(Duration::from_secs(9));
        let families = handle.collect().families;
        assert_eq!(families.len(), 2);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);

        let families = handle.collect().families;
        assert_eq!(families.len(), 2);
        assert_counter(&families, "basic_counter", &[], 42);
        assert_gauge(&families, "basic_gauge", &[], -3.14);

        counter1.increment(1);

        mock.increment(Duration::from_secs(2));
        let families = handle.collect().families;
        assert_eq!(families.len(), 1, "expected only the counter to survive, got {families:?}");
        assert_counter(&families, "basic_counter", &[], 43);
    }

    #[test]
    fn test_idle_timeout_catches_delayed_idle() {
        let (clock, mock) = Clock::mock();

        let recorder = PrometheusCollectorBuilder::new()
            .idle_timeout(MetricKindMask::ALL, Some(Duration::from_secs(10)))
            .build_with_clock(clock);

        let key = Key::from_name("basic_counter");
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(42);

        // First render, which starts tracking the counter in the recency state.
        let handle = recorder.handle();
        let families = handle.collect().families;
        assert_counter(&families, "basic_counter", &[], 42);

        // Now go forward by 9 seconds, which is close but still right under the idle timeout.
        mock.increment(Duration::from_secs(9));
        let families = handle.collect().families;
        assert_counter(&families, "basic_counter", &[], 42);

        // Now increment the counter and advance time by two seconds: this pushes it over the idle
        // timeout threshold, but it should not be removed since it has been updated.
        counter1.increment(1);

        mock.increment(Duration::from_secs(2));
        let families = handle.collect().families;
        assert_counter(&families, "basic_counter", &[], 43);

        // Now advance by 11 seconds, right past the idle timeout threshold.  We've made no further
        // updates to the counter so it should be properly removed this time.
        mock.increment(Duration::from_secs(11));
        let families = handle.collect().families;
        assert!(families.is_empty(), "expected the counter to have expired, got {:?}", families);
    }

    #[test]
    pub fn test_global_labels() {
        let recorder = PrometheusCollectorBuilder::new()
            .add_global_label("foo", "foo")
            .add_global_label("foo", "bar")
            .build();
        let key = Key::from_name("basic_counter");
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(42);

        let handle = recorder.handle();
        let families = handle.collect().families;
        assert_eq!(families.len(), 1);
        assert_counter(&families, "basic_counter", &[("foo", "bar")], 42);
    }

    #[test]
    pub fn test_global_labels_overrides() {
        let recorder = PrometheusCollectorBuilder::new().add_global_label("foo", "foo").build();

        let key =
            Key::from_name("overridden").with_extra_labels(vec![Label::new("foo", "overridden")]);
        let counter1 = recorder.register_counter(&key, &METADATA);
        counter1.increment(1);

        let handle = recorder.handle();
        let families = handle.collect().families;
        assert_eq!(families.len(), 1);
        assert_counter(&families, "overridden", &[("foo", "overridden")], 1);
    }

    #[test]
    fn with_naming_is_carried_through_to_the_snapshot() {
        // Nothing else in the suite reads `MetricSnapshot::naming` -- without this test,
        // `with_naming` could silently become a no-op and every other test would still pass.
        let recorder =
            PrometheusCollectorBuilder::new().with_naming(NamingOptions::prometheus()).build();
        let snapshot = recorder.handle().collect();
        assert_eq!(snapshot.naming, NamingOptions::prometheus());

        // And the default builder must NOT coincidentally match `prometheus()`, or the
        // assertion above would pass even with the wrong value plumbed through.
        let default_snapshot = PrometheusCollectorBuilder::new().build().handle().collect();
        assert_eq!(default_snapshot.naming, NamingOptions::default());
        assert_ne!(default_snapshot.naming, NamingOptions::prometheus());
    }

    #[test]
    fn native_histogram_configured_via_builder_collects_as_native_histogram() {
        // End-to-end coverage for `set_native_histogram_for_metric`: nothing else in the
        // suite drives this builder method through the recorder and `collect()`, so the
        // chain from configuration to `MetricValue::NativeHistogram` was previously untested.
        let config =
            NativeHistogramConfig::new(2.0, 160, 0.001).expect("valid native histogram config");
        let recorder = PrometheusCollectorBuilder::new()
            .set_native_histogram_for_metric(Matcher::Full("native_test".to_owned()), config)
            .build();

        let key = Key::from_name("native_test");
        let histogram = recorder.register_histogram(&key, &METADATA);
        histogram.record(1.0);
        histogram.record(2.0);
        histogram.record(4.0);

        let handle = recorder.handle();
        let families = handle.collect().families;

        let family = find_family(&families, "native_test");
        assert_eq!(family.kind, MetricKind::Histogram);
        assert_eq!(family.metrics.len(), 1);
        match &family.metrics[0].value {
            MetricValue::NativeHistogram(hist) => assert_eq!(hist.sample_count, 3),
            other => panic!("expected NativeHistogram for native_test, got {:?}", other),
        }
    }
}
