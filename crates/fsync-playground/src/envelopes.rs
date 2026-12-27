//! What an observer can learn from the three signed histories. Decode the
//! protocol types here. Never put whole envelopes, key bytes, wraps or
//! payloads into the trace, even for a server-readable space.
use crate::{Playground, Result};
use fsync_proto::{
    chain::{ChainBody, ChainEntry, Signer, state::AccountState},
    codec::{Decoder, Encode, from_slice},
    ids::{self, HEAD_0, Head, SpaceId},
    keyring::KeyringEntry,
    log::{self, Batch, BatchError},
};
use fsync_server::store::{MetaStore, StoreError, Table, tables};
use serde_json::{Value, json};

const OP_PREVIEW: usize = 16;

// Read the boundaries from the canonical CBOR emitted by the library.
// Each item has a field name, a value start (past any byte string length)
// and an exclusive end. The reader can draw the layout without receiving
// any of the contents. In particular, a plaintext space is not an excuse
// to return unredacted application payloads to a trace.
fn op_layout(encoded: &[u8]) -> Option<Vec<(&str, usize, usize)>> {
    let mut d = Decoder::new(encoded);
    let count = d.map().ok()?;
    let mut fields = Vec::with_capacity(count);
    for _ in 0..count {
        let name = d.text().ok()?;
        let size = match name {
            "ct" | "node_tag" | "plain" | "nonce" => d.bytes().ok()?.len(),
            _ => d.raw().ok()?.len(),
        };
        let end = d.position();
        fields.push((name, end - size, end));
    }
    d.finish().ok()?;
    Some(fields)
}

// Reuse the protocol's Merkle function on each subtree. The guide can
// highlight a path without shipping any operation body to the page.
fn hash_tree(batch: &Batch) -> Option<Value> {
    fn branch(leaves: &[[u8; 32]], start: usize) -> Value {
        let mut node = json!({
            "start": start, "end": start + leaves.len(),
            "hash": hex::encode(log::merkle_root(leaves))
        });
        if leaves.len() > 1 {
            let split = leaves.len().next_power_of_two() / 2;
            node["children"] = json!([
                branch(&leaves[..split], start),
                branch(&leaves[split..], start + split),
            ]);
        }
        node
    }
    if batch.ops.len() > OP_PREVIEW {
        return None;
    }
    let leaves: Vec<_> = batch
        .ops
        .iter()
        .map(|o| log::merkle_leaf(&o.to_cbor()))
        .collect();
    Some(branch(&leaves, 0))
}

