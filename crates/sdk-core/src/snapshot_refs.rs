use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use types::{
    AccessibilityNode, AccessibilityTarget, CaptureScreenshotCommand,
    ClickAndWaitForDownloadCommand, ClickAndWaitForPopupCommand, ClickCommand, CommandError,
    ControlActionCommand, ErrorCode, ErrorLayer, Evidence, InspectCommand, IntentCommand,
    IntentHints, PrimitiveCommand, RuntimeCommand, ScreenshotMode, TargetSpec, TypeTextCommand,
    UploadAndConfirmCommand, UploadFilesCommand, WaitCondition, WaitForCommand,
};

#[derive(Clone, Default)]
pub(crate) struct SnapshotRefs {
    inner: Arc<Mutex<HashMap<types::PageId, HashMap<String, TargetSpec>>>>,
}

impl SnapshotRefs {
    pub(crate) fn remember(&self, page_id: &types::PageId, nodes: &mut [AccessibilityNode]) {
        let mut next = HashMap::new();
        assign_refs(nodes, &mut 1, &mut next);
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(page_id.clone(), next);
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
            | PrimitiveCommand::Click(ClickCommand { target, .. })
            | PrimitiveCommand::TypeText(TypeTextCommand { target, .. })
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
        hints.role = resolved.role.or(hints.role.take());
        hints.accessible_name = resolved.accessible_name.or(hints.accessible_name.take());
        hints.ordinal = resolved.ordinal.or(hints.ordinal);
        if hints.frame_path.is_empty() {
            hints.frame_path = resolved
                .frame_path
                .into_iter()
                .map(|target| *target)
                .collect();
        }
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
        if let Some(role) = resolved.role {
            target.role = role;
        }
        if let Some(name) = resolved.accessible_name {
            target.accessible_name = name;
        }
        target.ordinal = resolved.ordinal.or(target.ordinal);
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
            *target = resolved;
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

    fn lookup(&self, page_id: &types::PageId, reference: &str) -> Result<TargetSpec, CommandError> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    next: &mut usize,
    out: &mut HashMap<String, TargetSpec>,
) {
    for node in nodes {
        if let Some(target) = node.target.as_ref() {
            let reference = format!("e{next}");
            *next += 1;
            node.snapshot_ref = Some(reference.clone());
            out.insert(reference, target_from_accessibility(target));
        }
        assign_refs(&mut node.children, next, out);
    }
}

fn target_from_accessibility(target: &AccessibilityTarget) -> TargetSpec {
    TargetSpec {
        role: Some(target.role.clone()),
        accessible_name: Some(target.accessible_name.clone()),
        ordinal: target.ordinal,
        frame_path: target
            .frame_path
            .iter()
            .map(|segment| {
                Box::new(TargetSpec {
                    role: Some(segment.role.clone()),
                    accessible_name: Some(segment.accessible_name.clone()),
                    ordinal: segment.ordinal,
                    ..TargetSpec::default()
                })
            })
            .collect(),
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
