use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use types::{
    AccessibilityNode, AccessibilitySnapshotCommand, AccessibilityTarget, CaptureScreenshotCommand,
    ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand, ClickCommand, CommandError,
    ControlActionCommand, ErrorCode, ErrorLayer, Evidence, InspectCommand, IntentCommand,
    IntentHints, PressKeyCommand, PrimitiveCommand, RuntimeCommand, ScreenshotMode, TargetSpec,
    TypeTextCommand, UploadAndConfirmCommand, UploadFilesCommand, WaitCondition, WaitForCommand,
};

#[derive(Clone, Default)]
pub(crate) struct SnapshotRefs {
    inner: Arc<Mutex<SnapshotRefState>>,
}

#[derive(Default)]
struct SnapshotRefState {
    next: u64,
    pages: HashMap<types::PageId, HashMap<String, AccessibilityTarget>>,
}

impl SnapshotRefs {
    pub(crate) fn remember(&self, page_id: &types::PageId, nodes: &mut [AccessibilityNode]) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut refs = HashMap::new();
        assign_refs(nodes, &mut state.next, &mut refs);
        state.pages.insert(page_id.clone(), refs);
    }

    pub(crate) fn resolve_command(
        &self,
        page_id: Option<&types::PageId>,
        command: &mut RuntimeCommand,
    ) -> Result<(), CommandError> {
        let Some(page_id) = page_id else {
            return Ok(());
        };
        match command {
            RuntimeCommand::Primitive(primitive) => self.resolve_primitive(page_id, primitive),
            RuntimeCommand::Intent(intent) => self.resolve_intent(page_id, intent),
        }
    }

    fn resolve_primitive(
        &self,
        page_id: &types::PageId,
        command: &mut PrimitiveCommand,
    ) -> Result<(), CommandError> {
        match command {
            PrimitiveCommand::Inspect(InspectCommand { target, .. })
            | PrimitiveCommand::AccessibilitySnapshot(AccessibilitySnapshotCommand {
                target,
                ..
            })
            | PrimitiveCommand::Click(ClickCommand { target, .. })
            | PrimitiveCommand::TypeText(TypeTextCommand { target, .. })
            | PrimitiveCommand::PressKey(PressKeyCommand { target, .. })
            | PrimitiveCommand::UploadFiles(UploadFilesCommand { target, .. })
            | PrimitiveCommand::ClickAndWaitForPopup(ClickAndWaitForPopupCommand {
                target, ..
            })
            | PrimitiveCommand::ClickAndWaitForDownload(ClickAndWaitForDownloadCommand {
                target,
                ..
            }) => self.resolve_optional(page_id, target),
            PrimitiveCommand::UploadAndConfirm(UploadAndConfirmCommand {
                upload,
                expected_state,
            }) => {
                self.resolve_optional(page_id, &mut upload.target)?;
                self.resolve_wait(page_id, expected_state)
            }
            PrimitiveCommand::WaitFor(WaitForCommand { condition, .. }) => {
                self.resolve_condition(page_id, condition)
            }
            PrimitiveCommand::CaptureScreenshot(CaptureScreenshotCommand {
                mode: ScreenshotMode::Element { target },
                ..
            }) => self.resolve_target(page_id, target),
            PrimitiveCommand::ControlAction(ControlActionCommand { target, .. }) => {
                self.resolve_form_target(page_id, target)
            }
            _ => Ok(()),
        }
    }

    fn resolve_intent(
        &self,
        page_id: &types::PageId,
        command: &mut IntentCommand,
    ) -> Result<(), CommandError> {
        match command {
            IntentCommand::Locate(intent) => self.resolve_hints(page_id, &mut intent.hints),
            IntentCommand::Fill(intent) => self.resolve_hints(page_id, &mut intent.hints),
            IntentCommand::CompleteForm(intent) => {
                for field in &mut intent.fields {
                    self.resolve_hints(page_id, &mut field.hints)?;
                    if let Some(revealed) = &mut field.revealed_by {
                        self.resolve_hints(page_id, revealed)?;
                    }
                }
                Ok(())
            }
            IntentCommand::SubmitAndVerify(intent) => {
                self.resolve_hints(page_id, &mut intent.hints)?;
                if let Some(expected) = &mut intent.expected_state {
                    self.resolve_wait(page_id, expected)?;
                }
                Ok(())
            }
            IntentCommand::WaitForState(intent) => {
                self.resolve_condition(page_id, &mut intent.condition)
            }
            IntentCommand::Follow(intent) => {
                self.resolve_hints(page_id, &mut intent.hints)?;
                self.resolve_wait(page_id, &mut intent.expected_destination)
            }
            IntentCommand::DismissObstruction(intent) => {
                self.resolve_hints(page_id, &mut intent.hints)
            }
            IntentCommand::Extract(intent) => {
                for field in &mut intent.fields {
                    self.resolve_hints(page_id, &mut field.hints)?;
                }
                Ok(())
            }
            IntentCommand::SolveChallenge(_) | IntentCommand::DetectChallenge(_) => Ok(()),
            IntentCommand::EnterCode(intent) => {
                self.resolve_hints(page_id, &mut intent.hints)?;
                if let Some(expected) = &mut intent.expected_state {
                    self.resolve_wait(page_id, expected)?;
                }
                Ok(())
            }
        }
    }

    fn resolve_wait(
        &self,
        page_id: &types::PageId,
        command: &mut WaitForCommand,
    ) -> Result<(), CommandError> {
        self.resolve_condition(page_id, &mut command.condition)
    }

    fn resolve_condition(
        &self,
        page_id: &types::PageId,
        condition: &mut WaitCondition,
    ) -> Result<(), CommandError> {
        match condition {
            WaitCondition::Element { target, .. }
            | WaitCondition::Text { target, .. }
            | WaitCondition::Value { target, .. } => self.resolve_target(page_id, target),
            WaitCondition::All { conditions } => conditions
                .iter_mut()
                .try_for_each(|condition| self.resolve_condition(page_id, condition)),
            _ => Ok(()),
        }
    }

    fn resolve_optional(
        &self,
        page_id: &types::PageId,
        target: &mut Option<TargetSpec>,
    ) -> Result<(), CommandError> {
        if let Some(target) = target {
            self.resolve_target(page_id, target)?;
        }
        Ok(())
    }

    fn resolve_hints(
        &self,
        page_id: &types::PageId,
        hints: &mut IntentHints,
    ) -> Result<(), CommandError> {
        let Some(reference) = hints.snapshot_ref.clone() else {
            return Ok(());
        };
        let resolved = self.lookup(page_id, &reference)?;
        hints.role = Some(resolved.role);
        hints.accessible_name = Some(resolved.accessible_name);
        hints.ordinal = resolved.ordinal;
        hints.frame_path = resolved.frame_path.into_iter().map(frame_target).collect();
        hints.snapshot_ref = None;
        Ok(())
    }

    fn resolve_form_target(
        &self,
        page_id: &types::PageId,
        target: &mut types::FormControlTarget,
    ) -> Result<(), CommandError> {
        let Some(reference) = target.snapshot_ref.clone() else {
            return Ok(());
        };
        let resolved = self.lookup(page_id, &reference)?;
        target.role = resolved.role;
        target.accessible_name = resolved.accessible_name;
        target.ordinal = resolved.ordinal;
        target.frame_path = resolved.frame_path;
        target.snapshot_ref = None;
        Ok(())
    }

    fn resolve_target(
        &self,
        page_id: &types::PageId,
        target: &mut TargetSpec,
    ) -> Result<(), CommandError> {
        if let Some(reference) = target.snapshot_ref.clone() {
            let resolved = self.lookup(page_id, &reference)?;
            *target = TargetSpec {
                role: Some(resolved.role),
                accessible_name: Some(resolved.accessible_name),
                ordinal: resolved.ordinal,
                frame_path: resolved
                    .frame_path
                    .into_iter()
                    .map(|segment| Box::new(frame_target(segment)))
                    .collect(),
                ..TargetSpec::default()
            };
        }
        for nested in target
            .frame_path
            .iter_mut()
            .chain(target.shadow_path.iter_mut())
        {
            self.resolve_target(page_id, nested)?;
        }
        Ok(())
    }

    fn lookup(
        &self,
        page_id: &types::PageId,
        reference: &str,
    ) -> Result<AccessibilityTarget, CommandError> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pages
            .get(page_id)
            .and_then(|refs| refs.get(reference).cloned())
            .ok_or_else(|| CommandError {
                code: ErrorCode::InvalidRequest,
                message: format!("snapshot ref {reference} is not in the latest snapshot"),
                layer: ErrorLayer::Workflow,
                retryable: false,
            })
    }
}

