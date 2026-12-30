//! Only approve the request the user reviewed. The SDK compares every
//! security-relevant field under the account lock before signing.
use super::*;
use fsync_client::{DeviceId, DeviceInfo, Devices, EnrollmentRequest};

/// `warned` says that the user saw this device's data loss warning. The list
/// they decided on can be older than the reason for that warning.
fn removable(known: &[DeviceInfo], device: DeviceId, warned: bool) -> Result<()> {
    let Some(target) = known
        .iter()
        .find(|d| d.device_id == device && !d.this_device)
    else {
        return Err(message(
            "Choose a different connected device. To remove this device, disconnect it in Settings.",
        ));
    };
    if target.recovery_unavailable && !warned {
        return Err(message(
            "Drive didn’t remove the device. It may now be the only one that can open some app data. Review the warning, then try again.",
        ));
    }
    Ok(())
}

impl Worker {
    pub(super) fn devices(&self) -> Result<Devices> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync to manage devices."));
        }
        Ok(self.session()?.devices())
    }

    pub(super) async fn list_devices(&self) -> Result<Value> {
        let devices = self.devices()?;
        let known: Vec<_> = devices.list().await?.iter().map(|d| {
            json!({"id":d.device_id,"label":d.label,"clientId":d.client_id,"current":d.this_device,
                    "recoveryUnavailable":d.recovery_unavailable})
        }).collect();
        let requests = if devices.can_approve() {
            devices.pending().await?
        } else {
            Vec::new()
        };
        Ok(
            json!({"devices":{"known":known,"requests":requests,"canCancelReset":devices.can_remove(),
            "revoking":devices.revocation_pending().await?}}),
        )
    }

    pub(super) async fn approve_device(&self, request: EnrollmentRequest) -> Result<()> {
        if request.client_id != client::CLIENT
            || request.namespace != client::NAMESPACE
            || request.requested_key != KeyChoice::Primary
        {
            return Err(message(
                "Review requests from other apps in Drive on the web.",
            ));
        }
        self.devices()?
            .approve_request(&request, KeyChoice::Primary)
            .await?;
        Ok(())
    }

    pub(super) async fn remove_device(&mut self, device: DeviceId, warned: bool) -> Result<Value> {
        let devices = self.devices()?;
        removable(&devices.list().await?, device, warned)?;
        let result = devices.revoke(device).await?;
        self.schedule(Duration::ZERO);
        Ok(
            json!({"unrotated":result.unrotated.len(),"withoutHolder":result.without_holder.len(),
                    "unrecoverable":result.unrecoverable.len(),"incomplete":result.incomplete_spaces.len()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_needs_a_warning_that_appeared_after_the_list_was_loaded() {
        let known = |id, this_device, recovery_unavailable| DeviceInfo {
            device_id: DeviceId([id; 16]),
            label: "Tablet".into(),
            client_id: client::CLIENT.into(),
            enrolled_at_n: 0,
            keys: vec![],
            this_device,
            recovery_unavailable,
        };
        let list = [
            known(1, true, true),
            known(2, false, false),
            known(3, false, true),
        ];
        let check = |id, warned| removable(&list, DeviceId([id; 16]), warned).is_ok();
        assert!(check(2, false));
        assert!(check(2, true));
        assert!(!check(3, false));
        assert!(check(3, true));
        assert!(!check(1, true));
        assert!(!check(4, true));
        // A client that never says what it showed gets the safe answer.
        let id = DeviceId([3; 16]);
        let old = json!({"action":"removeDevice","device":id});
        assert!(matches!(
            serde_json::from_value(old).unwrap(),
            Command::RemoveDevice { device, warned: false } if device == id
        ));
    }
}
