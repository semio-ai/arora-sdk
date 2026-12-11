//! Outputs against their records.

use std::collections::BTreeMap;

use serde_json::Value as Json;

use crate::fixture::{Outputs, Tolerances};

/// Every way `actual` departs from the record `expected`, one line each.
///
/// Each recorded output is compared with the output of the same key, within
/// its value kind's tolerance. Outputs the record does not hold are not
/// compared.
pub(crate) fn mismatches(
    expected: &Outputs,
    actual: &BTreeMap<String, Json>,
    tolerances: &Tolerances,
) -> Vec<String> {
    let mut found = Vec::new();
    for (&kind, records) in expected {
        let tolerance = tolerances.of(kind);
        for (key, record) in records {
            match actual.get(key) {
                Some(value) => compare(&format!("`{key}`"), record, value, tolerance, &mut found),
                None => found.push(format!("`{key}` is missing")),
            }
        }
    }
    found
}

/// Compares `value` with `record`: numbers within `tolerance`, arrays item
/// by item, objects field by field, anything else for equality.
fn compare(at: &str, record: &Json, value: &Json, tolerance: f64, found: &mut Vec<String>) {
    match (record, value) {
        (Json::Number(r), Json::Number(v)) => {
            let (r, v) = (
                r.as_f64().unwrap_or(f64::NAN),
                v.as_f64().unwrap_or(f64::NAN),
            );
            let off = (r - v).abs();
            if off.is_nan() || off > tolerance {
                found.push(format!("{at}: recorded {r}, got {v}"));
            }
        }
        (Json::Array(r), Json::Array(v)) if r.len() == v.len() => {
            for (i, (r, v)) in r.iter().zip(v).enumerate() {
                compare(&format!("{at}[{i}]"), r, v, tolerance, found);
            }
        }
        (Json::Array(r), Json::Array(v)) => {
            found.push(format!(
                "{at}: recorded a length of {}, got {}",
                r.len(),
                v.len()
            ));
        }
        (Json::Object(r), Json::Object(v)) => {
            for (field, r) in r {
                match v.get(field) {
                    Some(v) => compare(&format!("{at}.{field}"), r, v, tolerance, found),
                    None => found.push(format!("{at}.{field} is missing")),
                }
            }
            for field in v.keys().filter(|field| !r.contains_key(*field)) {
                found.push(format!("{at}.{field} is not in the record"));
            }
        }
        _ if record == value => {}
        _ => found.push(format!("{at}: recorded {record}, got {value}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::ValueKind;
    use serde_json::json;

    fn outputs(kind: ValueKind, key: &str, value: Json) -> Outputs {
        BTreeMap::from([(kind, BTreeMap::from([(key.to_string(), value)]))])
    }

    fn actual(key: &str, value: Json) -> BTreeMap<String, Json> {
        BTreeMap::from([(key.to_string(), value)])
    }

    #[test]
    fn numbers_match_within_their_kinds_tolerance() {
        let tolerances = Tolerances {
            closed_form: 1e-9,
            solve: 1e-6,
        };
        let solved = outputs(ValueKind::Solve, "q", json!([0.5, 1.0]));
        assert!(mismatches(&solved, &actual("q", json!([0.5000005, 1.0])), &tolerances).is_empty());
        assert_eq!(
            mismatches(&solved, &actual("q", json!([0.500002, 1.0])), &tolerances),
            ["`q`[0]: recorded 0.5, got 0.500002"]
        );

        let closed = outputs(ValueKind::ClosedForm, "q", json!(0.5));
        assert_eq!(
            mismatches(&closed, &actual("q", json!(0.5000005)), &tolerances).len(),
            1
        );

        // An exact number matches however it is written.
        let exact = outputs(ValueKind::Exact, "n", json!(3));
        assert!(mismatches(&exact, &actual("n", json!(3.0)), &tolerances).is_empty());
        assert_eq!(
            mismatches(&exact, &actual("n", json!(3.000001)), &tolerances).len(),
            1
        );
    }

    #[test]
    fn a_missing_or_reshaped_output_does_not_match() {
        let tolerances = Tolerances::default();
        let record = outputs(
            ValueKind::Exact,
            "chain",
            json!({"ids": ["a", "b"], "kind": "serial"}),
        );
        assert_eq!(
            mismatches(&record, &BTreeMap::new(), &tolerances),
            ["`chain` is missing"]
        );
        assert_eq!(
            mismatches(
                &record,
                &actual("chain", json!({"ids": ["a"], "kinds": "serial"})),
                &tolerances
            ),
            [
                "`chain`.ids: recorded a length of 2, got 1",
                "`chain`.kind is missing",
                "`chain`.kinds is not in the record",
            ]
        );
        // A limit a joint does not state is recorded as null.
        let limit = outputs(ValueKind::ClosedForm, "max", Json::Null);
        assert_eq!(
            mismatches(&limit, &actual("max", json!(1.5)), &tolerances),
            ["`max`: recorded null, got 1.5"]
        );
        // Outputs the record does not hold are not compared.
        let mut more = actual("chain", json!({"ids": ["a", "b"], "kind": "serial"}));
        more.insert("other".into(), json!(1));
        assert!(mismatches(&record, &more, &tolerances).is_empty());
    }
}
