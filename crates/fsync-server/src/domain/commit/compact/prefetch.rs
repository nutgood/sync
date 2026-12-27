//! Transaction-local access hints for the small-write path. On PostgreSQL
//! they fold independent point reads and guard acquisitions into sets.
//! No checks depend on these hints or on cached data from another request.
use super::*;
use crate::Table;
use fsync_proto::api::EdgeBatch;

pub(super) fn prepare_publication(
    tx: &mut dyn WriteTx,
    new: &NewBatch,
    session: &SessionCtx,
    edges: &EdgeBatch,
    upload: Option<&Prepared>,
    now: Ms,
) -> ApiResult<()> {
    let s = &new.auth.space_id;
    let a = &new.auth.space.owner;
    let ns = &new.auth.space.namespace;
    let batch = &new.verified;
    let device = &batch.device_id.0;
    let seq = new.head.seq + 1;
    let mut blind = vec![
        (Table::Log, tables::log::key(s, seq)),
        (Table::LogHead, tables::log_head::key(s, seq)),
        (Table::Devseq, tables::devseq::key(s, device)),
        (
            Table::Devbatch,
            tables::devbatch::key(s, device, batch.device_seq),
        ),
        (Table::SpaceHead, tables::space_head::key(s)),
    ];
    let mut updates = vec![
        (
            Table::Position,
            tables::position::key(s, &session.device_id),
        ),
        (Table::NsUsed, tables::ns_used::key(a, ns)),
        (
            Table::WriterUsed,
            tables::writer_used::key(s, &session.account_id),
        ),
    ];
    let mut reads = vec![
        (Table::Account, tables::account::key(a)),
        (Table::NsManifest, tables::ns_manifest::key(ns)),
    ];
    for (i, op) in batch.ops.iter().enumerate() {
        if let fsync_proto::op::OpPlain::Version(v) = &op.plain {
            let tag = &op.node_tag.0;
            blind.push((Table::Version, tables::version::key(s, tag, seq, i as u16)));
            blind.push((
                Table::VersionId,
                tables::version_id::key(s, tag, &v.version_id.0),
            ));
            reads.extend(
                v.parents
                    .iter()
                    .map(|p| (Table::VersionId, tables::version_id::key(s, tag, &p.0))),
            );
        }
    }
    for item in &edges.items {
        let m = &item.manifest_id.0;
        updates.extend([
            (Table::Mstate, tables::mstate::key(a, m)),
            (Table::ManifestSpace, tables::manifest_space::key(a, m, s)),
            (Table::SpaceManifest, tables::space_manifest::key(s, m)),
            (Table::Mroot, tables::mroot::key(a, m)),
        ]);
        blind.push((Table::MstatePending, tables::mstate_pending::key(now, a, m)));
        reads.push((Table::ManifestDrop, tables::manifest_drop::key(a, m)));
        for (index, part) in item.chunk_ids.iter().enumerate() {
            let c = &part.0;
            blind.push((Table::Medge, tables::medge::key(a, m, index as u32)));
            updates.extend([
                (Table::MedgeSet, tables::medge_set::key(a, m, c)),
                (Table::MedgeRev, tables::medge_rev::key(a, c, m)),
                (Table::ChunkRef, tables::chunk_ref::key(a, c)),
            ]);
        }
    }
    if let Some(p) = upload {
        let id = &p.ctx.reservation_id;
        if let Some(row) = tables::reservation::T.get(tx, &tables::reservation::key(id))? {
            blind.extend([
                (
                    Table::ReservationBySpace,
                    tables::reservation_by_space::key(s, id),
                ),
                (
                    Table::ReservationExpiry,
                    tables::reservation_expiry::key(row.expires_ms, id),
                ),
            ]);
        }
        if p.remote.is_none() {
            blind.extend(
                p.missing
                    .iter()
                    .map(|u| (Table::BlobDelete, tables::blob_delete::key(&u.id))),
            );
        }
    }
    tx.prepare_writes(&mut blind.into_iter())?;
    // The file and the signed change update many of the same keys.
    // Fetch both groups together, with the reservation already locked.
    if let Some(p) = upload.filter(|p| !p.missing.is_empty()) {
        manifests::prefetch_stage(tx, &p.ctx, p.missing.iter().map(|u| &u.id), now, updates)?;
    } else {
        tx.prefetch_for_update(&mut updates.into_iter())?;
    }
    tx.prefetch(&mut reads.into_iter())?;
    Ok(())
}
