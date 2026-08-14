//! Sanitization and naming policy for Prometheus metric names, label keys, and label values.

use std::borrow::Cow;

use metrics::Unit;

/// Controls how [`exposition_name`] decorates a raw metric name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct NamingOptions {
    /// Suffix appended to counter families when absent, e.g. `Some("total")`.
    pub counter_suffix: Option<Cow<'static, str>>,
    /// Whether a registered unit contributes a suffix to the name.
    pub enable_unit_suffix: bool,
}

/// `Serialize`/`Deserialize` for [`NamingOptions`], hand-written rather than
/// derived.
///
/// `counter_suffix` is a `Cow<'static, str>`: a derive would have
/// `serde_derive` notice the `'static` lifetime in the field type and pin
/// the generated impl to `Deserialize<'static>` instead of a generic
/// `Deserialize<'de>`, which then fails to satisfy the generic bound
/// `NamingOptions: Deserialize<'de>` needed everywhere this type is embedded
/// (e.g. in [`MetricSnapshot`](crate::snapshot::MetricSnapshot)). Routing
/// through an owned-`String` wire representation sidesteps that: a
/// deserialized value always becomes `Cow::Owned`, which satisfies
/// `Cow<'static, str>` without borrowing anything from the deserializer.
#[cfg(feature = "serde")]
mod naming_options_serde {
    use serde::{Deserialize, Serialize};

    use super::NamingOptions;

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    struct Repr {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        counter_suffix: Option<String>,
        #[serde(default)]
        enable_unit_suffix: bool,
    }

    impl Serialize for NamingOptions {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            Repr {
                counter_suffix: self.counter_suffix.as_deref().map(str::to_owned),
                enable_unit_suffix: self.enable_unit_suffix,
            }
            .serialize(serializer)
        }
    }

    impl<'de> Deserialize<'de> for NamingOptions {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let repr = Repr::deserialize(deserializer)?;
            Ok(NamingOptions {
                counter_suffix: repr.counter_suffix.map(std::borrow::Cow::Owned),
                enable_unit_suffix: repr.enable_unit_suffix,
            })
        }
    }
}

impl NamingOptions {
    /// Prometheus conventions: `_total` on counters, unit suffixes enabled --
    /// unlike [`NamingOptions::default`], which decorates nothing.
    pub fn prometheus() -> Self {
        Self { counter_suffix: Some(Cow::Borrowed("total")), enable_unit_suffix: true }
    }
}

impl Default for NamingOptions {
    /// Decorates nothing, so a caller who has not considered naming gets the
    /// raw name back rather than a silently modified one -- unlike
    /// [`NamingOptions::prometheus`], which opts into a `_total` counter
    /// suffix and unit suffixes.
    ///
    /// ```
    /// use metrics_collector_prometheus::naming::NamingOptions;
    ///
    /// assert_eq!(NamingOptions::default().counter_suffix, None);
    /// assert_eq!(NamingOptions::prometheus().counter_suffix.as_deref(), Some("total"));
    /// ```
    fn default() -> Self {
        Self { counter_suffix: None, enable_unit_suffix: false }
    }
}

