mod accessibility;
mod candidate;
mod page_dom;
mod resolver;
mod shadow_segment;

pub use candidate::{Candidate, CandidateState};
pub use resolver::{
    rank_candidates, resolve_candidates, ResolutionDecision, ResolutionError, ResolutionPolicy,
};

pub use accessibility::{
    accessibility_alignment_unnecessary, accessibility_candidates, apply_accessibility_alignment,
};

/// In-page collection shared by Chromium and Firefox transport adapters.
pub fn candidate_gather_function() -> &'static str {
    static SCRIPT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| {
        include_str!("candidate_gather.js")
            .replace("__CONTROL_LABEL_FUNCTION__", control_label_function())
    })
}

/// Returns focused control JSON, null, or the active frame's native reference
/// so the adapter can continue in the child document, even across origins.
pub fn focused_control_function() -> &'static str {
    static SCRIPT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| {
        format!(
            r#"function focusedControl(doc, frameRef) {{
                let el = doc.activeElement;
                while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
                if (!el || el === doc.body || el === doc.documentElement) return null;
                if (el.localName === 'iframe' || el.localName === 'frame') return frameRef(el);
                const gather = ({});
                const control = gather(el.getRootNode(), {{element: el, redact: true}}).candidates[0];
                return JSON.stringify({{tag: control.tag, role: control.role || null, name: control.name || null}});
            }}"#,
            candidate_gather_function()
        )
    })
}

/// Associated label text without the labelled control's own value or options.
pub fn control_label_function() -> &'static str {
    include_str!("control_label.js")
        .strip_prefix("export ")
        .expect("control label module exports its page function")
}

pub use page_dom::{
    composed_query_all_function, composed_query_function, decode_enclosing_dialog,
    enclosing_dialog_script, ELEMENT_VISIBILITY_SCRIPT,
};
pub use shadow_segment::{
    exact_target_selector, resolve_shadow_segment, shadow_probe_error, shadow_segment_descriptor,
    shadow_segment_function,
};

/// The attribute a form snapshot stamps on each control it reports. An
/// element keeps its number across snapshots.
pub const CONTROL_STAMP_ATTRIBUTE: &str = "data-bobby-control";

