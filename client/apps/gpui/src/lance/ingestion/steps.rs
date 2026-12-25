//! The lab's step strip: which form step is open, what state each step is
//! in, and which step holds a field, a draft error or a failed pipeline
//! stage, so a failure opens the step where it can be fixed.

use sqlly_services::ingestion::RunStatus;

use super::model::{DraftError, DraftField, PipelineStage};

/// One page of the lab's form, opened from the step strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LabStep {
    #[default]
    Source,
    Chunking,
    Embedding,
    Destination,
    History,
    Export,
    Bridge,
}

impl LabStep {
    pub const ALL: [Self; 7] = [
        Self::Source,
        Self::Chunking,
        Self::Embedding,
        Self::Destination,
        Self::History,
        Self::Export,
        Self::Bridge,
    ];

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|step| *step == self)
            .unwrap_or_default()
    }

    pub fn next(self) -> Option<Self> {
        Self::ALL.get(self.index() + 1).copied()
    }

    pub fn previous(self) -> Option<Self> {
        self.index()
            .checked_sub(1)
            .and_then(|index| Self::ALL.get(index).copied())
    }

    /// The step's name in the strip.
    pub fn key(self) -> &'static str {
        match self {
            Self::Source => "lance.ingestion.source_label",
            Self::Chunking => "lance.ingestion.chunking_label",
            Self::Embedding => "lance.ingestion.embedding_label",
            Self::Destination => "lance.ingestion.target_label",
            Self::History => "lance.ingestion.history_label",
            Self::Export => "lance.ingestion.export_label",
            Self::Bridge => "lance.ingestion.bridge_label",
        }
    }
}

/// What the strip says about a step, always in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    /// Part of the run and not done yet.
    ToDo,
    Done,
    /// A field on this step blocks the dry run or the write.
    NeedsInput,
    /// The last operation failed in this step's part of the pipeline.
    Error,
    /// Not needed for a run (history, export, bridge).
    Optional,
}

impl StepState {
    pub const ALL: [Self; 5] = [
        Self::ToDo,
        Self::Done,
        Self::NeedsInput,
        Self::Error,
        Self::Optional,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::ToDo => "lance.ingestion.step_state_to_do",
            Self::Done => "lance.ingestion.step_state_done",
            Self::NeedsInput => "lance.ingestion.step_state_needs_input",
            Self::Error => "lance.ingestion.step_state_error",
            Self::Optional => "lance.ingestion.step_state_optional",
        }
    }
}

/// The step whose form shows `field`.
pub(crate) fn step_for_field(field: DraftField) -> LabStep {
    match field {
        DraftField::Query
        | DraftField::FilePath
        | DraftField::ParquetUri
        | DraftField::ParquetBatchSize
        | DraftField::DocsRoot
        | DraftField::MaxRecords
        | DraftField::IdColumn
        | DraftField::TextColumns
        | DraftField::MetadataColumns
        | DraftField::TimestampColumn
        | DraftField::RedactColumns => LabStep::Source,
        DraftField::ChunkSize | DraftField::ChunkOverlap | DraftField::CharsPerToken => {
            LabStep::Chunking
        }
        DraftField::Model
        | DraftField::Dimensions
        | DraftField::BatchSize
        | DraftField::MaxInputTokens
        | DraftField::PricePerMillion
        | DraftField::BudgetCost
        | DraftField::BudgetTokens => LabStep::Embedding,
        DraftField::Name
        | DraftField::TargetPath
        | DraftField::TargetTable
        | DraftField::CheckpointPath
        | DraftField::BatchFlushRows
        | DraftField::IndexPartitions
        | DraftField::SuitePath => LabStep::Destination,
        DraftField::JoinFields | DraftField::JoinSearchText => LabStep::Bridge,
    }
}

/// The step that fixes `error`; `None` for a backend message that names no
/// field (it stays in the line under the strip).
pub(crate) fn step_for_draft_error(error: &DraftError) -> Option<LabStep> {
    match error {
        DraftError::Required(field) | DraftError::NotANumber(field) => Some(step_for_field(*field)),
        DraftError::NoConnection | DraftError::PdfUnavailable => Some(LabStep::Source),
        DraftError::Invalid(_) => None,
    }
}

