//! Per-space native storage controls. A service account is an ordinary
//! member. The server receives no owner key and can't self-authorize writes.
use crate::{
    Confidentiality, Error, Layout, Role, Space, StorageStatus, Sync,
    machine::{MachineGrant, MachineRegistration},
};

impl Space {
    fn checked_storage(&self, status: StorageStatus) -> Result<StorageStatus, Error> {
        if status.space_id != self.id || self.confidentiality()? != status.confidentiality {
            return Err(Error::Protocol("storage profile mismatch".into()));
        }
        Ok(status)
    }

    /// Compare the durable Sync head to the last visible native revision.
    /// The server can be offline during edits. This call needs a connection.
    pub async fn storage_status(&self) -> Result<StorageStatus, Error> {
        self.checked_storage(self.inner.api.storage_status(self.id).await?)
    }

    /// Authorize a distinct, long-lived writer for ordinary files on the
    /// assigned pool. Requires explicit owner consent, on a primary device.
    /// External reads and writes use the disk or bucket ACL. To discontinue
    /// access, revoke the registered machine in the owner's service list.
    pub async fn enable_native(&self) -> Result<StorageStatus, Error> {
        let owner = self.inner.ready_identity()?.account_id();
        if self.confidentiality()? != Confidentiality::Plaintext
            || self
                .cell()?
                .view()
                .ok_or(Error::KeyUnavailable)?
                .state
                .owner()
                != owner
        {
            return Err(Error::InvalidArgument(
                "Only the owner of a plaintext space can enable an external writer.".into(),
            ));
        }
        let status = self.storage_status().await?;
        if status.layout != Layout::Native || !status.can_activate {
            return Err(Error::InvalidArgument(
                "No native writer is available for this space.".into(),
            ));
        }
        let offer = self.inner.api.publisher_offer(self.id).await?;
        let registration = MachineRegistration::from_bytes(&offer.registration.0)?;
        let writer = registration.account_id();
        let label = format!("Native files · {}", self.id);
        if offer.space_id != self.id
            || registration.owner() != owner
            || registration.device_label() != label
            || status.writer.is_some_and(|id| id != writer)
        {
            return Err(Error::Protocol("invalid native writer registration".into()));
        }
        let sync = Sync {
            inner: self.inner.clone(),
        };
        sync.machines().register(&registration, &label).await?;
        self.flush().await?;
        match self
            .machine_members()?
            .into_iter()
            .find(|grant| grant.account_id == writer)
        {
            Some(grant) if grant.role == Role::Writer && !grant.inherited => {}
            Some(_) => {
                return Err(Error::InvalidArgument(
                    "Existing machine has a different grant.".into(),
                ));
            }
            None => {
                // End of year 9999. Unlike a temporary machine share, this
                // service lives with the space until explicitly revoked.
                let mut grant = MachineGrant::writer(253_402_300_799_000);
                grant.with_history = true;
                self.delegate_machine(writer, grant).await?;
                self.flush().await?;
            }
        }
        let status =
            self.checked_storage(self.inner.api.activate_publisher(self.id, writer).await?)?;
        if status.layout != Layout::Native || status.writer != Some(writer) {
            return Err(Error::Protocol(
                "native writer changed during activation".into(),
            ));
        }
        Ok(status)
    }
}
