//! A conditional append with zero or more complete files.
//!
//! Metadata uses one transaction. Files need a durable cleanup record before
//! any external I/O. A second transaction rechecks every mutable condition,
//! stages all objects, registers the manifests and commits the signed batch.
//! No database transaction or space sequencer spans external storage I/O.
use super::*;
use crate::auth::commit::CommitAuth;
use crate::domain::manifests::{self, StageCtx};
use crate::domain::objects::{self, upload as remote};
use crate::domain::{quota, usage};
use crate::ids::{IdPrefix, mint_id};
use crate::{BlobKey, Table, run_write};
use fsync_crypto::chunk::chunk_id;
use fsync_proto::api::{AccountUsage, CommitRequest, CommitResponse, CompleteEdges, EdgeBatch};
use fsync_proto::ids::{ChunkId, ManifestId, edges_hash};
use fsync_proto::json::B64;
use futures_util::{StreamExt, stream};
use std::sync::Arc;

pub(crate) struct Input {
    batch: Bytes,
    edges: EdgeBatch,
    objects: Vec<objects::Upload>,
    size: u64,
}

impl Input {
    pub(crate) fn new(request: CommitRequest) -> ApiResult<Self> {
        let mut by_id = BTreeMap::new();
        let mut add = |data: fsync_proto::Bytes| -> ApiResult<[u8; 32]> {
            if data.0.is_empty() {
                return Err(ApiError::invalid("empty commit object"));
            }
            let id = chunk_id(&data.0);
            by_id.entry(id).or_insert_with(|| Bytes::from(data.0));
            Ok(id)
        };
        let mut items = Vec::with_capacity(request.files.len());
        let mut manifests = BTreeSet::new();
        for file in request.files {
            let manifest_id = ManifestId(add(file.manifest)?);
            if !manifests.insert(manifest_id.0) {
                return Err(ApiError::invalid("duplicate commit manifest"));
            }
            let mut chunk_ids = Vec::with_capacity(file.parts.len());
            for part in file.parts {
                chunk_ids.push(ChunkId(add(part)?));
            }
            items.push(CompleteEdges {
                manifest_id,
                edges_hash: edges_hash(&chunk_ids),
                chunk_ids,
            });
        }
        let objects = by_id
            .into_iter()
            .map(|(id, data)| objects::Upload {
                id,
                size: data.len() as u64,
                data: Some(data),
            })
            .collect::<Vec<_>>();
        let size = objects.iter().map(|item| item.size).sum();
        Ok(Self {
            batch: request.batch.0.into(),
            edges: EdgeBatch { items },
            objects,
            size,
        })
    }

    fn check(
        &self,
        st: &AppState,
        tx: &mut dyn WriteTx,
        caller: &Caller,
        space: [u8; 16],
        now: Ms,
    ) -> ApiResult<Checked> {
        let k = st
            .keyrings
            .load(tx, &space)?
            .ok_or_else(ApiError::not_found)?;
        check_batch_tx(
            st,
            tx,
            caller,
            space,
            &self.batch,
            &k,
            k.len(),
            false,
            true,
            now,
        )
    }

    // A signed batch may also refer to a previously staged manifest. It
    // must name every supplied file, with its exact ordered set of edges.
    fn validate_files(&self, batch: &Batch) -> ApiResult<()> {
        let mut missing = self
            .edges
            .items
            .iter()
            .map(|e| (e.manifest_id.0, e.edges_hash.0))
            .collect::<BTreeSet<_>>();
        for op in &batch.ops {
            let view = server_view(op).map_err(|e| ApiError::invalid(format!("op plain: {e}")))?;
            for (manifest, hash) in view.manifest.iter().chain(&view.other_manifest_refs) {
                missing.remove(&(manifest.0, hash.0));
            }
        }
        if !missing.is_empty() {
            return Err(ApiError::invalid(
                "commit files do not match signed references",
            ));
        }
        Ok(())
    }
}

