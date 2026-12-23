//! Shared projections for the worker and application-specific UIs.

use fsync_client::{AccountStatus, Error, SignUpOutcome, Status, Sync};
use serde_json::{Value, json};

pub(crate) fn status(s: &Status) -> Value {
    json!({"online":s.online, "realtime":s.realtime, "pending":s.pending_batches,
           "bytes":s.pending_bytes, "blocked":s.blocked.len(), "faults":s.faulted.len()})
}

pub(crate) async fn phase(s: &Sync) -> Result<Value, Error> {
    if s.account_status() == AccountStatus::NoAccount
        && let SignUpOutcome::AccountExists { .. } = s.sign_up().await?
    {
        return Ok(json!({"phase":"newDevice"}));
    }
    match s.account_status() {
        AccountStatus::MasterKeyUnconfirmed { .. } => {
            let key = s.master_key_ceremony().ok_or(Error::Rng)?;
            Ok(json!({"phase":"backup", "text":key.text, "groups":key.ask_groups}))
        }
        AccountStatus::PendingEnrollment {
            code, fingerprint, ..
        } => Ok(json!({"phase":"pairing", "code":code, "fingerprint":fingerprint})),
        AccountStatus::Ready {
            account_id,
            device_id,
        } => Ok(json!({"phase":"ready", "account":account_id, "device":device_id})),
        AccountStatus::Reset { .. } => Err(Error::InvalidArgument(
            "An account reset is pending.".into(),
        )),
        AccountStatus::NoAccount => Err(Error::NoAccount),
    }
}

#[cfg(feature = "sqlite")]
pub(crate) fn pin_state(s: fsync_client::PinState) -> &'static str {
    use fsync_client::PinState;
    match s {
        PinState::Ready => "ready",
        PinState::Refreshing => "refreshing",
        PinState::StorageFull => "storageFull",
        PinState::TooLarge => "tooLarge",
        PinState::Unavailable => "unavailable",
    }
}
