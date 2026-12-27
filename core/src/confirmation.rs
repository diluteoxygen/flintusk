use crate::{Device, Refusal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationError {
    Missing,
    Ambiguous,
    InvalidIdentity,
    Mismatch,
    Refused(Refusal),
}

impl std::fmt::Display for ConfirmationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "device no longer present",
            Self::Ambiguous => "multiple devices match the id or the size and label",
            Self::InvalidIdentity => "device id or label cannot be safely confirmed",
            Self::Mismatch => "device size or label does not match",
            Self::Refused(reason) => return write!(f, "device refused: {reason}"),
        })
    }
}

impl std::error::Error for ConfirmationError {}

/// A single confirmation of the displayed device. The platform must also
/// verify the opened handle since device names can be reused after unplugging.
#[derive(Debug)]
pub struct Confirmation {
    id: String,
    size_bytes: u64,
    label: String,
}

impl Confirmation {
    pub fn new(
        devices: &[Device],
        id: &str,
        size_bytes: &str,
        label: &str,
    ) -> Result<Self, ConfirmationError> {
        let device = target(devices, id)?;
        if size_bytes != device.size_bytes.to_string() || label != device.label {
            return Err(ConfirmationError::Mismatch);
        }
        Ok(Self {
            id: device.id.clone(),
            size_bytes: device.size_bytes,
            label: device.label.clone(),
        })
    }

    pub fn recheck(self, devices: &[Device]) -> Result<&Device, ConfirmationError> {
        let device = target(devices, &self.id)?;
        if device.size_bytes != self.size_bytes || device.label != self.label {
            return Err(ConfirmationError::Mismatch);
        }
        Ok(device)
    }
}

fn target<'a>(devices: &'a [Device], id: &str) -> Result<&'a Device, ConfirmationError> {
    let mut matches = devices.iter().filter(|d| d.id == id);
    let device = matches.next().ok_or(ConfirmationError::Missing)?;
    if matches.next().is_some() {
        return Err(ConfirmationError::Ambiguous);
    }
    if let Some(reason) = device.refusal() {
        return Err(ConfirmationError::Refused(reason));
    }
    if !displayable(id) || !displayable(&device.label) {
        return Err(ConfirmationError::InvalidIdentity);
    }
    if devices.iter().any(|other| {
        other.id != id && other.size_bytes == device.size_bytes && other.label == device.label
    }) {
        return Err(ConfirmationError::Ambiguous);
    }
    Ok(device)
}

fn displayable(text: &str) -> bool {
    // Leave room for CRLF in the bounded terminal response. Do not require
    // users to distinguish invisible formatting or visually confusable glyphs.
    !text.is_empty()
        && text.len() <= 4094
        && text.trim() == text
        && text.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        && !text.contains(['"', '\\'])
}
