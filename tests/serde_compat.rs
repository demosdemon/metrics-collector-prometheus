#![cfg(feature = "serde")]

use metrics_collector_prometheus::snapshot::{
    LabelPair, Metric, MetricFamily, MetricKind, MetricSnapshot, MetricValue,
};

fn sample() -> MetricSnapshot {
    let mut family = MetricFamily::new("http_request", MetricKind::Counter);
    family.help = Some("Requests served".to_owned());
    family.unit = Some(metrics::Unit::Seconds);
    family.metrics = vec![Metric::new(
        vec![LabelPair::new("region", "us")],
        MetricValue::Counter(7),
    )];
    MetricSnapshot::new(vec![family], Default::default())
}

#[test]
fn snapshot_roundtrips() {
    let original = sample();
    let json = serde_json::to_string(&original).unwrap();
    let parsed: MetricSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(original, parsed);
}

#[test]
fn unit_roundtrips_through_its_string_form() {
    let json = serde_json::to_string(&sample()).unwrap();
    assert!(json.contains("seconds"), "unit must serialize via Unit::as_str: {}", json);
    let parsed: MetricSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.families[0].unit, Some(metrics::Unit::Seconds));
}

#[test]
fn unknown_field_is_ignored() {
    // Written by a newer version carrying a field this reader does not know.
    let json = r#"{"label":"region","value":"us","from_the_future":1}"#;
    let pair: LabelPair = serde_json::from_str(json).unwrap();
    assert_eq!(pair.label, "region");
}

#[test]
fn unknown_variant_is_a_hard_error() {
    let err = serde_json::from_str::<MetricValue>(r#"{"state_set":{"a":1}}"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown variant"), "got: {}", err);
}

#[test]
fn historical_fixtures_still_deserialize() {
    // Append-only. Every released version commits a fixture here, and every
    // later version must keep parsing all of them. Never edit a fixture to
    // make this pass -- that is the exact failure it exists to catch.
    for entry in std::fs::read_dir("tests/fixtures").unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        serde_json::from_str::<MetricSnapshot>(&text)
            .unwrap_or_else(|e| panic!("fixture {} no longer parses: {e}", path.display()));
    }
}
