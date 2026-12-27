//! Pure presentation model for a verified, known-size raw transfer.
//! No enumeration, file handles, platform access or write authorization.
//! Deliver progress synchronously and serialize it with cancellation. Do not
//! let a cancellation request overtake pending worker events in a UI queue.

use crate::{TargetError, check_target};
use flintusk_core::Device;
use flintusk_image::{MediaPhase, MediaProgress, RawImage};
use std::{fmt, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt(u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WriteStage {
    #[default]
    SelectSource,
    SelectTarget,
    Refused(TargetError),
    Confirm,
    Ready,
    Active(MediaProgress),
    /// Cancellation requested; awaiting cleanup or an already committed publication.
    Cancelling,
    Cancelled,
    Failed(io::ErrorKind),
    Complete,
}

#[derive(Debug)]
pub enum FlowError {
    WrongStage,
    MissingIdentity,
    ConfirmationMismatch,
    Refresh(io::Error),
    TargetChanged,
    StaleAttempt,
    InvalidProgress,
    AttemptsExhausted,
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WrongStage => "action not available in the current stage",
            Self::MissingIdentity => "missing target identity",
            Self::ConfirmationMismatch => "confirm the selected identity, label and capacity",
            Self::Refresh(error) => return write!(f, "cannot refresh selected target: {error}"),
            Self::TargetChanged => "target changed or disappeared; confirm again",
            Self::StaleAttempt => "event belongs to a different transfer",
            Self::InvalidProgress => "unexpected transfer phase or byte count",
            Self::AttemptsExhausted => "transfer attempt counter exhausted",
        })
    }
}

