//! Only authenticated organizer settings can relax capture requirements.
//! Inventory errors and permission failures must never be passed as zero counts.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct DevicePolicy {
    pub require_camera: bool,
    pub require_microphone: bool,
    pub strict: bool,
}

impl Default for DevicePolicy {
    fn default() -> Self {
        Self {
            require_camera: true,
            require_microphone: true,
            strict: true,
        }
    }
}

impl DevicePolicy {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// A display is always required. Strictness controls loss of additional
    /// inputs, never the minimum number of required inputs.
    pub fn check(
        &self,
        displays: usize,
        cameras: usize,
        microphones: usize,
        unavailable_extra: bool,
    ) -> Result<(), &'static str> {
        if displays == 0 {
            return Err("A display is required to start recording.");
        }
        if self.require_camera && cameras == 0 {
            return Err("A camera is required to start recording.");
        }
        if self.require_microphone && microphones == 0 {
            return Err("A microphone is required to start recording.");
        }
        if self.strict && unavailable_extra {
            return Err("An additional recording device is unavailable.");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn policy_defaults_and_validation() {
        let decode = serde_json::from_value::<DevicePolicy>;
        assert!(decode(json!({})).unwrap().is_default());
        assert_eq!(
            decode(json!({"require_camera":false})).unwrap(),
            DevicePolicy {
                require_camera: false,
                ..Default::default()
            }
        );
        for invalid in [
            json!(null),
            json!({"strict":0}),
            json!({"require_microphone":null}),
            json!({"require_cam":false}),
        ] {
            assert!(decode(invalid).is_err());
        }
    }

    #[test]
    fn every_requirement_inventory_and_strictness_combination() {
        for required in 0..4 {
            for available in 0..4 {
                for strict in [true, false] {
                    let policy = DevicePolicy {
                        require_camera: required & 1 != 0,
                        require_microphone: required & 2 != 0,
                        strict,
                    };
                    let camera = available & 1;
                    let microphone = available >> 1;
                    let complete = required & available == required;
                    assert_eq!(policy.check(1, camera, microphone, false).is_ok(), complete);
                    assert_eq!(
                        policy.check(1, camera, microphone, true).is_ok(),
                        complete && !strict
                    );
                    assert!(policy.check(0, camera, microphone, false).is_err());
                }
            }
        }
    }
}
