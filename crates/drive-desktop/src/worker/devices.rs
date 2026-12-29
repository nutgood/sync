//! Only approve the request the user reviewed. The SDK compares every
//! security-relevant field under the account lock before signing.
use super::*;
use fsync_client::{DeviceId, Devices, EnrollmentRequest};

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
        let requests = devices.pending().await?;
        Ok(json!({"devices":{"known":known,"requests":requests,
            "revoking":devices.revocation_pending().await?}}))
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

    pub(super) async fn remove_device(&mut self, device: DeviceId) -> Result<Value> {
        let devices = self.devices()?;
        if !devices
            .list()
            .await?
            .iter()
            .any(|d| d.device_id == device && !d.this_device)
        {
            return Err(message(
                "Choose a different connected device. To remove this device, disconnect it in Settings.",
            ));
        }
        let result = devices.revoke(device).await?;
        self.schedule(Duration::ZERO);
        Ok(
            json!({"unrotated":result.unrotated.len(),"withoutHolder":result.without_holder.len(),
                    "unrecoverable":result.unrecoverable.len(),"incomplete":result.incomplete_spaces.len()}),
        )
    }
}
