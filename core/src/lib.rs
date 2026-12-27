mod confirmation;
pub use confirmation::{Confirmation, ConfirmationError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub size_bytes: u64,
    pub system: bool,
    pub mounted: bool,
    pub unavailable: Option<AccessError>,
    pub removable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessError {
    InUse,
    ReadOnly,
    Ignored,
    Inconsistent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    System,
    Mounted,
    Unavailable(AccessError),
    Fixed,
    ZeroCapacity,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::System => "system disk",
            Self::Mounted => "mounted",
            Self::Unavailable(AccessError::InUse) => "in use",
            Self::Unavailable(AccessError::ReadOnly) => "read-only",
            Self::Unavailable(AccessError::Ignored) => "ignored by UDisks2",
            Self::Unavailable(AccessError::Inconsistent) => "inconsistent device information",
            Self::Fixed => "fixed disk",
            Self::ZeroCapacity => "zero capacity",
        })
    }
}

impl Device {
    pub fn refusal(&self) -> Option<Refusal> {
        if self.system {
            Some(Refusal::System)
        } else if self.mounted {
            Some(Refusal::Mounted)
        } else if let Some(reason) = self.unavailable {
            Some(Refusal::Unavailable(reason))
        } else if !self.removable {
            Some(Refusal::Fixed)
        } else if self.size_bytes == 0 {
            Some(Refusal::ZeroCapacity)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_the_highest_priority_refusal_until_all_checks_pass() {
        let mut disk = Device {
            id: "/dev/sdb".into(),
            label: "USB".into(),
            size_bytes: 0,
            system: true,
            mounted: true,
            unavailable: Some(AccessError::InUse),
            removable: false,
        };

        assert_eq!(disk.refusal(), Some(Refusal::System));
        disk.system = false;
        assert_eq!(disk.refusal(), Some(Refusal::Mounted));
        disk.mounted = false;
        assert_eq!(
            disk.refusal(),
            Some(Refusal::Unavailable(AccessError::InUse))
        );
        disk.unavailable = None;
        assert_eq!(disk.refusal(), Some(Refusal::Fixed));
        disk.removable = true;
        assert_eq!(disk.refusal(), Some(Refusal::ZeroCapacity));
        disk.size_bytes = 4096;
        assert_eq!(disk.refusal(), None);
    }
}
