//! Operators select configured identifiers. Browser requests can never supply
//! paths, an endpoint, credentials, or a new profile for an existing space.
use super::*;
use axum::extract::{Path, Query};
use fsync_server::{
    Worker,
    pools::{Change, ControlError, Defaults},
    run_read,
};
use serde::Deserialize;

impl From<ControlError> for Problem {
    fn from(value: ControlError) -> Problem {
        match value {
            ControlError::Missing => MISSING,
            ControlError::Stale => Problem(
                StatusCode::CONFLICT,
                "Storage settings changed. Refresh and review them again.",
            ),
            ControlError::Invalid(detail) => bad(detail),
            ControlError::Store(_) => UNAVAILABLE,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    after: Option<String>,
}

pub(super) async fn list(
    State(admin): State<Service>,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Reply {
    let owner = parse::<32>(&id)?;
    let after = page.after.as_deref().map(parse::<16>).transpose()?;
    let st = admin.state.clone();
    let page = run_read(st.meta.clone(), move |tx| {
        st.pools
            .account(tx, st.cfg.spaces, owner, after, st.now_ms())
    })
    .await?;
    let mut response = json!(page);
    response["workers"] = json!(admin.state.cfg.workers.enabled);
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    previous: Defaults,
    next: Defaults,
}

pub(super) async fn defaults(
    State(admin): State<Service>,
    Extension(op): Extension<Operator>,
    Path(id): Path<String>,
    Json(request): Json<Policy>,
) -> Reply {
    let owner = parse::<32>(&id)?;
    let st = admin.state.clone();
    run_write(st.meta.clone(), move |tx| -> Result<()> {
        st.pools
            .set_defaults(tx, st.cfg.spaces, owner, &request.previous, &request.next)?;
        let next = &request.next;
        let home = match next.home {
            None => "inherit",
            Some(fsync_proto::Confidentiality::E2ee) => "e2ee",
            Some(fsync_proto::Confidentiality::Plaintext) => "plaintext",
        };
        let encrypted = next.e2ee.as_ref().map_or("inherit", |n| n.pool.as_str());
        let plain = next
            .plaintext
            .as_ref()
            .map_or("inherit", |n| n.pool.as_str());
        let detail =
            format!("New roots · home {home} · encrypted {encrypted} · server-readable {plain}");
        journal::Event::new(
            &op,
            st.now_ms(),
            "Updated storage defaults",
            Some(owner),
            detail,
        )?
        .record(tx)?;
        Ok(())
    })
    .await?;
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RequestMove {
    revision: Option<String>,
    change: Change,
}

pub(super) async fn change(
    State(admin): State<Service>,
    Extension(op): Extension<Operator>,
    Path((owner, id)): Path<(String, String)>,
    Json(request): Json<RequestMove>,
) -> Reply {
    let owner = parse::<32>(&owner)?;
    let id = parse::<16>(&id)?;
    let st = admin.state.clone();
    if !st.cfg.workers.enabled
        && !matches!(
            request.change,
            Change::Dismiss | Change::Pause | Change::Sharing { .. } | Change::Withdraw { .. }
        )
    {
        return Err(bad(
            "Enable background workers before starting a storage operation.",
        ));
    }
    st.check_storage_move(owner, id, request.revision.as_deref(), &request.change)
        .await?;
    let sharing = matches!(request.change, Change::Sharing { .. });
    let sequencer = if sharing {
        Some(st.hub.lock_spaces(&[id]).await)
    } else {
        None
    };
    admin
        .state
        .write_effects_locked(sequencer, move |tx| -> Result<_> {
            let now = st.now_ms();
            let detail = st.pools.change(
                tx,
                owner,
                id,
                request.revision.as_deref(),
                &request.change,
                now,
            )?;
            journal::Event::new(&op, now, "Space storage", Some(owner), detail)?.record(tx)?;
            let mut effects = Vec::new();
            if let Change::Sharing {
                previous,
                next,
                access,
            } = request.change
                && (access <= previous) != (access <= next)
            {
                effects.push(fsync_server::Effect::Space(
                    id,
                    fsync_server::hub::SpaceEvent::ServerAccessChanged,
                ));
            }
            effects.push(fsync_server::Effect::Kick(Worker::StorageMoves));
            Ok(((), effects))
        })
        .await?;
    Ok(Json(json!({"ok":true})))
}
