//! All state changes and their audit events commit together. Terminate
//! live connections only after commit so retries cannot leak side effects.
use axum::extract::Path;
use fsync_server::{
    Effect, WriteTx,
    auth::session,
    hub::KillSelector,
    store::{
        Dir, KeyRange, run_read,
        tables::{self, AccountKind, AccountRow, AccountStatus},
    },
};
use serde::Deserialize;

use super::*;
use crate::host::{self, Registration};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Change {
    Quota {
        // Null explicitly restores the plan default. A missing field is an error.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        bytes: Option<u64>,
    },
    Plan {
        name: String,
    },
    Suspend,
    Restore,
    EndSessions,
    EndSession {
        session: String,
    },
    BlockDevice {
        device: String,
    },
    AllowDevice {
        device: String,
    },
}

fn update_access(
    state: &AppState,
    tx: &mut dyn WriteTx,
    id: Id,
    row: &mut AccountRow,
    change: &Change,
    now: Ms,
) -> Result<(&'static str, String, Vec<Effect>)> {
    if row.status == AccountStatus::Reset {
        return Err(bad("This account has been reset."));
    }
    let mut effects = Vec::new();
    let (action, detail) = match change {
        Change::Quota { bytes } => {
            if row.kind != AccountKind::Person
                || bytes.is_some_and(|n| n == 0 || n > 9_007_199_254_740_991)
            {
                return Err(bad(
                    "Choose a positive storage quota up to 8 PiB for a person.",
                ));
            }
            row.quota_override = *bytes;
            (
                "Changed quota",
                bytes.map_or_else(|| "Use plan default".to_owned(), |n| format!("{n} bytes")),
            )
        }
        Change::Plan { name } => {
            if row.kind != AccountKind::Person || state.cfg.plans.get(name).is_none() {
                return Err(bad("Unknown plan."));
            }
            row.plan.clone_from(name);
            // The new plan may keep fewer versions of existing files.
            fsync_server::domain::retention::plan_changed(tx, &id, now)?;
            ("Changed plan", name.clone())
        }
        Change::Suspend | Change::EndSessions => {
            let suspend = matches!(change, Change::Suspend);
            if suspend {
                if row.status != AccountStatus::Active {
                    return Err(bad("Account is already suspended."));
                }
                row.status = AccountStatus::Suspended;
            }
            session::require_signin(tx, &id, None, now)?;
            effects.push(Effect::Kill(KillSelector::Account(id)));
            // Machines have independent session keys. End them as well when
            // putting their owner on hold, including the live WebSockets.
            if suspend
                && row.kind == AccountKind::Person
                && let Some(chain) = state.chains.load(tx, &id)?
            {
                for (account, reg) in chain.machines() {
                    if reg.revoked_n.is_none() {
                        session::require_signin(tx, &account.0, None, now)?;
                        effects.push(Effect::Kill(KillSelector::Account(account.0)));
                    }
                }
            }
            if suspend {
                (
                    "Suspended account",
                    "Access paused and sessions ended".into(),
                )
            } else {
                (
                    "Ended all sessions",
                    "Cleared sign-in windows on every device".into(),
                )
            }
        }
        Change::Restore => {
            effects = fsync_server::domain::accounts::restore_suspended(id, row, now)
                .ok_or_else(|| bad("Account is not suspended."))?;
            let detail = match row.reset_effective_ms {
                Some(at) => format!(
                    "Removed the server hold. Account reset scheduled for {}",
                    fsync_server::ids::format_time(at)
                ),
                None => "Removed the server hold".into(),
            };
            ("Restored account", detail)
        }
        Change::BlockDevice { device } | Change::AllowDevice { device } => {
            let device = parse::<16>(device)?;
            let chain = state.chains.load(tx, &id)?.ok_or(MISSING)?;
            let current = chain
                .devices()
                .find(|d| d.device_id.0 == device && d.removed_n.is_none())
                .ok_or(MISSING)?;
            let block = matches!(change, Change::BlockDevice { .. });
            session::set_device_blocked(tx, &id, &device, block, now)?;
            if block {
                effects.push(Effect::Kill(KillSelector::Device(id, device)));
            }
            (
                if block {
                    "Blocked device"
                } else {
                    "Allowed device"
                },
                format!("{} · {}", current.label, hex::encode(device)),
            )
        }
        Change::EndSession { session: sid } => {
            if sid.len() > 128 {
                return Err(bad("Invalid session."));
            }
            let prefix = tables::session_by_device::prefix1(&id);
            let mut found = None;
            let mut after = None::<Vec<u8>>;
            loop {
                let mut hi = Vec::new();
                let mut range = KeyRange::prefix(&prefix, &mut hi);
                if let Some(key) = &after {
                    range.start = std::ops::Bound::Excluded(key);
                }
                let keys = tables::session_by_device::T.scan_keys(tx, range, 256, Dir::Asc)?;
                for k in &keys {
                    let key = tables::session_by_device::decode_key(k)?;
                    if let Some(record) = tables::session::T.get(tx, &key.token_hash)?
                        && record.account_id == id
                        && record.session_id == *sid
                    {
                        found = Some((k.clone(), key.token_hash));
                        break;
                    }
                }
                if found.is_some() || keys.len() < 256 {
                    break;
                }
                after = keys.last().cloned();
            }
            let (key, hash) = found.ok_or(MISSING)?;
            tables::session::T.delete(tx, &hash)?;
            tables::session_by_device::T.delete(tx, &key)?;
            effects.push(Effect::Kill(KillSelector::Session(hash)));
            ("Ended session", "Revoked one session".into())
        }
    };
    Ok((action, detail, effects))
}