/// The text a form snapshot reports for a control holding `value`: each
/// control character, a line break included, reads as a space.
pub fn snapshot_text(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The target a snapshot returns for a stamped control: role, name and stamp.
/// The stamp decides over the name and ordinal while an element carries it.
pub fn is_stamped_control_target(target: &types::TargetSpec) -> bool {
    target
        .role
        .as_deref()
        .is_some_and(|role| !role.trim().is_empty())
        && target.accessible_name.is_some()
        && target.attributes.contains_key(CONTROL_STAMP_ATTRIBUTE)
        && target.attributes.iter().all(|(name, value)| {
            name == CONTROL_STAMP_ATTRIBUTE || (name == "type" && value == "file")
        })
        && target.css.is_none()
        && target.test_id.is_none()
        && target.label.is_none()
        && target.text.is_none()
        && !target.allow_best_match
}

/// Whether the stamp alone picks a stamped target's element among `candidates`.
pub fn control_stamp_decides(target: &types::TargetSpec, candidates: &[Candidate]) -> bool {
    is_stamped_control_target(target)
        && (target.accessible_name.as_deref() == Some("")
            || candidates.iter().any(|candidate| {
                candidate.attributes.get(CONTROL_STAMP_ATTRIBUTE)
                    == target.attributes.get(CONTROL_STAMP_ATTRIBUTE)
            }))
}

/// The name and ordinal a named stamped target resolves by once no element
/// carries its stamp.
pub fn without_control_stamp(target: &types::TargetSpec) -> Option<types::TargetSpec> {
    (is_stamped_control_target(target) && target.accessible_name.as_deref() != Some("")).then(
        || {
            let mut semantic = target.clone();
            semantic.attributes.remove(CONTROL_STAMP_ATTRIBUTE);
            semantic
        },
    )
}

/// The selector of the element a stamped target names.
pub fn control_stamp_selector(target: &types::TargetSpec) -> Option<String> {
    is_stamped_control_target(target)
        .then(|| target.attributes.get(CONTROL_STAMP_ATTRIBUTE))
        .flatten()
        .map(|stamp| {
            format!(
                "[{CONTROL_STAMP_ATTRIBUTE}=\"{}\"]",
                stamp.replace('\\', "\\\\").replace('"', "\\\"")
            )
        })
}

/// An unnamed frame or shadow hop. An empty name can never match a frame, so it means any.
pub fn hop_spec(segment: &types::SemanticTargetSegment) -> types::TargetSpec {
    types::TargetSpec {
        role: Some(segment.role.clone()),
        accessible_name: unnamed_hop_name(&segment.accessible_name),
        ordinal: segment.ordinal,
        ..types::TargetSpec::default()
    }
}

/// Empty hop names are unnamed. Ranking treats them as absent.
pub fn unnamed_hop_name(name: &str) -> Option<String> {
    (!name.is_empty()).then(|| name.to_owned())
}

/// A frame hop that arrived with a snapshot's empty name, ranked the same way as [`hop_spec`].
pub fn normalize_frame_hop(hop: &types::TargetSpec) -> types::TargetSpec {
    let mut hop = hop.clone();
    if hop.accessible_name.as_deref() == Some("") {
        hop.accessible_name = None;
    }
    hop
}

/// A control as the resolver reads it. The control keeps an empty name (a file input).
/// Its frame and shadow hops do not.
pub fn control_target_spec(target: &types::FormControlTarget) -> types::TargetSpec {
    let segment = |segment: &types::SemanticTargetSegment| Box::new(hop_spec(segment));
    types::TargetSpec {
        role: Some(target.role.clone()),
        attributes: (*target.attributes).clone(),
        accessible_name: Some(target.accessible_name.clone()),
        ordinal: target.ordinal,
        frame_path: target.frame_path.iter().map(segment).collect(),
        shadow_path: target.shadow_path.iter().map(segment).collect(),
        ..types::TargetSpec::default()
    }
}

/// The exact structural target a snapshot returns for an unnamed native file input.
pub fn is_unnamed_file_target(target: &types::TargetSpec) -> bool {
    target.role.as_deref() == Some("button")
        && target.accessible_name.as_deref() == Some("")
        && target.attributes.len() == 1
        && target.attributes.get("type").map(String::as_str) == Some("file")
        && target.css.is_none()
        && target.test_id.is_none()
        && target.label.is_none()
        && target.text.is_none()
        && !target.allow_best_match
}

#[cfg(test)]
mod hop_tests {
    use super::{control_target_spec, hop_spec, normalize_frame_hop};

    #[test]
    fn an_empty_hop_name_means_any_frame() {
        let unnamed = hop_spec(&types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: String::new(),
            ordinal: Some(1),
        });
        assert_eq!(unnamed.role.as_deref(), Some("iframe"));
        assert_eq!(unnamed.accessible_name, None);
        assert_eq!(unnamed.ordinal, Some(1));

        let named = hop_spec(&types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: "Widget".into(),
            ordinal: None,
        });
        assert_eq!(named.accessible_name.as_deref(), Some("Widget"));
    }

    #[test]
    fn a_control_keeps_an_empty_name_and_its_hops_do_not() {
        let target = types::FormControlTarget {
            attributes: Box::default(),
            role: "button".into(),
            accessible_name: String::new(),
            ordinal: None,
            frame_path: vec![types::SemanticTargetSegment {
                role: "iframe".into(),
                accessible_name: String::new(),
                ordinal: None,
            }],
            shadow_path: Vec::new(),
            snapshot_ref: None,
        };
        let spec = control_target_spec(&target);
        assert_eq!(spec.accessible_name.as_deref(), Some(""));
        assert_eq!(spec.frame_path[0].accessible_name, None);
        let arrived = types::TargetSpec {
            accessible_name: Some(String::new()),
            ..types::TargetSpec::default()
        };
        assert_eq!(normalize_frame_hop(&arrived).accessible_name, None);
    }
}