/// The step whose settings drive a pipeline stage.
pub(crate) fn step_for_stage(stage: PipelineStage) -> LabStep {
    match stage {
        PipelineStage::Source | PipelineStage::Parse | PipelineStage::Normalize => LabStep::Source,
        PipelineStage::Chunk => LabStep::Chunking,
        PipelineStage::Embed => LabStep::Embedding,
        PipelineStage::Validate
        | PipelineStage::Write
        | PipelineStage::Index
        | PipelineStage::Evaluate => LabStep::Destination,
    }
}

/// What the strip knows about the lab's progress.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StepFacts {
    pub source_previewed: bool,
    pub chunks_compared: bool,
    pub planned: bool,
    pub run: Option<RunStatus>,
    pub export_built: bool,
    pub bridge_used: bool,
    /// The step holding the current draft error, if any.
    pub needs_input: Option<LabStep>,
    /// The step where the last operation failed, if any.
    pub failed: Option<LabStep>,
    /// What the fields on each step say right now, by step index, so the
    /// strip follows edits instead of waiting for a dry run.
    pub inputs: [StepInput; 7],
}

/// The fields on one step, checked as the user edits them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum StepInput {
    /// Not checked (an optional step, or no draft).
    #[default]
    Unchecked,
    /// Every field on the step is filled in and reads correctly.
    Complete,
    /// A required field (or the connection) is still empty.
    Missing,
    /// A field holds something that cannot be used, such as text in a
    /// number field.
    Invalid,
}

impl StepInput {
    /// Reads one step's field check: a blank required field is work still
    /// to do, anything else that fails needs the user's attention.
    pub fn from_check(check: Option<Result<(), DraftError>>) -> Self {
        match check {
            None => Self::Unchecked,
            Some(Ok(())) => Self::Complete,
            Some(Err(DraftError::Required(_) | DraftError::NoConnection)) => Self::Missing,
            Some(Err(_)) => Self::Invalid,
        }
    }
}

/// The first step a plan needs that the strip does not show as ready: a
/// blank required field, a value that cannot be used, or the current draft
/// error. The verdict names it instead of saying the lab is ready to plan.
pub(crate) fn unfinished_plan_step(facts: &StepFacts) -> Option<LabStep> {
    [
        LabStep::Source,
        LabStep::Chunking,
        LabStep::Embedding,
        LabStep::Destination,
    ]
    .into_iter()
    .find(|step| {
        facts.needs_input == Some(*step)
            || matches!(
                facts.inputs[step.index()],
                StepInput::Missing | StepInput::Invalid
            )
    })
}

pub(crate) fn step_state(step: LabStep, facts: StepFacts) -> StepState {
    if facts.failed == Some(step) {
        return StepState::Error;
    }
    let input = facts.inputs[step.index()];
    if facts.needs_input == Some(step) || input == StepInput::Invalid {
        return StepState::NeedsInput;
    }
    let complete = input == StepInput::Complete;
    let done = |done: bool| {
        if done {
            StepState::Done
        } else {
            StepState::ToDo
        }
    };
    let optional = |done: bool| {
        if done {
            StepState::Done
        } else {
            StepState::Optional
        }
    };
    // Filled-in fields alone count only once every earlier required step
    // is done: "Embedding done" beside "Chunking to do" read as the run
    // having skipped a step.
    let earlier_done = |earlier: &[LabStep]| {
        earlier
            .iter()
            .all(|step| step_state(*step, facts) == StepState::Done)
    };
    match step {
        LabStep::Source => done(facts.source_previewed || facts.planned || complete),
        LabStep::Chunking => done(
            facts.chunks_compared
                || facts.planned
                || (complete && earlier_done(&[LabStep::Source])),
        ),
        LabStep::Embedding => {
            done(facts.planned || (complete && earlier_done(&[LabStep::Source, LabStep::Chunking])))
        }
        LabStep::Destination => match facts.run {
            Some(RunStatus::Failed) => StepState::Error,
            Some(RunStatus::Completed | RunStatus::CompletedWithWarnings | RunStatus::NoOp) => {
                StepState::Done
            }
            _ => StepState::ToDo,
        },
        LabStep::History => StepState::Optional,
        LabStep::Export => optional(facts.export_built),
        LabStep::Bridge => optional(facts.bridge_used),
    }
}

