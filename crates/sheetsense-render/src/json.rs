//! Compact and pretty-printed JSON serialization for [`StructuredDiff`].

use sheetsense_core::StructuredDiff;

use crate::error::RenderError;

/// Serializes a [`StructuredDiff`] into a compact single-line JSON string.
pub fn render_json(diff: &StructuredDiff) -> Result<String, RenderError> {
    serde_json::to_string(diff).map_err(RenderError::from)
}

/// Serializes a [`StructuredDiff`] into a human-readable pretty-printed JSON string.
pub fn render_json_pretty(diff: &StructuredDiff) -> Result<String, RenderError> {
    serde_json::to_string_pretty(diff).map_err(RenderError::from)
}

#[cfg(test)]
mod tests {
    use sheetsense_core::{compare_tables, CompareOptions, DenseTable};

    use super::*;

    fn make_table(rows: &[&[&str]]) -> DenseTable {
        DenseTable::new(
            rows.iter()
                .map(|r| r.iter().map(|s| (*s).to_string()).collect())
                .collect(),
        )
    }

    #[test]
    fn render_json_and_pretty_round_trip_structured_diff() {
        let left = make_table(&[
            &["id", "name", "legacy"],
            &["1", "Alice", "x"],
            &["2", "Bob", "y"],
        ]);
        let right = make_table(&[
            &["id", "full_name", "extra"],
            &["2", "Bobby", "z1"],
            &["1", "Alice", "z2"],
            &["3", "Carol", "z3"],
        ]);

        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let compact = render_json(&diff).expect("compact JSON serialization should succeed");
        assert!(!compact.contains('\n'));
        let decoded_compact: StructuredDiff =
            serde_json::from_str(&compact).expect("compact JSON should deserialize cleanly");
        assert_eq!(decoded_compact, diff);

        let pretty = render_json_pretty(&diff).expect("pretty JSON serialization should succeed");
        assert!(pretty.contains('\n'));
        let decoded_pretty: StructuredDiff =
            serde_json::from_str(&pretty).expect("pretty JSON should deserialize cleanly");
        assert_eq!(decoded_pretty, diff);
    }

    #[test]
    fn render_json_handles_empty_diff() {
        let empty = DenseTable::empty();
        let diff = compare_tables(&empty, &empty, &CompareOptions::default()).structured;

        let json = render_json(&diff).expect("empty diff JSON serialization should succeed");
        let round_trip: StructuredDiff =
            serde_json::from_str(&json).expect("empty diff JSON should deserialize cleanly");
        assert_eq!(round_trip, diff);
        assert!(round_trip.is_empty());
    }
}