pub(super) async fn update(
    State(admin): State<Service>,
    Extension(op): Extension<Operator>,
    Path(key): Path<String>,
    Json(change): Json<Change>,
) -> Reply {
    let id = parse::<32>(&key)?;
    let state = admin.state.clone();
    admin
        .state
        .write_effects(move |tx| -> Result<_> {
            let now = state.now_ms();
            let mut row = tables::account::T.get(tx, &id)?.ok_or(MISSING)?;
            let (action, detail, effects) = update_access(&state, tx, id, &mut row, &change, now)?;
            if matches!(
                change,
                Change::Quota { .. } | Change::Plan { .. } | Change::Suspend | Change::Restore
            ) {
                tables::account::T.put(tx, &id, &row)?;
            }
            journal::Event::new(&op, now, action, Some(id), detail)?.record(tx)?;
            Ok(((), effects))
        })
        .await?;
    admin.directory.invalidate();
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Invitation {
    label: String,
    hours: u32,
}

pub(super) async fn invite(
    State(admin): State<Service>,
    Extension(op): Extension<Operator>,
    Json(request): Json<Invitation>,
) -> Reply {
    let label = request.label.trim().to_owned();
    if label.len() > 128
        || label.chars().any(char::is_control)
        || !(1..=168).contains(&request.hours)
    {
        return Err(bad(
            "Use a short label and a lifetime from one hour to seven days.",
        ));
    }
    let code = Zeroizing::new(token().map_err(|_| UNAVAILABLE)?);
    let id = digest(&code);
    let now = admin.state.now_ms();
    let expires = now + i64::from(request.hours) * 3_600_000;
    let item = Registration {
        label: label.clone(),
        issued: now,
        expires,
        bootstrap: false,
    };
    let event = journal::Event::new(
        &op,
        now,
        "Created invitation",
        None,
        format!("{label} · {} hours", request.hours),
    )?;
    run_write(admin.state.meta.clone(), move |tx| {
        host::save_invite(tx, &id, &item)?;
        event.record(tx)
    })
    .await?;
    Ok(Json(
        json!({"id":hex::encode(id),"url":format!("{}/#setup={}",admin.drive_url,code.as_str()),"expires":expires}),
    ))
}

pub(super) async fn revoke_invite(
    State(admin): State<Service>,
    Extension(op): Extension<Operator>,
    Path(key): Path<String>,
) -> Result<StatusCode> {
    let id = parse::<32>(&key)?;
    let now = admin.state.now_ms();
    run_write(admin.state.meta.clone(), move |tx| -> Result<()> {
        let item = host::INVITES
            .get(tx, &host::invite_key(&id))?
            .ok_or(MISSING)?;
        host::remove_invite(tx, &id)?;
        journal::Event::new(&op, now, "Revoked invitation", None, item.label)?.record(tx)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn invites(State(admin): State<Service>) -> Reply {
    let now = admin.state.now_ms();
    let mut entries = run_read(admin.state.meta.clone(), move |tx| {
        let mut entries = Vec::new();
        let mut after = None::<Vec<u8>>;
        loop {
            let mut hi = Vec::new();
            let mut range = KeyRange::prefix(host::REGISTRATION, &mut hi);
            if let Some(key) = &after {
                range.start = std::ops::Bound::Excluded(key);
            }
            let rows = host::INVITES.scan(tx, range, 256, Dir::Asc)?;
            let more = rows.len() == 256;
            for (key, r) in rows {
                if r.expires > now {
                    entries.push((
                        r.issued,
                        json!({
                            "id":hex::encode(&key[host::REGISTRATION.len()..]),"label":r.label,
                            "created":r.issued,"expires":r.expires,"bootstrap":r.bootstrap
                        }),
                    ));
                }
                after = Some(key);
            }
            if !more {
                break;
            }
        }
        Ok::<_, StoreError>(entries)
    })
    .await?;
    entries.sort_unstable_by_key(|(ms, _)| std::cmp::Reverse(*ms));
    Ok(Json(
        json!({"invitations":entries.into_iter().map(|(_,item)|item).collect::<Vec<_>>()}),
    ))
}
