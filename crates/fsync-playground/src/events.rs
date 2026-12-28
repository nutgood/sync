//! The SDK's application event stream is also part of the demonstration.
//! Keep payloads such as approvals, token proofs and reset data out of traces.
use crate::trace::Trace;
use fsync_client::{Event, EventStream};
use serde_json::json;

pub(super) fn observe(mut input: EventStream, device: String, trace: Trace) {
    wasm_bindgen_futures::spawn_local(async move {
        while let Some(e) = input.next().await {
            use Event::*;
            let (name, data) = match e {
                DeviceRemoved => ("DeviceRemoved", json!({})),
                DeviceVerificationRequired => ("DeviceVerificationRequired", json!({})),
                LiveChanged { space } => ("LiveChanged", json!({"space":space})),
                PinsChanged { space } => ("PinsChanged", json!({"space":space})),
                SpaceUpdated { space, seq } => ("SpaceUpdated", json!({"space":space,"seq":seq})),
                AccountUsageUpdated {
                    space,
                    seq,
                    account,
                } => (
                    "AccountUsageUpdated",
                    json!({"space": space, "seq":seq, "used":account.used, "reserved":account.reserved}),
                ),
                SpaceAccessChanged { space } => ("SpaceAccessChanged", json!({"space":space})),
                SpaceAdded { space } => ("SpaceAdded", json!({"space":space})),
                Tamper { space, .. } => ("Tamper", json!({"space":space})),
                FaultyOp { space, seq, .. } => ("FaultyOp", json!({"space":space,"seq":seq})),
                FaultyWriter { space, version } => {
                    ("FaultyWriter", json!({"space":space,"version":version}))
                }
                Conflict { space, node } => ("Conflict", json!({"space":space,"node":node})),
                WriteBlocked {
                    space,
                    intent,
                    code,
                } => (
                    "WriteBlocked",
                    json!({"space":space,"intent":intent,"code":code}),
                ),
                WriteCommitted { space, intent, seq } => (
                    "WriteCommitted",
                    json!({"space":space,"intent":intent,"seq":seq}),
                ),
                InviteReceived { invite } => ("InviteReceived", json!({"invite":invite})),
                InviteAwaitingConfirmation { space, invite, .. } => (
                    "InviteAwaitingConfirmation",
                    json!({"space":space,"invite":invite}),
                ),
                EnrollmentRequested { .. } => ("EnrollmentRequested", json!({})),
                CheckpointObjection { space, keyring_n } => (
                    "CheckpointObjection",
                    json!({"space":space,"keyring":keyring_n}),
                ),
                ResetStarted { .. } => ("ResetStarted", json!({})),
                MasterBlobFetched => ("MasterBlobFetched", json!({})),
                // The topology shows the latest state. Retain the key transitions
                // without exposing the SDK's error objects or enrollment details.
                StatusChanged(status) => (
                    "StatusChanged",
                    json!({"pending":status.pending_batches,"bytes":status.pending_bytes,
                    "realtime":status.realtime,"blocked":status.blocked.len(),"faults":status.faulted.len()}),
                ),
            };
            trace.record("sdk", json!({"device":device,"op":name,"data":data}));
        }
    });
}