fn assign_refs(
    nodes: &mut [AccessibilityNode],
    next: &mut u64,
    out: &mut HashMap<String, AccessibilityTarget>,
) {
    for node in nodes {
        if let Some(target) = node.target.as_ref() {
            *next += 1;
            let reference = format!("e{next}");
            node.snapshot_ref = Some(reference.clone());
            out.insert(reference, target.clone());
        }
        assign_refs(&mut node.children, next, out);
    }
}

fn frame_target(segment: types::SemanticTargetSegment) -> TargetSpec {
    TargetSpec {
        role: Some(segment.role),
        accessible_name: Some(segment.accessible_name),
        ordinal: segment.ordinal,
        ..TargetSpec::default()
    }
}

pub(crate) fn remember_snapshot(refs: &SnapshotRefs, evidence: &mut [Evidence]) {
    for item in evidence {
        if let Evidence::AccessibilitySnapshot { page_id, nodes, .. } = item {
            refs.remember(page_id, nodes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_snapshot_reference_resolves_to_its_control_and_frame() {
        let refs = SnapshotRefs::default();
        let page = types::PageId::new();
        let frames = vec![types::SemanticTargetSegment {
            role: "iframe".into(),
            accessible_name: "Checkout".into(),
            ordinal: Some(1),
        }];
        let mut nodes = [AccessibilityNode {
            target: Some(AccessibilityTarget {
                role: "button".into(),
                accessible_name: "Cancel".into(),
                ordinal: Some(0),
                frame_path: frames.clone(),
            }),
            ..Default::default()
        }];
        refs.remember(&page, &mut nodes);
        let previous = nodes[0].snapshot_ref.clone().unwrap();
        nodes[0].target.as_mut().unwrap().accessible_name = "Confirm".into();
        refs.remember(&page, &mut nodes);
        assert!(refs.lookup(&page, &previous).is_err());

        let mut target = types::FormControlTarget {
            role: "button".into(),
            accessible_name: String::new(),
            snapshot_ref: nodes[0].snapshot_ref.clone(),
            attributes: Default::default(),
            ordinal: None,
            frame_path: Vec::new(),
            shadow_path: Vec::new(),
        };
        refs.resolve_form_target(&page, &mut target).unwrap();
        assert_eq!(target.accessible_name, "Confirm");
        assert_eq!(target.frame_path, frames);

        let mut click = TargetSpec {
            snapshot_ref: nodes[0].snapshot_ref.clone(),
            ..TargetSpec::default()
        };
        refs.resolve_target(&page, &mut click).unwrap();
        assert_eq!(click.role.as_deref(), Some("button"));
        assert_eq!(click.accessible_name.as_deref(), Some("Confirm"));
        assert_eq!(click.ordinal, Some(0));
        assert!(click.snapshot_ref.is_none());
    }
}
