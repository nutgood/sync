//! Session-only reference protocol. No invocation accepts a link bearer.
//! Every response is private and must be reauthorized, including retries.
use crate::{
    auth::{Authed, BodyLimit},
    domain::references,
    error::{ApiError, ApiResult},
    state::AppState,
    store::{run_read, run_write},
};
use axum::{
    Extension, Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use fsync_proto::{Decode, Encode, references::*};

/// How long a fetch may wait for its turn. Leaves most of the client's deadline.
const FETCH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/references/commit", post(commit))
        .route("/v1/references/commit-batch", post(commit_batch))
        .route("/v1/references/withdraw-link", post(withdraw_link))
        .route("/v1/references/locate", post(locate))
        .route("/v1/references/history", post(history))
        .route("/v1/references/archive", post(archive))
        .route("/v1/references/deliver", post(deliver))
        .route("/v1/references/deliver-batch", post(deliver_batch))
        .route("/v1/references/deliver-links", post(deliver_links))
        .route("/v1/references/inspect", post(inspect))
        .route("/v1/references/attest", post(attest))
        .route("/v1/references/follow", post(follow))
        .route("/v1/references/query", post(query))
        .route("/v1/references/compact", post(compact))
        .route("/v1/references/acknowledge", post(acknowledge))
        .route("/v1/references/current", post(current))
        .route("/v1/references/fetch", post(fetch))
        .route_layer(Extension(BodyLimit::new(MAX_SIGNED_BYTES)))
}

fn body<B: Decode>(st: &AppState, a: &Authed) -> ApiResult<B> {
    a.session()?;
    if !st.cfg.shared_refs {
        return Err(ApiError::not_found());
    }
    fsync_proto::from_slice(a.cbor()?).map_err(|_| ApiError::invalid("invalid reference request"))
}

fn reply(value: impl Encode) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/cbor"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        value.to_cbor(),
    )
        .into_response()
}

async fn commit_batch(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ops: Vec<Signed> = body(&st, &a)?;
    let result = run_write(st.meta.clone(), move |tx| {
        references::commit_batch(&st, tx, &a.principal, &ops)
    })
    .await?;
    Ok(reply(result))
}

async fn commit(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let op: Signed = body(&st, &a)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::commit(&st, tx, &a.principal, &op)
    })
    .await?;
    Ok(reply(receipt))
}

async fn withdraw_link(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: WithdrawLink = body(&st, &a)?;
    let result = run_write(st.meta.clone(), move |tx| {
        references::withdraw_link(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(result))
}

async fn locate(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: Locate = body(&st, &a)?;
    let result = run_read(st.meta.clone(), move |tx| {
        references::locate(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(result))
}

async fn history(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: History = body(&st, &a)?;
    let page = run_read(st.meta.clone(), move |tx| {
        references::history(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(page))
}

async fn archive(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: Archive = body(&st, &a)?;
    let page = run_read(st.meta.clone(), move |tx| {
        references::archive(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(page))
}

async fn inspect(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: Inspection = body(&st, &a)?;
    let page = run_read(st.meta.clone(), move |tx| {
        references::inspect(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(page))
}

async fn deliver(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let d: Delivery = body(&st, &a)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::deliver(&st, tx, &a.principal, &d)
    })
    .await?;
    Ok(reply(receipt))
}

async fn deliver_links(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let ops: Vec<Delivery> = body(&st, &a)?;
    let result = run_write(st.meta.clone(), move |tx| {
        references::deliver_links(&st, tx, &a.principal, &ops)
    })
    .await?;
    Ok(reply(result))
}

async fn deliver_batch(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let batch: DeliveryBatch = body(&st, &a)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::deliver_batch(&st, tx, &a.principal, &batch)
    })
    .await?;
    Ok(reply(receipt))
}

async fn attest(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let d: Attest = body(&st, &a)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::attest(&st, tx, &a.principal, &d)
    })
    .await?;
    Ok(reply(receipt))
}

fn feed_request(st: &AppState, a: &Authed, follow: bool) -> ApiResult<(Follow, Option<u16>)> {
    if let Ok(request) = body::<FollowWithReferences>(st, a) {
        if request.version != VERSION
            && !(follow
                && matches!(
                    request.version,
                    FollowWithReferences::ADDITIONS | FollowWithReferences::PREPARING
                ))
        {
            return Err(ApiError::invalid("unsupported reference page format"));
        }
        return Ok((request.request, Some(request.version)));
    }
    Ok((body::<Follow>(st, a)?, None))
}

async fn follow(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let (d, version) = feed_request(&st, &a, true)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        if let Some(v) = version.filter(|v| *v != VERSION) {
            references::follow_additions(&st, tx, &a.principal, &d, v)
        } else {
            references::follow(&st, tx, &a.principal, &d, version.is_some())
        }
    })
    .await?;
    Ok(reply(receipt))
}

async fn query(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: SelectLinks = body(&st, &a)?;
    let page = run_read(st.meta.clone(), move |tx| {
        references::query(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(page))
}

async fn compact(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let (d, version) = feed_request(&st, &a, false)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::compact(&st, tx, &a.principal, &d, version.is_some())
    })
    .await?;
    Ok(reply(receipt))
}

async fn acknowledge(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let d: Acknowledge = body(&st, &a)?;
    let receipt = run_write(st.meta.clone(), move |tx| {
        references::acknowledge(&st, tx, &a.principal, &d)
    })
    .await?;
    Ok(reply(receipt))
}

async fn current(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: ReadCurrent = body(&st, &a)?;
    let current = run_read(st.meta.clone(), move |tx| {
        references::current(&st, tx, &a.principal, &q)
    })
    .await?;
    Ok(reply(current))
}

async fn fetch(State(st): State<AppState>, a: Authed) -> ApiResult<Response> {
    let q: Fetch = body(&st, &a)?;
    let _permit = crate::runtime::time::timeout(FETCH_WAIT, st.reference_reads.acquire())
        .await
        .map_err(|_| ApiError::unavailable().detail("reference reads are busy"))?
        .map_err(|_| ApiError::unavailable())?;
    let authorize = || {
        let state = st.clone();
        let p = a.principal.clone();
        let request = q.clone();
        run_read(st.meta.clone(), move |tx| {
            references::fetch(&state, tx, &p, &request)
        })
    };
    let plan = authorize().await?;
    let (start, end) = q
        .range
        .as_ref()
        .map_or((0, plan.size), |r| (r.start, r.end));
    if start >= end || end > plan.size || end - start > super::discovery::MAX_CHUNK_BYTES {
        return Err(ApiError::invalid("invalid reference byte range"));
    }
    let blobs = match plan.placement {
        Some(target) => st.pools.resolve(target)?,
        None => st.blobs.clone(),
    };
    let data = st
        .stages
        .object
        .measure(blobs.get_range(plan.object, start, end - start))
        .await?;
    // The object-store read is asynchronous. Reauthorize after waiting for
    // storage and before sending any bytes. Never redirect to a bucket URL.
    // A storage pool can move the same chunk meanwhile. Its physical location
    // is not part of what the reader was authorized to receive.
    let current = authorize().await?;
    if (current.id, current.size) != (plan.id, plan.size) {
        return Err(ApiError::not_found());
    }
    Ok((
        [
            (header::CACHE_CONTROL, "private, no-store"),
            (header::CONTENT_TYPE, "application/octet-stream"),
        ],
        data,
    )
        .into_response())
}
