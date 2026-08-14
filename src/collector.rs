use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::{Mutex, PoisonError, RwLock};

use indexmap::IndexMap;
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use metrics_util::registry::{Recency, Registry};

use crate::distribution::{Distribution, DistributionBuilder};
use crate::naming::{sanitize_metric_name, NamingOptions};
use crate::registry::GenerationalAtomicStorage;
use crate::snapshot::MetricSnapshot;

/// Represents a set of labels as structured key-value pairs
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct LabelSet {
    pub(crate) labels: Vec<(String, String)>,
}

impl LabelSet {
    /// Creates a new `LabelSet` from the given key and a set of global labels.
    pub fn from_key_and_global(
        key: &metrics::Key,
        global_labels: &IndexMap<String, String>,
    ) -> Self {
        let mut labels = global_labels.clone();
        key.labels().for_each(|label| {
            labels.insert(label.key().to_string(), label.value().to_string());
        });
        Self { labels: labels.into_iter().collect() }
    }
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    pub counters: HashMap<String, HashMap<LabelSet, u64>>,
    pub gauges: HashMap<String, HashMap<LabelSet, f64>>,
    pub distributions: HashMap<String, IndexMap<LabelSet, Distribution>>,
}

pub(crate) type DescriptionReadHandle =
    evmap::handles::ReadHandle<String, (SharedString, Option<Unit>)>;
pub(crate) type DescriptionWriteHandle =
    evmap::handles::WriteHandle<String, (SharedString, Option<Unit>)>;

/// Create new evmap handles for metric descriptions.
///
/// # Safety
///
/// This uses `evmap::new_assert_stable` because `SharedString` and `Unit` do not implement
/// `StableHashEq`. The stored description values are still deterministic with respect to `Hash`
/// and `Eq`:
/// - `SharedString` is a `Cow<'static, str>` and hashes/compares by string contents.
/// - `Unit` is a fixed enum and hashes/compares by its discriminant.
/// - The key is a sanitized metric name (`String`), which is also deterministic.
pub(crate) fn new_description_handles() -> (DescriptionWriteHandle, DescriptionReadHandle) {
    // SAFETY: description key/value hashing and equality are deterministic.
    let (mut write_handle, read_handle) = unsafe { evmap::new_assert_stable() };
    write_handle.publish();
    (write_handle, read_handle)
}

#[derive(Debug)]
pub(crate) struct Inner {
    pub registry: Registry<Key, GenerationalAtomicStorage>,
    pub recency: Recency<Key>,
    pub distributions: RwLock<HashMap<String, IndexMap<LabelSet, Distribution>>>,
    pub distribution_builder: DistributionBuilder,
    pub(crate) descriptions_rd: Mutex<DescriptionReadHandle>,
    pub(crate) descriptions_wr: Mutex<DescriptionWriteHandle>,
    pub global_labels: IndexMap<String, String>,
    pub naming: NamingOptions,
}

impl Inner {
    fn get_recent_metrics(&self) -> Snapshot {
        let mut counters = HashMap::new();
        let counter_handles = self.registry.get_counter_handles();
        for (key, counter) in counter_handles {
            let gen = counter.get_generation();
            if !self.recency.should_store_counter(&key, gen, &self.registry) {
                continue;
            }

            let name = sanitize_metric_name(key.name());
            let labels = LabelSet::from_key_and_global(&key, &self.global_labels);
            let value = counter.get_inner().load(Ordering::Acquire);
            let entry =
                counters.entry(name).or_insert_with(HashMap::new).entry(labels).or_insert(0);
            *entry = value;
        }

        let mut gauges = HashMap::new();
        let gauge_handles = self.registry.get_gauge_handles();
        for (key, gauge) in gauge_handles {
            let gen = gauge.get_generation();
            if !self.recency.should_store_gauge(&key, gen, &self.registry) {
                continue;
            }

            let name = sanitize_metric_name(key.name());
            let labels = LabelSet::from_key_and_global(&key, &self.global_labels);
            let value = f64::from_bits(gauge.get_inner().load(Ordering::Acquire));
            let entry =
                gauges.entry(name).or_insert_with(HashMap::new).entry(labels).or_insert(0.0);
            *entry = value;
        }

        // Update distributions
        self.drain_histograms_to_distributions();
        // Remove expired histograms
        let histogram_handles = self.registry.get_histogram_handles();
        for (key, histogram) in histogram_handles {
            let gen = histogram.get_generation();
            if !self.recency.should_store_histogram(&key, gen, &self.registry) {
                // Since we store aggregated distributions directly, when we're told that a metric
                // is not recent enough and should be/was deleted from the registry, we also need to
                // delete it on our side as well.
                let name = sanitize_metric_name(key.name());
                let labels = LabelSet::from_key_and_global(&key, &self.global_labels);
                let mut wg = self.distributions.write().unwrap_or_else(PoisonError::into_inner);
                let delete_by_name = if let Some(by_name) = wg.get_mut(&name) {
                    by_name.swap_remove(&labels);
                    by_name.is_empty()
                } else {
                    false
                };

                // If there's no more variants in the per-metric-name distribution map, then delete
                // it entirely, otherwise we end up with weird empty output during render.
                if delete_by_name {
                    wg.remove(&name);
                }
            }
        }

        let distributions =
            self.distributions.read().unwrap_or_else(PoisonError::into_inner).clone();

        Snapshot { counters, gauges, distributions }
    }

