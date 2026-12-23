//! Shared inspect assembly for Chromium and Firefox.
//!
//! Adapters supply live text. This module bounds that text, records
//! truncation, appends listed form values, and redacts secrets.

use types::FormSnapshot;

use crate::form_values::{with_form_values, FORM_VALUES_HEADING};
use crate::secret_material::redact_secret_material;
use crate::MAX_INSPECT_TEXT_CHARS;

/// Cut `text` at [`MAX_INSPECT_TEXT_CHARS`] on a character boundary.
pub fn bound_text(text: &str) -> (String, bool) {
    let mut chars = text.chars();
    let bounded: String = chars.by_ref().take(MAX_INSPECT_TEXT_CHARS).collect();
    (bounded, chars.next().is_some())
}

/// Redact and bound the observed text before adding separately filtered form
/// values. `truncated` stays true if the adapter already cut the text.
pub fn finish_text(text: String, truncated: bool) -> (String, bool) {
    let (bounded, cut) = bound_text(&redact_secret_material(text));
    (bounded, truncated || cut)
}

/// Append Chromium-style listed field values from a form snapshot.
pub fn with_snapshot_form_values(text: String, snapshot: &FormSnapshot) -> String {
    with_form_values(text, snapshot)
}

/// Heading used when inspect lists filled fields.
pub fn form_values_heading() -> &'static str {
    FORM_VALUES_HEADING
}

#[cfg(test)]
mod tests {
    use super::{bound_text, finish_text};
    use crate::MAX_INSPECT_TEXT_CHARS;

    #[test]
    fn bound_text_marks_over_cap_as_truncated() {
        let text = "x".repeat(MAX_INSPECT_TEXT_CHARS + 8);
        let (bounded, truncated) = bound_text(&text);
        assert!(truncated);
        assert_eq!(bounded.chars().count(), MAX_INSPECT_TEXT_CHARS);
    }

    #[test]
    fn finish_text_keeps_an_adapter_truncation_flag() {
        let (text, truncated) = finish_text("kept".into(), true);
        assert_eq!(text, "kept");
        assert!(truncated);
    }
}