pub fn summarize(table: Table, value: &[u8], row: &mut Value) {
    match table {
        Table::Chain => {
            if let Ok(entry) = from_slice::<ChainEntry>(value) {
                let mut fields = json!({
                    "n":entry.n, "kind":entry.body.kind(), "suite":entry.suite,
                    "signature_bytes":entry.sig.len(), "previous":hex::encode(entry.prev.0),
                    "hash":hex::encode(ids::chain_entry_hash(value).0),
                    "signer":match entry.signer {Signer::Device(d)=>hex::encode(d.0),Signer::Master=>"master".into()}
                });
                match entry.body {
                    ChainBody::Create(b) => {
                        fields["device_id"] = json!(hex::encode(b.device.device_id.0));
                        fields["key_id"] = json!(hex::encode(b.primary.key_id.0));
                        fields["signing_public_bytes"] = json!(b.device.dsig_public.len());
                        fields["kem_public_bytes"] = json!(b.device.dkem_public.len());
                    }
                    ChainBody::EnrollDevice(b) => {
                        fields["device_id"] = json!(hex::encode(b.device.device_id.0));
                        fields["signing_public_bytes"] = json!(b.device.dsig_public.len());
                        fields["kem_public_bytes"] = json!(b.device.dkem_public.len());
                        fields["grants"]=json!(b.grants.iter().map(|g|json!({
                        "key_id":hex::encode(g.key_id.0),"generation":g.generation,"wrapped_bytes":g.wrapped_private.len()
                    })).collect::<Vec<_>>());
                    }
                    ChainBody::AddKey(b) => {
                        fields["key_id"] = json!(hex::encode(b.key_id.0));
                        fields["recoverable"] = json!(b.recoverable);
                        fields["holders"] = json!(b.grants.len());
                        fields["copies"] = crate::access::holders(&b.grants);
                    }
                    ChainBody::RotateKey(b) => {
                        fields["key_id"] = json!(hex::encode(b.key_id.0));
                        fields["generation"] = json!(b.generation);
                        fields["holders"] = json!(b.grants.len());
                        fields["copies"] = crate::access::holders(&b.grants);
                    }
                    ChainBody::RemoveDevice(b) => {
                        fields["device_id"] = json!(hex::encode(b.device_id.0))
                    }
                    ChainBody::GrantKey(b) => {
                        fields["device_id"] = json!(hex::encode(b.device_id.0));
                        fields["key_id"] = json!(hex::encode(b.key_id.0));
                        fields["generation"] = json!(b.generation);
                        fields["wrapped_bytes"] = json!(b.wrapped_private.len());
                    }
                    ChainBody::RegisterMachine(b) => {
                        fields["machine_id"] = json!(hex::encode(b.account_id.0));
                    }
                    ChainBody::RevokeMachine(b) => {
                        fields["machine_id"] = json!(hex::encode(b.account_id.0));
                    }
                    ChainBody::MasterKey(b) => {
                        fields["signing_public_bytes"] = json!(b.master_public.len());
                        fields["kem_public_bytes"] =
                            json!(b.master_kem_public.map(|key| key.len()));
                    }
                }
                row["fields"] = fields;
            }
        }
        Table::Keyring => {
            if let Ok(r) = tables::decode_row::<tables::KeyringRow>(table, value)
                && let Ok(k) = from_slice::<KeyringEntry>(&r.entry)
            {
                let fields = &mut row["fields"];
                fields["n"] = json!(k.n);
                fields["kind"] = json!(format!("{:?}", k.kind()));
                fields["suite"] = json!(k.suite);
                fields["device_id"] = json!(hex::encode(k.device_id.0));
                fields["signature_bytes"] = json!(k.sig.len());
                fields["previous"] = json!(hex::encode(k.prev.0));
                fields["log_seq"] = json!(k.log_seq);
                fields["log_head"] = json!(hex::encode(k.log_head.0));
                crate::access::decision(&k.body, fields);
            }
        }
        Table::Log => {
            if let Ok(r) = tables::decode_row::<tables::LogRow>(table, value)
                && let Ok(batch) = from_slice::<Batch>(&r.batch)
            {
                let f = &mut row["fields"];
                f["batch_id"] = json!(hex::encode(ids::batch_id(&r.batch).0));
                f["root"] = json!(hex::encode(batch.root.0));
                f["signature_bytes"] = json!(batch.sig.len());
                f["suite"] = json!(batch.suite);
                f["device_seq"] = json!(batch.device_seq);
                f["seen_seq"] = json!(batch.seen_seq);
                f["seen_head"] = json!(hex::encode(batch.seen_head.0));
                f["keyring_len"] = json!(batch.keyring_len);
                f["op_count"] = json!(batch.ops.len());
                f["ops"] = json!(
                    batch
                        .ops
                        .iter()
                        .take(OP_PREVIEW)
                        .map(|o| {
                            let encoded = o.to_cbor();
                            json!({
                                "kind":format!("{:?}",o.kind()),
                                "encoded_bytes":encoded.len(), "layout":op_layout(&encoded),
                                "ad_bytes":o.ad(&batch.space_id).len(),"suite":o.suite,
                                "version":o.version,"tag_bytes":fsync_crypto::aead::TAG_LEN,
                                "epoch":o.epoch,"tag":hex::encode(o.node_tag.0),
                                "version_id":o.plain.version_id().map(|id|hex::encode(id.0)),
                                "payload_bytes":o.ct.len(),"nonce_bytes":o.nonce.len(),
                                "leaf":hex::encode(log::merkle_leaf(&encoded))
                            })
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
        _ => {}
    }
}

impl Playground {
    /// Replay the author's signed device history and verify one stored
    /// batch. This diagnostic never signs, decrypts or mutates anything.
    /// The SDK handles the wider membership and freshness checks at sync.
    pub(super) fn verify_saved_change(&self, c: &Value) -> Result<Value> {
        let sid: SpaceId = match c.get("space") {
            Some(id) => serde_json::from_value(id.clone())?,
            None => self.home.get(),
        };
        let mut saved = None;
        self.db.read(&mut |tx| {
            let space = tables::space::T
                .get(tx, &tables::space::key(&sid.0))?
                .ok_or(StoreError::Aborted)?;
            let head = tables::space_head::T
                .get(tx, &tables::space_head::key(&sid.0))?
                .ok_or(StoreError::Aborted)?;
            let seq = c["seq"].as_u64().unwrap_or(head.seq);
            let item = tables::log::T
                .get(tx, &tables::log::key(&sid.0, seq))?
                .ok_or(StoreError::Aborted)?;
            let prev = if seq <= 1 {
                Some(HEAD_0)
            } else {
                tables::log_head::T
                    .get(tx, &tables::log_head::key(&sid.0, seq - 1))?
                    .map(|r| Head(r.head))
            };
            let acct = item.account_id;
            let chain_head = tables::chain_state::T
                .get(tx, &tables::chain_state::key(&acct))?
                .ok_or(StoreError::Aborted)?;
            let entries = (0..chain_head.len)
                .map(|n| {
                    tables::chain::T
                        .get(tx, &tables::chain::key(&acct, n))?
                        .ok_or(StoreError::Aborted)
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            saved = Some((space, seq, item, prev, chain_head.head, entries));
            Ok(())
        })?;
        let (space, seq, item, prev, head, entries) = saved.ok_or("No such change")?;
        let (first, rest) = entries.split_first().ok_or("No device history")?;
        let (mut account, _) = AccountState::genesis(first)?;
        for entry in rest {
            account.apply(entry)?;
        }
        if account.account_id().0 != item.account_id || account.head_hash().0 != head {
            return Err("The device history does not match its account".into());
        }
        let batch =
            log::verify_batch_static(&item.batch, &sid, space.min_suite, |owner, device, _| {
                if owner.0 != item.account_id || device.0 != item.device_id {
                    return Err(BatchError::BadSignature);
                }
                account
                    .device(device)
                    .map(|d| d.dsig_public.clone())
                    .ok_or(BatchError::BadSignature)
            })?;
        let linked = prev.map(|h| log::log_head(&h, &item.batch).0 == item.head);
        Ok(json!({
            "seq":seq,"space":sid,"chain":entries.len(),"author":batch.account_id,"device":batch.device_id,
            "ops":batch.ops.len(),"suite":batch.suite,"root":hex::encode(batch.root.0),
            "tree":hash_tree(&batch),"signed_bytes":batch.signed_body().len(),"batch_bytes":item.batch.len(),
            "signature":batch.sig.len(),"linked":linked,"previous":prev.map(|h|hex::encode(h.0)),
            "head":hex::encode(item.head),"verified":true
        }))
    }
}