    fn collect(&self) -> MetricSnapshot {
        self.commit_outstanding_description_writes();
        crate::snapshot::build_snapshot(
            self.get_recent_metrics(),
            &self.read_handle(),
            self.naming.clone(),
            // Read from configuration, not from sampled data -- see
            // DistributionBuilder::get_metric_kind for why.
            |name| self.distribution_builder.get_metric_kind(name),
        )
    }

    /// Drains histogram samples into distribution.
    fn drain_histograms_to_distributions(&self) {
        let histogram_handles = self.registry.get_histogram_handles();
        for (key, histogram) in histogram_handles {
            let name = sanitize_metric_name(key.name());
            let labels = LabelSet::from_key_and_global(&key, &self.global_labels);

            let mut wg = self.distributions.write().unwrap_or_else(PoisonError::into_inner);
            let entry = wg
                .entry(name.clone())
                .or_default()
                .entry(labels)
                .or_insert_with(|| self.distribution_builder.get_distribution(name.as_str()));

            histogram.get_inner().clear_with(|samples| entry.record_samples(samples));
        }
    }

    fn run_upkeep(&self) {
        self.drain_histograms_to_distributions();
        self.commit_outstanding_description_writes();
    }

    fn commit_outstanding_description_writes(&self) {
        // Flush all outstanding writes to the descriptions table
        let mut descriptions = self.descriptions_wr.lock().unwrap_or_else(PoisonError::into_inner);
        descriptions.publish();
    }

