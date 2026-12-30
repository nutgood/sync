//! Shared projections for the worker and application-specific UIs.

use fsync_client::{
    AccountStatus, EnrollmentOutcome, EnrollmentRequest, Error, KeyChoice, SignUpOutcome, Status,
    Sync,
};
use serde_json::{Value, json};

pub(crate) fn status(s: &Status) -> Value {
    json!({"online":s.online, "realtime":s.realtime, "pending":s.pending_batches,
           "bytes":s.pending_bytes, "blocked":s.blocked.len(), "faults":s.faulted.len(),
           "updateRequired":s.update_required, "waitingForMemory":s.waiting_for_memory,
           "documentErrors":s.document_errors, "storageFull":s.storage_full,
           "historyIncomplete":s.history_incomplete,
           "resetAt":s.reset_at_ms})
}

pub(crate) async fn phase(s: &Sync) -> Result<Value, Error> {
    if s.device_status() == AccountStatus::NoAccount
        && let SignUpOutcome::AccountExists { .. } = s.sign_up().await?
    {
        return Ok(json!({"phase":"newDevice"}));
    }
    match s.device_status() {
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
        AccountStatus::Reset { .. } => unreachable!("device status excludes reset notices"),
        AccountStatus::NoAccount => Err(Error::NoAccount),
    }
}

/// Wait for another device to approve this one and return the key it was given. A tab
/// that asks after another one finished the same request gets the result as well.
pub(crate) async fn approval(s: &Sync) -> Result<KeyChoice, Error> {
    if matches!(s.device_status(), AccountStatus::Ready { .. }) && !s.plaintext_only() {
        return Ok(match s.holds_primary_key().await? {
            true => KeyChoice::Primary,
            false => KeyChoice::Own,
        });
    }
    match s.await_enrollment().await? {
        EnrollmentOutcome::Approved { key } => Ok(key),
        EnrollmentOutcome::Declined | EnrollmentOutcome::Expired => Err(Error::InvalidArgument(
            "Device approval expired or was declined.".into(),
        )),
    }
}

/// Approve with the key the person chose, which never exceeds the request.
pub(crate) async fn approve(
    s: &Sync,
    request: &EnrollmentRequest,
    key: KeyChoice,
) -> Result<(), Error> {
    if request.requested_key == KeyChoice::Own && key != KeyChoice::Own {
        return Err(Error::InvalidArgument(
            "This app only requested a key of its own.".into(),
        ));
    }
    s.devices().approve_request(request, key).await
}

pub(crate) fn pin_summary(p: fsync_client::PinInfo) -> Value {
    json!({"space":p.space, "node":p.node, "files":p.files, "documents":p.documents, "bytes":p.bytes,
        "skipped":p.skipped, "state":pin_state(p.state)})
}

pub(crate) fn offline(s: &Sync, items: Vec<Value>) -> Result<Value, Error> {
    let (used, limit) = s.pin_usage();
    let databases: Vec<_> = s.stream_pins()?.into_iter().filter_map(|p| {
        let name = p.name.strip_prefix("org.fsync.sqlite/")?;
        Some(json!({"space":p.space, "name":name, "version":p.version, "state":pin_state(p.state),
            "bytes":p.bytes, "events":p.events}))
    }).collect();
    Ok(json!({"items":items,"databases":databases, "used":used, "limit":limit}))
}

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
