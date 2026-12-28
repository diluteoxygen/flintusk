#[cfg(any(target_os = "linux", windows))]
pub mod flash;
mod media;
mod pipeline;
mod plan;
pub mod workflow;
pub use media::{MediaOperation, MediaOutcome};
pub use pipeline::{Options, Phase, Progress, copy_hybrid_image, write_image};
pub use plan::FullTargetPlan;

use flintusk_core::{Device, Refusal};
use flintusk_image::RawImage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetError {
    Refused(Refusal),
    ImageTooLarge,
}

pub fn check_target(image: RawImage, target: &Device) -> Result<(), TargetError> {
    if let Some(reason) = target.refusal() {
        return Err(TargetError::Refused(reason));
    }
    if image.size_bytes.get() > target.size_bytes {
        return Err(TargetError::ImageTooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_capacity_and_safety_independently() {
        let image = RawImage {
            size_bytes: 512.try_into().unwrap(),
        };
        let mut target = Device {
            id: "usb-1".into(),
            label: "TEST".into(),
            size_bytes: 512,
            system: false,
            mounted: false,
            unavailable: None,
            removable: true,
        };
        assert_eq!(check_target(image, &target), Ok(()));
        target.mounted = true;
        assert_eq!(
            check_target(image, &target),
            Err(TargetError::Refused(Refusal::Mounted))
        );
        target.mounted = false;
        target.size_bytes -= 1;
        assert_eq!(
            check_target(image, &target),
            Err(TargetError::ImageTooLarge)
        );
    }
}