    pub(crate) fn read_handle(&self) -> DescriptionReadHandle {
        self.descriptions_rd.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// A Prometheus recorder.
///
/// Most users will not need to interact directly with the recorder, and can simply deal with the
/// builder methods on [`PrometheusCollectorBuilder`](crate::PrometheusCollectorBuilder) for
/// building and installing it.
#[derive(Debug)]
#[non_exhaustive]
pub struct PrometheusCollector {
    inner: Arc<Inner>,
}

impl PrometheusCollector {
    /// Gets a [`CollectorHandle`] to this recorder.
    pub fn handle(&self) -> CollectorHandle {
        CollectorHandle { inner: self.inner.clone() }
    }

    fn add_description_if_missing(
        &self,
        key_name: &KeyName,
        description: SharedString,
        unit: Option<Unit>,
    ) {
        let sanitized = sanitize_metric_name(key_name.as_str());
        let mut descriptions =
            self.inner.descriptions_wr.lock().unwrap_or_else(PoisonError::into_inner);
        let already_present = descriptions.contains_key(&sanitized);

        if already_present {
            return;
        }

        descriptions.update(sanitized, (description, unit));
    }
}

impl From<Inner> for PrometheusCollector {
    fn from(inner: Inner) -> Self {
        PrometheusCollector { inner: Arc::new(inner) }
    }
}

impl Recorder for PrometheusCollector {
    fn describe_counter(&self, key_name: KeyName, unit: Option<Unit>, description: SharedString) {
        self.add_description_if_missing(&key_name, description, unit);
    }

    fn describe_gauge(&self, key_name: KeyName, unit: Option<Unit>, description: SharedString) {
        self.add_description_if_missing(&key_name, description, unit);
    }

    fn describe_histogram(&self, key_name: KeyName, unit: Option<Unit>, description: SharedString) {
        self.add_description_if_missing(&key_name, description, unit);
    }

    fn register_counter(&self, key: &Key, _metadata: &Metadata<'_>) -> Counter {
        let key = key.to_retained();
        self.inner.registry.get_or_create_counter(&key, |c| c.clone().into())
    }

    fn register_gauge(&self, key: &Key, _metadata: &Metadata<'_>) -> Gauge {
        let key = key.to_retained();
        self.inner.registry.get_or_create_gauge(&key, |c| c.clone().into())
    }

    fn register_histogram(&self, key: &Key, _metadata: &Metadata<'_>) -> Histogram {
        let key = key.to_retained();
        self.inner.registry.get_or_create_histogram(&key, |c| c.clone().into())
    }
}

/// Handle for accessing metrics stored via [`PrometheusCollector`].
///
/// [`CollectorHandle`] is how callers obtain metric data from an installed [`PrometheusCollector`]:
/// it collects a snapshot of the current metrics as a structured representation for the caller to
/// consume or convert into a wire format of their choosing.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CollectorHandle {
    inner: Arc<Inner>,
}

impl CollectorHandle {
    /// Takes a snapshot of the metrics held by the recorder, along with their
    /// descriptions, and returns a structured, deterministically ordered
    /// representation of that data.
    ///
    /// # Ordering
    ///
    /// The result is sorted at three levels, and every level is required for
    /// the whole to be deterministic:
    ///
    /// 1. **Families**, by `(name, kind)` -- see
    ///    [`MetricSnapshot::families`](crate::snapshot::MetricSnapshot::families).
    /// 2. **Metrics within a family**, by the metric's label vector *after*
    ///    that vector is itself sorted by level 3 -- so the key is a pure
    ///    function of label content, not of registration order.
    /// 3. **Labels within a metric**, by label key.
    ///
    /// Two collections of the same underlying state, taken back to back,
    /// compare equal -- and the order itself is the specific ascending sort
    /// above, not merely *some* consistent order:
    ///
    /// ```
    /// use metrics_collector_prometheus::PrometheusCollectorBuilder;
    ///
    /// let recorder = PrometheusCollectorBuilder::new().build();
    /// metrics::with_local_recorder(&recorder, || {
    ///     metrics::counter!("zebra", "tier" => "b").increment(1);
    ///     metrics::counter!("zebra", "tier" => "a").increment(2);
    ///     metrics::counter!("apple").increment(1);
    /// });
    ///
    /// let handle = recorder.handle();
    /// let snapshot = handle.collect();
    /// assert_eq!(snapshot, handle.collect(), "collect() is deterministic");
    ///
    /// // Level 1: families sort by name -- "apple" before "zebra", regardless
    /// // of registration order.
    /// let names: Vec<&str> = snapshot.families.iter().map(|f| f.name.as_str()).collect();
    /// assert_eq!(names, vec!["apple", "zebra"]);
    ///
    /// // Levels 2 and 3: within "zebra", metrics sort by their (already
    /// // key-sorted) label vector, so tier="a" comes before tier="b" even
    /// // though "b" was registered first.
    /// let zebra = &snapshot.families[1];
    /// let tiers: Vec<&str> = zebra.metrics.iter().map(|m| m.labels[0].value.as_str()).collect();
    /// assert_eq!(tiers, vec!["a", "b"]);
    /// ```
    pub fn collect(&self) -> MetricSnapshot {
        self.inner.collect()
    }

    /// Performs upkeeping operations to ensure metrics held by recorder are up-to-date and do not
    /// grow unboundedly.
    ///
    /// Nothing calls this for you. [`collect`](Self::collect) also performs it as a side effect,
    /// so a process that collects regularly needs nothing else -- but a process that collects
    /// rarely, or not at all, accumulates rolling-summary data indefinitely until something
    /// calls this. Either call it on your own schedule, or use
    /// [`spawn_upkeep`](Self::spawn_upkeep) to run it on a dedicated thread.
    ///
    /// ```
    /// use metrics_collector_prometheus::snapshot::MetricValue;
    /// use metrics_collector_prometheus::PrometheusCollectorBuilder;
    ///
    /// let recorder = PrometheusCollectorBuilder::new().build();
    /// let handle = recorder.handle();
    /// metrics::with_local_recorder(&recorder, || {
    ///     metrics::histogram!("latency").record(1.0);
    /// });
    ///
    /// // `collect` (below) drains the same buffered samples on its own, so this
    /// // call has no effect this example can observe in isolation -- that
    /// // redundancy is exactly why a process that collects regularly needs
    /// // nothing else. Its actual purpose is bounding memory when `collect`
    /// // is *not* called for a while, which a synchronous example can't show.
    /// handle.run_upkeep();
    ///
    /// let snapshot = handle.collect();
    /// let family = snapshot.families.iter().find(|f| f.name == "latency").unwrap();
    /// assert!(matches!(family.metrics[0].value, MetricValue::Summary(_)));
    /// ```
    pub fn run_upkeep(&self) {
        self.inner.run_upkeep();
    }

    /// Runs [`run_upkeep`](Self::run_upkeep) on a background thread every
    /// `interval`, until the returned guard is dropped.
    ///
    /// Note that dropping the guard blocks; see [`UpkeepGuard`](crate::UpkeepGuard).
    pub fn spawn_upkeep(&self, interval: std::time::Duration) -> crate::upkeep::UpkeepGuard {
        crate::upkeep::spawn(self.clone(), interval)
    }
}