pub(crate) fn step_states(facts: StepFacts) -> Vec<(LabStep, StepState)> {
    LabStep::ALL
        .iter()
        .map(|step| (*step, step_state(*step, facts)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_opens_a_step_and_every_step_has_a_field_or_none() {
        for field in DraftField::ALL {
            let step = step_for_field(field);
            assert!(LabStep::ALL.contains(&step));
        }
        assert_eq!(step_for_field(DraftField::ChunkSize), LabStep::Chunking);
        assert_eq!(step_for_field(DraftField::TimestampColumn), LabStep::Source);
        assert_eq!(step_for_field(DraftField::BudgetCost), LabStep::Embedding);
        assert_eq!(step_for_field(DraftField::SuitePath), LabStep::Destination);
        assert_eq!(step_for_field(DraftField::JoinFields), LabStep::Bridge);
    }

    #[test]
    fn a_draft_error_opens_the_step_holding_its_field() {
        assert_eq!(
            step_for_draft_error(&DraftError::Required(DraftField::ChunkSize)),
            Some(LabStep::Chunking)
        );
        assert_eq!(
            step_for_draft_error(&DraftError::NotANumber(DraftField::Dimensions)),
            Some(LabStep::Embedding)
        );
        assert_eq!(
            step_for_draft_error(&DraftError::NoConnection),
            Some(LabStep::Source)
        );
        assert_eq!(
            step_for_draft_error(&DraftError::PdfUnavailable),
            Some(LabStep::Source)
        );
        assert_eq!(
            step_for_draft_error(&DraftError::Invalid("bad".into())),
            None
        );
    }

    #[test]
    fn a_failed_stage_opens_the_step_with_its_settings() {
        assert_eq!(step_for_stage(PipelineStage::Parse), LabStep::Source);
        assert_eq!(step_for_stage(PipelineStage::Chunk), LabStep::Chunking);
        assert_eq!(step_for_stage(PipelineStage::Embed), LabStep::Embedding);
        for stage in [
            PipelineStage::Validate,
            PipelineStage::Write,
            PipelineStage::Index,
            PipelineStage::Evaluate,
        ] {
            assert_eq!(step_for_stage(stage), LabStep::Destination);
        }
    }

    #[test]
    fn next_and_back_walk_the_steps_in_order() {
        assert_eq!(LabStep::Source.previous(), None);
        assert_eq!(LabStep::Source.next(), Some(LabStep::Chunking));
        assert_eq!(LabStep::Bridge.next(), None);
        assert_eq!(LabStep::Bridge.previous(), Some(LabStep::Export));
        for (index, step) in LabStep::ALL.iter().enumerate() {
            assert_eq!(step.index(), index);
        }
    }

    #[test]
    fn a_fresh_lab_has_run_steps_to_do_and_extras_optional() {
        let states = step_states(StepFacts::default());
        assert_eq!(
            states.iter().map(|(_, state)| *state).collect::<Vec<_>>(),
            vec![
                StepState::ToDo,
                StepState::ToDo,
                StepState::ToDo,
                StepState::ToDo,
                StepState::Optional,
                StepState::Optional,
                StepState::Optional,
            ]
        );
    }

    #[test]
    fn preview_compare_plan_and_write_mark_their_steps_done() {
        let previewed = StepFacts {
            source_previewed: true,
            ..Default::default()
        };
        assert_eq!(step_state(LabStep::Source, previewed), StepState::Done);
        assert_eq!(step_state(LabStep::Chunking, previewed), StepState::ToDo);
        let planned = StepFacts {
            planned: true,
            ..Default::default()
        };
        for step in [LabStep::Source, LabStep::Chunking, LabStep::Embedding] {
            assert_eq!(step_state(step, planned), StepState::Done);
        }
        assert_eq!(step_state(LabStep::Destination, planned), StepState::ToDo);
        let written = StepFacts {
            planned: true,
            run: Some(RunStatus::Completed),
            export_built: true,
            bridge_used: true,
            ..Default::default()
        };
        assert_eq!(step_state(LabStep::Destination, written), StepState::Done);
        assert_eq!(step_state(LabStep::Export, written), StepState::Done);
        assert_eq!(step_state(LabStep::Bridge, written), StepState::Done);
        let failed_run = StepFacts {
            run: Some(RunStatus::Failed),
            ..Default::default()
        };
        assert_eq!(
            step_state(LabStep::Destination, failed_run),
            StepState::Error
        );
    }

    #[test]
    fn errors_outrank_progress_on_their_step_only() {
        let facts = StepFacts {
            planned: true,
            needs_input: Some(LabStep::Chunking),
            failed: Some(LabStep::Source),
            ..Default::default()
        };
        assert_eq!(step_state(LabStep::Source, facts), StepState::Error);
        assert_eq!(step_state(LabStep::Chunking, facts), StepState::NeedsInput);
        assert_eq!(step_state(LabStep::Embedding, facts), StepState::Done);
    }

    #[test]
    fn the_strip_follows_field_edits_before_a_dry_run() {
        use super::super::model::IngestionDraft;
        let inputs_for = |draft: &IngestionDraft| {
            let mut inputs = [StepInput::Unchecked; 7];
            for step in LabStep::ALL {
                inputs[step.index()] = StepInput::from_check(draft.check_step_fields(step));
            }
            // The source was previewed, so chunking's own fields decide it.
            StepFacts {
                inputs,
                source_previewed: true,
                ..Default::default()
            }
        };
        let mut draft = IngestionDraft::new(None);
        draft.set(DraftField::ChunkSize, "400");
        draft.set(DraftField::ChunkOverlap, "40");
        assert_eq!(
            step_state(LabStep::Chunking, inputs_for(&draft)),
            StepState::Done
        );
        draft.set(DraftField::ChunkSize, "");
        assert_eq!(
            step_state(LabStep::Chunking, inputs_for(&draft)),
            StepState::ToDo
        );
        draft.set(DraftField::ChunkSize, "lots");
        assert_eq!(
            step_state(LabStep::Chunking, inputs_for(&draft)),
            StepState::NeedsInput
        );
        // Complete fields never mark the write itself done, and the
        // optional steps stay optional.
        let facts = inputs_for(&draft);
        assert_eq!(step_state(LabStep::Destination, facts), StepState::ToDo);
        assert_eq!(step_state(LabStep::History, facts), StepState::Optional);
    }

    #[test]
    fn a_later_step_waits_while_an_earlier_one_is_to_do() {
        let mut facts = StepFacts {
            inputs: [StepInput::Complete; 7],
            ..StepFacts::default()
        };
        facts.inputs[LabStep::Chunking.index()] = StepInput::Missing;
        assert_eq!(step_state(LabStep::Source, facts), StepState::Done);
        assert_eq!(step_state(LabStep::Chunking, facts), StepState::ToDo);
        assert_eq!(step_state(LabStep::Embedding, facts), StepState::ToDo);
        // Once chunking is filled in, embedding reads done again.
        facts.inputs[LabStep::Chunking.index()] = StepInput::Complete;
        assert_eq!(step_state(LabStep::Embedding, facts), StepState::Done);
        // A blank source holds back both later steps.
        facts.inputs[LabStep::Source.index()] = StepInput::Missing;
        assert_eq!(step_state(LabStep::Chunking, facts), StepState::ToDo);
        assert_eq!(step_state(LabStep::Embedding, facts), StepState::ToDo);
        // A dry run did the work, whatever the fields say now.
        facts.planned = true;
        assert_eq!(step_state(LabStep::Embedding, facts), StepState::Done);
    }

    #[test]
    fn every_state_has_its_own_key() {
        for (index, state) in StepState::ALL.iter().enumerate() {
            assert!(
                StepState::ALL[..index]
                    .iter()
                    .all(|other| other.key() != state.key())
            );
        }
    }

    #[test]
    fn the_verdict_waits_for_every_step_a_plan_needs() {
        let mut facts = StepFacts {
            source_previewed: true,
            inputs: [StepInput::Complete; 7],
            ..StepFacts::default()
        };
        assert_eq!(unfinished_plan_step(&facts), None);
        // A blank chunk size: the Chunking chip is not ready, so neither is
        // the verdict, even though the source preview worked.
        facts.inputs[LabStep::Chunking.index()] = StepInput::Missing;
        assert_eq!(unfinished_plan_step(&facts), Some(LabStep::Chunking));
        facts.inputs[LabStep::Source.index()] = StepInput::Invalid;
        assert_eq!(unfinished_plan_step(&facts), Some(LabStep::Source));
        // The optional steps never hold up a plan.
        let optional = StepFacts {
            inputs: [
                StepInput::Complete,
                StepInput::Complete,
                StepInput::Complete,
                StepInput::Complete,
                StepInput::Invalid,
                StepInput::Missing,
                StepInput::Unchecked,
            ],
            ..StepFacts::default()
        };
        assert_eq!(unfinished_plan_step(&optional), None);
        let errored = StepFacts {
            needs_input: Some(LabStep::Embedding),
            ..optional
        };
        assert_eq!(unfinished_plan_step(&errored), Some(LabStep::Embedding));
    }
}