impl std::error::Error for FlowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refresh(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct WriteFlow {
    source: Option<RawImage>,
    target: Option<Device>,
    stage: WriteStage,
    finalizing_at_cancel: Option<MediaProgress>,
    generation: u64,
}

impl WriteFlow {
    pub fn stage(&self) -> WriteStage {
        self.stage
    }

    pub fn target(&self) -> Option<&Device> {
        self.target.as_ref()
    }

    fn require_idle(&self) -> Result<(), FlowError> {
        if matches!(self.stage, WriteStage::Active(_) | WriteStage::Cancelling) {
            return Err(FlowError::WrongStage);
        }
        Ok(())
    }

    /// Call for every source selection, even another source of identical size.
    pub fn select_source(&mut self, source: RawImage) -> Result<(), FlowError> {
        self.require_idle()?;
        self.source = Some(source);
        self.target = None;
        self.stage = WriteStage::SelectTarget;
        Ok(())
    }

    pub fn select_target(&mut self, target: Device) -> Result<(), FlowError> {
        self.require_idle()?;
        let source = self.source.ok_or(FlowError::WrongStage)?;
        if target.id.trim().is_empty() {
            self.target = None;
            self.stage = WriteStage::SelectTarget;
            return Err(FlowError::MissingIdentity);
        }
        self.stage = match check_target(source, &target) {
            Ok(()) => WriteStage::Confirm,
            Err(reason) => WriteStage::Refused(reason),
        };
        self.target = Some(target);
        Ok(())
    }

    pub fn confirm(&mut self, id: &str, label: &str, size_bytes: u64) -> Result<(), FlowError> {
        if self.stage != WriteStage::Confirm {
            return Err(FlowError::WrongStage);
        }
        let target = self.target.as_ref().ok_or(FlowError::WrongStage)?;
        if target.id != id || target.label != label || target.size_bytes != size_bytes {
            return Err(FlowError::ConfirmationMismatch);
        }
        self.stage = WriteStage::Ready;
        Ok(())
    }

    /// Consume confirmation before asking the injected provider for a fresh
    /// snapshot. An attempt only correlates events within this model.
    pub fn begin(
        &mut self,
        refresh: impl FnOnce(&str) -> io::Result<Option<Device>>,
    ) -> Result<Attempt, FlowError> {
        if self.stage != WriteStage::Ready {
            return Err(FlowError::WrongStage);
        }
        self.stage = WriteStage::SelectTarget;
        let previous = self.target.take().ok_or(FlowError::WrongStage)?;
        let current = refresh(&previous.id)
            .map_err(FlowError::Refresh)?
            .ok_or(FlowError::TargetChanged)?;
        let changed = current != previous;
        self.select_target(current)?;
        if changed || self.stage != WriteStage::Confirm {
            return Err(FlowError::TargetChanged);
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(FlowError::AttemptsExhausted)?;
        self.stage = WriteStage::Active(MediaProgress {
            phase: MediaPhase::Planning,
            bytes: 0,
            total: None,
        });
        Ok(Attempt(self.generation))
    }

    fn current(&self, attempt: Attempt) -> Result<(), FlowError> {
        if attempt.0 != self.generation {
            return Err(FlowError::StaleAttempt);
        }
        Ok(())
    }

    /// While cancelling, only a matching `Published` event can advance the flow,
    /// and only if this attempt reached `Finalizing` after full verification.
    pub fn progress(&mut self, attempt: Attempt, event: MediaProgress) -> Result<(), FlowError> {
        use MediaPhase::{Finalizing, Planning, Published, Verifying, Writing};
        self.current(attempt)?;
        let previous = match self.stage {
            WriteStage::Active(previous) => previous,
            WriteStage::Cancelling if event.phase == Published => {
                self.finalizing_at_cancel.ok_or(FlowError::WrongStage)?
            }
            _ => return Err(FlowError::WrongStage),
        };
        let length = self.source.ok_or(FlowError::WrongStage)?.size_bytes.get();
        let ordered = match (previous.phase, event.phase) {
            (Planning, Planning) => {
                return if event == previous {
                    Ok(())
                } else {
                    Err(FlowError::InvalidProgress)
                };
            }
            (Planning, Writing) => true,
            (Writing, Writing) | (Verifying, Verifying) => event.bytes >= previous.bytes,
            (Writing, Verifying) => previous.bytes == length,
            (Verifying, Finalizing) | (Finalizing, Published) => {
                previous.bytes == length && event.bytes == length
            }
            _ => false,
        };
        if !ordered || event.total != Some(length) || event.bytes > length {
            return Err(FlowError::InvalidProgress);
        }
        self.stage = if event.phase == Published {
            self.finalizing_at_cancel = None;
            WriteStage::Complete
        } else {
            WriteStage::Active(event)
        };
        Ok(())
    }

    /// Request cancellation without assuming it succeeded. The worker may
    /// already have passed its last cancellation check before publication.
    pub fn cancel(&mut self, attempt: Attempt) -> Result<(), FlowError> {
        self.current(attempt)?;
        let WriteStage::Active(previous) = self.stage else {
            return Err(FlowError::WrongStage);
        };
        self.finalizing_at_cancel = (previous.phase == MediaPhase::Finalizing).then_some(previous);
        self.stage = WriteStage::Cancelling;
        Ok(())
    }

    pub fn cancel_requested(&self, attempt: Attempt) -> bool {
        attempt.0 != self.generation || self.stage == WriteStage::Cancelling
    }

    /// Acknowledge failure only after cleanup. A cleanup error must not be
    /// mistaken for an ordinary cancellation.
    pub fn failed(&mut self, attempt: Attempt, kind: io::ErrorKind) -> Result<(), FlowError> {
        self.current(attempt)?;
        self.stage = match self.stage {
            WriteStage::Cancelling if kind == io::ErrorKind::Interrupted => WriteStage::Cancelled,
            WriteStage::Active(_) | WriteStage::Cancelling => WriteStage::Failed(kind),
            _ => return Err(FlowError::WrongStage),
        };
        self.finalizing_at_cancel = None;
        Ok(())
    }

    pub fn retry(&mut self) -> Result<(), FlowError> {
        if !matches!(self.stage, WriteStage::Cancelled | WriteStage::Failed(_)) {
            return Err(FlowError::WrongStage);
        }
        self.target = None;
        self.stage = WriteStage::SelectTarget;
        Ok(())
    }
}
