use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::{Mutex, PoisonError, RwLock};

use indexmap::IndexMap;
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use metrics_util::registry::{Recency, Registry};

use crate::distribution::{Distribution, DistributionBuilder};
use crate::naming::sanitize_metric_name;
use crate::registry::GenerationalAtomicStorage;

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

    /// Returns `true` if the label set is empty.
    // Not called anywhere in-crate now that `LabelSet` is `pub(crate)` rather than the exporter's
    // public API surface. Kept for parity with the rest of the type's small API.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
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
    // No longer read anywhere: it only ever gated whether a unit was folded into a *rendered
    // text* name, and the text renderer is gone. Kept so `PrometheusCollectorBuilder`'s deprecated
    // `set_enable_unit_suffix` (see its own `TODO` about merging into `enable_recommended_naming`)
    // still has a field to write into without changing its public signature in this task.
    #[allow(dead_code)]
    pub enable_unit_suffix: bool,
    pub counter_suffix: Option<&'static str>,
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

    fn render_snapshot_and_descriptions(&self) -> crate::snapshot::RenderedMetrics {
        self.commit_outstanding_description_writes();
        crate::snapshot::render_snapshot_and_descriptions(
            self.get_recent_metrics(),
            self.read_handle(),
            self.counter_suffix,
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
/// builder methods on [`PrometheusCollectorBuilder`](crate::PrometheusCollectorBuilder) for building and installing
/// the recorder/exporter.
#[derive(Debug)]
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
/// it renders a snapshot of the current metrics as a structured representation for the caller to
/// consume or convert into a wire format of their choosing.
#[derive(Clone, Debug)]
pub struct CollectorHandle {
    inner: Arc<Inner>,
}

impl CollectorHandle {
    /// Takes a snapshot of the metrics held by the recorder, along with their
    /// descriptions, and returns a structured representation of that data.
    pub fn render_snapshot_and_descriptions(&self) -> crate::snapshot::RenderedMetrics {
        self.inner.render_snapshot_and_descriptions()
    }

    /// Performs upkeeping operations to ensure metrics held by recorder are up-to-date and do not
    /// grow unboundedly.
    pub fn run_upkeep(&self) {
        self.inner.run_upkeep();
    }
}