/// Sanitizes `raw` and applies Prometheus naming conventions to it.
///
/// [`MetricFamily::name`](crate::snapshot::MetricFamily::name) already holds a sanitized name --
/// no unit suffix, no `_total` -- so sanitizing it again here is a no-op: [`sanitize_metric_name`]
/// is idempotent. This function sanitizes unconditionally anyway, which costs collector output
/// nothing and makes it safe to call directly on a hand-built or deserialized `MetricFamily`
/// whose `name` was never validated. Beyond sanitizing, this function adds a unit suffix and a
/// counter suffix on demand, controlled by `opts`.
///
/// **The unit is inserted before a known suffix, not appended.** A counter named
/// `http_request` with `Unit::Seconds` and [`NamingOptions::prometheus`]'s `_total` suffix
/// becomes `http_request_seconds_total`, not `http_request_total_seconds`. The same splice
/// applies when the raw name already ends in `_sum`, `_count`, or `_bucket`.
///
/// ```
/// use metrics::Unit;
/// use metrics_collector_prometheus::naming::{exposition_name, NamingOptions};
/// use metrics_collector_prometheus::snapshot::MetricKind;
/// use metrics_collector_prometheus::PrometheusCollectorBuilder;
///
/// // A recorder built with Prometheus naming, so `snapshot.naming` below actually carries
/// // the `_total`/unit-suffix configuration this example then applies.
/// let recorder =
///     PrometheusCollectorBuilder::new().with_naming(NamingOptions::prometheus()).build();
/// metrics::with_local_recorder(&recorder, || {
///     metrics::describe_counter!("http_request", Unit::Seconds, "");
///     metrics::counter!("http_request").increment(1);
/// });
///
/// let snapshot = recorder.handle().collect();
/// let family = &snapshot.families[0];
///
/// // `kind_is_counter` and the options both come from the snapshot itself, not from a
/// // hardcoded `true` or a freshly built `NamingOptions` -- the flag must match the
/// // family's actual kind, or a gauge picks up a `_total` suffix it should never get.
/// assert_eq!(
///     exposition_name(
///         &family.name,
///         family.unit,
///         family.kind == MetricKind::Counter,
///         &snapshot.naming,
///     ),
///     "http_request_seconds_total",
/// );
/// ```
pub fn exposition_name(
    raw: &str,
    unit: Option<Unit>,
    kind_is_counter: bool,
    opts: &NamingOptions,
) -> String {
    let mut buffer = sanitize_metric_name(raw);
    if let (true, Some(unit)) = (opts.enable_unit_suffix, unit) {
        add_unit_if_missing(&mut buffer, unit);
    }
    if kind_is_counter {
        if let Some(suffix) = opts.counter_suffix.as_deref() {
            add_suffix_if_missing(&mut buffer, suffix);
        }
    }
    buffer
}

/// Adds a suffix to the metric name if it is not already in the name.
fn add_suffix_if_missing(buffer: &mut String, suffix: &str) {
    if !buffer.ends_with(suffix) {
        buffer.push('_');
        buffer.push_str(suffix);
    }
}

/// Adds a unit to the metric name if it is not already in the name.
/// If the metric ends with a known suffix, we try to insert the unit before the suffix.
/// Otherwise, we append the unit to the end of the metric name.
fn add_unit_if_missing(buffer: &mut String, unit: Unit) {
    const KNOWN_SUFFIXES: [&str; 4] = ["_sum", "_count", "_bucket", "_total"];

    let unit = match unit {
        Unit::Count => {
            // For count, we don't suffix the unit.
            return;
        }
        Unit::Percent => "ratio",
        unit => unit.as_str(),
    };

    let mut handled = false;
    for suffix in KNOWN_SUFFIXES {
        if buffer.ends_with(suffix) {
            let suffix_pos = buffer.len() - suffix.len();
            // Check if name before suffix already has the unit
            if !&buffer[..suffix_pos].ends_with(unit) {
                buffer.insert(suffix_pos, '_');
                buffer.insert_str(suffix_pos + 1, unit);
            }
            handled = true;
            break;
        }
    }
    if !handled && !buffer.ends_with(unit) {
        buffer.push('_');
        buffer.push_str(unit);
    }
}

