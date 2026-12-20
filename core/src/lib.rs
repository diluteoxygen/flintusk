#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub size_bytes: u64,
    pub system: bool,
    pub mounted: bool,
    pub removable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    System,
    Mounted,
    Fixed,
    ZeroCapacity,
}

impl Device {
    pub fn refusal(&self) -> Option<Refusal> {
        if self.system {
            Some(Refusal::System)
        } else if self.mounted {
            Some(Refusal::Mounted)
        } else if !self.removable {
            Some(Refusal::Fixed)
        } else if self.size_bytes == 0 {
            Some(Refusal::ZeroCapacity)
        } else {
            None
        }
    }
}