fn receipt(
    st: &AppState,
    tx: &mut dyn WriteTx,
    caller: &Caller,
    c: Committed,
    now: Ms,
) -> ApiResult<CommitResponse> {
    let id = caller.ctx()?.account_id;
    let account = tables::account::T
        .get(tx, &tables::account::key(&id))?
        .ok_or_else(ApiError::unauthorized)?;
    let record = tables::log::T
        .get(tx, &tables::log::key(&c.space, c.seq))?
        .map(|row| B64(row.batch));
    Ok(CommitResponse {
        seq: c.seq,
        head: Head(c.head),
        record,
        account: AccountUsage {
            used: usage::account_used(&st.metering, tx, &id, now)?,
            reserved: usage::account_reserved(&st.metering, tx, &id, now)?,
            quota: usage::quota_of(&st.cfg, &account),
            plan: account.plan,
        },
    })
}

struct Prepared {
    caller: Caller,
    ctx: StageCtx,
    remote: Option<Vec<remote::Plan>>,
}

fn release(tx: &mut dyn WriteTx, id: &str) -> Result<(), StoreError> {
    if let Some(row) = tables::reservation::T.get(tx, &tables::reservation::key(id))? {
        quota::release_reservation(tx, id, &row)?;
    }
    Ok(())
}

impl Prepared {
    async fn put(&self, st: &AppState, input: &Input) -> ApiResult<()> {
        let store = match self.ctx.placement {
            Some(target) => {
                let pool = st.pools.resolve(target)?;
                pool.check().await?;
                pool
            }
            None => st.blobs.clone(),
        };
        // Always join all outstanding writes before dropping the stripes.
        let writes = input
            .objects
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let key = match &self.remote {
                    Some(plan) => plan[i].key(),
                    None => Some(BlobKey(item.id)),
                };
                (key, item.data.clone())
            })
            .collect::<Vec<_>>();
        let results = stream::iter(writes)
            .map(|(key, data)| {
                let store = &store;
                async move {
                    if let Some(key) = key {
                        let bytes = data.ok_or_else(ApiError::unavailable)?;
                        store.put(key, bytes).await?;
                    }
                    Ok::<_, ApiError>(())
                }
            })
            .buffer_unordered(8)
            .collect::<Vec<_>>()
            .await;
        results.into_iter().collect()
    }

    fn stage(
        &self,
        tx: &mut dyn WriteTx,
        input: &Input,
        owner: &[u8; 32],
        now: Ms,
    ) -> ApiResult<()> {
        let ctx = &self.ctx;
        let ids = input.objects.iter().map(|item| &item.id);
        match &self.remote {
            Some(plan) => {
                remote::prefetch_intents(tx, plan)?;
                manifests::prefetch_stage(tx, ctx, ids, now, [])?;
                for item in plan {
                    item.stage(tx, ctx, now)?;
                }
            }
            None => {
                let cleanup = ids
                    .clone()
                    .map(|id| (Table::BlobDelete, tables::blob_delete::key(id)));
                manifests::prefetch_stage(tx, ctx, ids, now, cleanup)?;
                for item in &input.objects {
                    manifests::stage_stored(tx, ctx, &item.id, item.size, now, None)?;
                    tables::blob_delete::T.delete(tx, &tables::blob_delete::key(&item.id))?;
                }
            }
        }
        manifests::register_batch_tx(tx, owner, &ctx.space_id, &input.edges, &ctx.writer, now)?;
        Ok(())
    }
}

// In the file case only, the physical writes have finished before entering
// this routine. No authority acquired before a PUT is trusted at publication.
enum Access {
    Request(CommitAuth),
    Upload(Prepared),
}