/// Sanitizes a metric name to be valid under the Prometheus [data model].
///
/// [data model]: https://prometheus.io/docs/concepts/data_model/#metric-names-and-labels
pub fn sanitize_metric_name(name: &str) -> String {
    // The first character must be [a-zA-Z_:], and all subsequent characters must be [a-zA-Z0-9_:].
    name.chars()
        .enumerate()
        .map(|(i, c)| {
            if i == 0 && valid_metric_name_start_character(c)
                || i != 0 && valid_metric_name_character(c)
            {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Sanitizes a label key to be valid under the Prometheus [data model].
///
/// [data model]: https://prometheus.io/docs/concepts/data_model/#metric-names-and-labels
pub fn sanitize_label_key(key: &str) -> String {
    // The first character must be [a-zA-Z_], and all subsequent characters must be [a-zA-Z0-9_].
    key.chars()
        .enumerate()
        .map(|(i, c)| {
            if i == 0 && valid_label_key_start_character(c)
                || i != 0 && valid_label_key_character(c)
            {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A label key made safe for Prometheus exposition.
///
/// Applies [`sanitize_label_key`], then prefixes a third underscore onto a key
/// beginning with two, because Prometheus reserves the `__` prefix for its own
/// internal labels and the collision is otherwise silent.
pub fn exposition_label_key(key: &str) -> String {
    let sanitized = sanitize_label_key(key);
    if sanitized.starts_with("__") {
        let mut out = String::with_capacity(sanitized.len() + 1);
        out.push('_');
        out.push_str(&sanitized);
        out
    } else {
        sanitized
    }
}

/// Sanitizes a label value to be valid under the Prometheus [data model].
///
/// [data model]: https://prometheus.io/docs/concepts/data_model/#metric-names-and-labels
pub fn sanitize_label_value(value: &str) -> String {
    sanitize_label_value_or_description(value, false)
}

/// Sanitizes a metric description to be valid under the Prometheus [exposition format].
///
/// [exposition format]: https://github.com/prometheus/docs/blob/main/content/docs/instrumenting/exposition_formats.md#text-format-details
pub fn sanitize_description(value: &str) -> String {
    sanitize_label_value_or_description(value, true)
}

fn sanitize_label_value_or_description(value: &str, is_desc: bool) -> String {
    // All Unicode characters are valid, but backslashes, double quotes, and line feeds must be
    // escaped.
    let mut sanitized = String::with_capacity(value.len());

    let mut previous_backslash = false;
    for c in value.chars() {
        match c {
            // Any raw newlines get escaped, period.
            '\n' => sanitized.push_str("\\n"),
            // Any double quote we see gets escaped, but only for label values, not descriptions.
            '"' if !is_desc => {
                previous_backslash = false;
                sanitized.push_str("\\\"");
            }
            // If we see a backslash, we might be either seeing one that is being used to escape
            // something, or seeing one that has being escaped. If our last character was a
            // backslash, then we know this one has already been escaped, and we just emit the
            // escaped backslash.
            '\\' => {
                if previous_backslash {
                    // This backslash was preceded by another backslash, so we can safely emit an
                    // escaped backslash.
                    sanitized.push_str("\\\\");
                }

                // This may or may not be a backslash that is about to escape something else, so if
                // we toggle the value here: if it was false, then we're marking ourselves as having
                // seen a previous backslash (duh) or we just emitted an escaped backslash and now
                // we're clearing the flag.
                previous_backslash = !previous_backslash;
            }
            c => {
                // If we had a backslash in holding, and we're here, we know it wasn't escaping
                // something we care about, so it's on its own, and we emit an escaped backslash,
                // before emitting the actual character we're handling.
                if previous_backslash {
                    previous_backslash = false;
                    sanitized.push_str("\\\\");
                }
                sanitized.push(c);
            }
        }
    }

    // Handle any dangling backslash by writing it out in an escaped fashion.
    if previous_backslash {
        sanitized.push_str("\\\\");
    }

    sanitized
}

#[inline]
fn valid_metric_name_start_character(c: char) -> bool {
    // Essentially, needs to match the regex pattern of [a-zA-Z_:].
    c.is_ascii_alphabetic() || c == '_' || c == ':'
}

#[inline]
fn valid_metric_name_character(c: char) -> bool {
    // Essentially, needs to match the regex pattern of [a-zA-Z0-9_:].
    c.is_ascii_alphanumeric() || c == '_' || c == ':'
}

#[inline]
fn valid_label_key_start_character(c: char) -> bool {
    // Essentially, needs to match the regex pattern of [a-zA-Z_].
    c.is_ascii_alphabetic() || c == '_'
}

#[inline]
fn valid_label_key_character(c: char) -> bool {
    // Essentially, needs to match the regex pattern of [a-zA-Z0-9_].
    c.is_ascii_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use crate::naming::{
        exposition_label_key, exposition_name, sanitize_description, sanitize_label_key,
        sanitize_label_value, sanitize_metric_name, valid_label_key_character,
        valid_label_key_start_character, valid_metric_name_character,
        valid_metric_name_start_character, NamingOptions,
    };
    use proptest::prelude::*;

    #[test]
    fn test_sanitize_metric_name_known_cases() {
        let cases = &[
            ("*", "_"),
            ("\"", "_"),
            ("foo_bar", "foo_bar"),
            ("foo1_bar", "foo1_bar"),
            ("1foobar", "_foobar"),
            ("foo1:bar2", "foo1:bar2"),
            ("123", "_23"),
        ];

        for (input, expected) in cases {
            let result = sanitize_metric_name(input);
            assert_eq!(expected, &result);
        }
    }

    #[test]
    fn test_sanitize_label_key_known_cases() {
        let cases = &[
            ("*", "_"),
            ("\"", "_"),
            (":", "_"),
            ("foo_bar", "foo_bar"),
            ("1foobar", "_foobar"),
            ("__foobar", "__foobar"),
            ("foo1bar2", "foo1bar2"),
            ("123", "_23"),
        ];

        for (input, expected) in cases {
            let result = sanitize_label_key(input);
            assert_eq!(expected, &result);
        }
    }

    #[test]
    fn exposition_label_key_discriminates_ordering() {
        // "::foobar" does NOT start with "__" -- both leading characters are
        // colons, which are invalid in a label key. Sanitization replaces
        // each colon with an underscore, and only THEN does the result begin
        // with "__". This input is load-bearing: it is the only kind of case
        // that can tell "sanitize, then check" apart from "check, then
        // sanitize" -- an input that already starts with "__" (like
        // "__foobar") is invariant under both orderings, since
        // sanitize_label_key never touches underscores. Do not replace this
        // with a case that already starts with "__"; it would stop verifying
        // the ordering.
        assert_eq!(sanitize_label_key("::foobar"), "__foobar");
        assert_eq!(exposition_label_key("::foobar"), "___foobar");
    }

    #[test]
    fn test_sanitize_label_value_known_cases() {
        let cases = &[
            ("*", "*"),
            ("\"", "\\\""),
            ("\\", "\\\\"),
            ("\\\\", "\\\\"),
            ("\n", "\\n"),
            ("foo_bar", "foo_bar"),
            ("1foobar", "1foobar"),
        ];

        for (input, expected) in cases {
            let result = sanitize_label_value(input);
            assert_eq!(expected, &result);
        }
    }

    #[test]
    fn test_sanitize_description_known_cases() {
        let cases = &[
            ("*", "*"),
            ("\"", "\""),
            ("\\", "\\\\"),
            ("\\\\", "\\\\"),
            ("\n", "\\n"),
            ("foo_bar", "foo_bar"),
            ("1foobar", "1foobar"),
        ];

        for (input, expected) in cases {
            let result = sanitize_description(input);
            assert_eq!(expected, &result);
        }
    }

    proptest! {
        #[test]
        fn test_sanitize_metric_name(input in "[\n\"\\\\]?.*[\n\"\\\\]?") {
            let result = sanitize_metric_name(&input);
            let as_chars = result.chars().collect::<Vec<_>>();

            if let Some(c) = as_chars.first() {
                assert!(valid_metric_name_start_character(*c),
                    "first character of metric name was not valid");
            }

            assert!(as_chars.iter().all(|c| valid_metric_name_character(*c)),
                "invalid character in metric name");
        }

        #[test]
        fn test_sanitize_label_key(input in "[\n\"\\\\:]?.*[\n\"\\\\:]?") {
            let result = sanitize_label_key(&input);
            let as_chars = result.chars().collect::<Vec<_>>();

            if let Some(c) = as_chars.first() {
                assert!(valid_label_key_start_character(*c),
                    "first character of label key was not valid");
            }

            assert!(as_chars.iter().all(|c| valid_label_key_character(*c)),
                "invalid character in label key");
        }

        #[test]
        fn test_sanitize_label_value(input in "[\n\"\\\\]?.*[\n\"\\\\]?") {
            let result = sanitize_label_value(&input);

            // If any raw newlines are still present, then we messed up.
            assert!(!result.contains('\n'), "raw/unescaped newlines present");

            // We specifically remove instances of "\\" because we only care about dangling backslashes.
            let delayered_backslashes = result.replace("\\\\", "");
            let as_chars = delayered_backslashes.chars().collect::<Vec<_>>();

            // If the first character is a double quote, then we messed up.
            assert!(as_chars.first().map_or(true, |c| *c != '"'),
                "first character cannot be a double quote: {}", result);

            // Now look for unescaped characters in the rest of the string, in a windowed fashion.
            let contained_unescaped_chars = as_chars.as_slice()
                .windows(2)
                .any(|s| {
                    let first = s[0];
                    let second = s[1];

                    match (first, second) {
                        // If there's a double quote, it has to have been preceded by an escaping
                        // backslash.
                        (c, '"') => c != '\\',
                        // If there's a backslash, it can only be in front of an 'n' for escaping
                        // newlines.
                        ('\\', c) => c != 'n',
                        // Everything else is valid.
                        _ => false,
                    }
                });
            assert!(!contained_unescaped_chars, "invalid or missing escape detected");
        }

        #[test]
        fn test_sanitize_description(input in "[\n\"\\\\]?.*[\n\"\\\\]?") {
            let result = sanitize_description(&input);

            // If any raw newlines are still present, then we messed up.
            assert!(!result.contains('\n'), "raw/unescaped newlines present");

            // We specifically remove instances of "\\" because we only care about dangling backslashes.
            let delayered_backslashes = result.replace("\\\\", "");
            let as_chars = delayered_backslashes.chars().collect::<Vec<_>>();

            // Now look for unescaped characters in the rest of the string, in a windowed fashion.
            let contained_unescaped_chars = as_chars.as_slice()
                .windows(2)
                .any(|s| {
                    let first = s[0];
                    let second = s[1];

                    match (first, second) {
                        // If there's a backslash, it can only be in front of an 'n' for escaping
                        // newlines.
                        ('\\', c) => c != 'n',
                        // Everything else is valid.
                        _ => false,
                    }
                });
            assert!(!contained_unescaped_chars, "invalid or missing escape detected");
        }
    }

    #[test]
    fn exposition_name_table() {
        use metrics::Unit;

        let prom = NamingOptions::prometheus();
        let bare = NamingOptions::default();

        // (raw, unit, is_counter, opts, expected)
        let cases: &[(&str, Option<Unit>, bool, &NamingOptions, &str)] = &[
            // Default decorates nothing.
            ("http_request", Some(Unit::Seconds), true, &bare, "http_request"),
            // Counter suffix only, no unit registered.
            ("basic_counter", None, true, &prom, "basic_counter_total"),
            // The case that bites: the unit is inserted BEFORE the suffix.
            ("http_request", Some(Unit::Seconds), true, &prom, "http_request_seconds_total"),
            // The KNOWN_SUFFIXES branch: the raw name ALREADY ends in a known suffix,
            // so the unit is spliced in before it rather than appended.
            ("foo_total", Some(Unit::Bytes), true, &prom, "foo_bytes_total"),
            // Same branch, idempotent sub-case: the unit is already present before
            // the existing suffix, so nothing is inserted.
            ("foo_bytes_total", Some(Unit::Bytes), true, &prom, "foo_bytes_total"),
            // Idempotent when the suffix is already present.
            ("requests_total", None, true, &prom, "requests_total"),
            // Idempotent when the unit is already present.
            ("mem_used_bytes", Some(Unit::Bytes), false, &prom, "mem_used_bytes"),
            // Unit::Count contributes no suffix.
            ("items", Some(Unit::Count), true, &prom, "items_total"),
            // Gauges take the unit but never the counter suffix.
            ("mem_used", Some(Unit::Bytes), false, &prom, "mem_used_bytes"),
            // Unit suffix disabled independently of the counter suffix.
            (
                "http_request",
                Some(Unit::Seconds),
                true,
                &NamingOptions {
                    counter_suffix: Some(Cow::Borrowed("total")),
                    enable_unit_suffix: false,
                },
                "http_request_total",
            ),
        ];

        for (raw, unit, is_counter, opts, expected) in cases {
            assert_eq!(
                exposition_name(raw, *unit, *is_counter, opts),
                *expected,
                "raw={raw:?} unit={unit:?} is_counter={is_counter}"
            );
        }
    }
}