async fn publish(
    st: &AppState,
    mut access: Access,
    space: [u8; 16],
    input: Arc<Input>,
) -> ApiResult<CommitResponse> {
    let _guard = st.hub.lock_spaces(&[space]).await;
    let state = st.clone();
    st.write_effects(move |tx| {
        let now = state.now_ms();
        let caller = match &mut access {
            Access::Request(proof) => proof.authenticate(&state, tx, now)?,
            Access::Upload(p) => {
                objects::authorize_upload(&state, tx, &p.caller.principal, &p.ctx, now)?;
                p.caller.clone()
            }
        };
        let mut fx = CommitEffects::default();
        let committed = match input.check(&state, tx, &caller, space, now)? {
            Checked::Replay(c) => c,
            Checked::New(new) => {
                if let Access::Upload(p) = &access {
                    p.stage(tx, &input, &new.auth.space.owner, now)?;
                }
                apply_batch_tx(
                    &state,
                    tx,
                    &caller,
                    space,
                    &input.batch,
                    new,
                    Pruning::Now,
                    &mut fx,
                    now,
                )?
            }
        };
        if let Access::Upload(p) = &access {
            release(tx, &p.ctx.reservation_id)?;
        }
        Ok((
            receipt(&state, tx, &caller, committed, now)?,
            fx.into_effects(),
        ))
    })
    .await
}

enum Start {
    Replay(CommitResponse),
    Store(Box<Prepared>),
}

async fn with_files(
    st: AppState,
    mut proof: CommitAuth,
    space: [u8; 16],
    input: Arc<Input>,
) -> ApiResult<CommitResponse> {
    let _permit = st
        .file_batches
        .acquire()
        .await
        .map_err(|_| ApiError::unavailable())?;
    let ids = input.objects.iter().map(|item| item.id).collect::<Vec<_>>();
    let _stripes = if st.blobs.shared() {
        Vec::new()
    } else {
        st.chunk_locks.lock_many(&ids).await
    };
    let rid = mint_id(IdPrefix::Reservation)?;
    let (state, data, reservation_id) = (st.clone(), input.clone(), rid.clone());
    let start = run_write(st.meta.clone(), move |tx| {
        let now = state.now_ms();
        let caller = proof.authenticate(&state, tx, now)?;
        match data.check(&state, tx, &caller, space, now)? {
            Checked::Replay(c) => {
                return Ok::<_, ApiError>(Start::Replay(receipt(&state, tx, &caller, c, now)?));
            }
            Checked::New(new) => data.validate_files(&new.verified)?,
        }
        quota::reserve_tx(
            &state,
            tx,
            &caller.principal,
            space,
            data.size,
            &reservation_id,
            now,
        )?;
        let ctx = StageCtx {
            placement: state.pools.target(tx, space)?,
            reservation_id: reservation_id.clone(),
            space_id: space,
            writer: caller.ctx()?.account_id,
        };
        let remote = if state.blobs.shared() || ctx.placement.is_some() {
            let mut plan = remote::candidates(&data.objects, now, ctx.placement)?;
            remote::prepare_tx(tx, &ctx, &mut plan)?;
            Some(plan)
        } else {
            manifests::queue_file_cleanup(tx, &ids)?;
            None
        };
        Ok(Start::Store(Box::new(Prepared {
            caller,
            ctx,
            remote,
        })))
    })
    .await?;
    let prepared = match start {
        Start::Replay(receipt) => return Ok(receipt),
        Start::Store(p) => *p,
    };
    let result = async {
        let _admission = st.uploads.admit(prepared.ctx.writer, input.size).await?;
        prepared.put(&st, &input).await?;
        publish(&st, Access::Upload(prepared), space, input).await
    }
    .await;
    if result.is_err() {
        // The cleanup workers own unfinished files/objects. Never unlink
        // on an uncertain commit. A crash also leaves a normal expiring
        // reservation, never a permanent charge.
        run_write(st.meta.clone(), move |tx| release(tx, &rid)).await?;
    }
    result
}

pub(crate) async fn submit(
    st: AppState,
    proof: CommitAuth,
    space: [u8; 16],
    input: Input,
) -> ApiResult<CommitResponse> {
    let input = Arc::new(input);
    if input.objects.is_empty() {
        return publish(&st, Access::Request(proof), space, input).await;
    }
    // Disconnects must not interrupt the cleanup journal between a durable
    // write and its publication.
    crate::runtime::spawn(with_files(st, proof, space, input))
        .await
        .map_err(|e| ApiError::internal(format!("small file commit: {e}")))?
}
