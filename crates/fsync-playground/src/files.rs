//! Paths, snapshots, history, pins and atomic batches in the client SDK.
use crate::{Device, Playground, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use fsync_client::{Confidentiality, MetaValue, Node, PutSource, Space, VersionKind};
use serde_json::{Value, json};

pub async fn node(space: &Space, c: &Value) -> Result<Node> {
    let node = if c["node"].is_string() {
        space
            .node_by_id(serde_json::from_value(c["node"].clone())?)
            .await?
    } else {
        space
            .node(c["path"].as_str().unwrap_or("/welcome.txt"))
            .await?
    };
    node.ok_or_else(|| "No such node in this replica".into())
}

/// A single-chunk file gives us an exact data length from the client's
/// directory. Keep this on the device side. Only show the breakdown when
/// the stored part and the container length match.
pub fn frame(profile: Option<Confidentiality>, size: Option<u64>) -> Option<Value> {
    use fsync_chunk::{consts, container};
    let size = size?;
    if profile != Some(Confidentiality::E2ee)
        || size <= consts::INLINE_MAX
        || size > consts::MIN_CHUNK
    {
        return None;
    }
    let total = container::container_len(size);
    let shape = container::shape(total).ok()?;
    Some(json!({
        "file":size,
        "length":consts::FRAME_LEN_PREFIX,
        "padding":shape.frame_len - consts::FRAME_LEN_PREFIX - size,
        "header":consts::HEADER,
        "segments":shape.nseg,
        "limit":consts::SEGMENT,
        "tag":consts::TAG,
        "total":total
    }))
}

pub fn bytes(c: &Value) -> Result<Vec<u8>> {
    const LIMIT: usize = 8 * 1024 * 1024;
    let bytes = if let Some(b) = c["base64"].as_str() {
        STANDARD.decode(b)?
    } else if let Some(n) = c["sample"].as_u64() {
        let len = usize::try_from(n)?;
        if len > LIMIT {
            return Err("Choose samples of at most 8 MiB".into());
        }
        let mut b = vec![0; len];
        let mut generator = blake3::Hasher::new();
        generator.update(b"playground sample");
        if let Some(variant) = c["variant"].as_u64().filter(|v| *v != 0) {
            generator.update(&variant.to_le_bytes());
        }
        generator.finalize_xof().fill(&mut b);
        if let Some(edit) = c["edit"].as_u64().filter(|v| *v != 0)
            && let Some(byte) = b.get_mut(len / 2)
        {
            *byte ^= u8::try_from(edit)?;
        }
        b
    } else {
        c["text"].as_str().unwrap_or_default().as_bytes().to_vec()
    };
    if bytes.len() > LIMIT {
        return Err("Try a file up to 8 MiB in this memory-only demo".into());
    }
    Ok(bytes)
}

impl Playground {
    pub(super) async fn files(&self, d: &Device, c: &Value, op: &str) -> Result<Value> {
        let path = c["path"].as_str().unwrap_or("/welcome.txt");
        let text = c["text"].as_str().unwrap_or_default();
        let profile = if c["profile"] == "plain" {
            Confidentiality::Plaintext
        } else {
            Confidentiality::E2ee
        };
        if op == "compare" {
            let mut results = Vec::new();
            if text.is_empty() || text.len() > 140 {
                return Err("Enter up to 140 bytes for the inline file comparison".into());
            }
            for (mode, name) in [
                (Confidentiality::E2ee, "Vault"),
                (Confidentiality::Plaintext, "Library"),
            ] {
                let s = d.sync.create_space_with_confidentiality(name, mode).await?;
                let file = s
                    .put(
                        "/receipt.txt",
                        PutSource::Bytes(text.as_bytes().to_vec()),
                        Default::default(),
                    )
                    .await?;
                s.flush().await?;
                results.push(json!({"space":s.id(),"node":file.id()}));
            }
            return Ok(json!({"files":results}));
        }
        if op == "new-space" || op == "home" {
            let name = if text.is_empty() { "Library" } else { text };
            let space = if op == "home" {
                d.sync.home(name, profile).await?
            } else {
                d.sync
                    .create_space_with_confidentiality(name, profile)
                    .await?
            };
            return Ok(json!({"space":space.id()}));
        }
        let space = self.selected(d, c).await?;
        match op {
            "put" => {
                let n = space
                    .put(path, PutSource::Bytes(bytes(c)?), Default::default())
                    .await?;
                return Ok(json!({"node":n.id()}));
            }
            "put-many" => {
                let mut items = Vec::new();
                for item in c["files"].as_array().ok_or("Choose files to upload")? {
                    let path = item["path"].as_str().ok_or("A path is required")?;
                    items.push((
                        path.to_owned(),
                        PutSource::Bytes(bytes(item)?),
                        Default::default(),
                    ));
                }
                let items = space.put_many(items).await?;
                let ids: Vec<_> = items.iter().map(Node::id).collect();
                return Ok(json!({"nodes":ids}));
            }
            "read-many" => {
                let mut nodes = Vec::new();
                let targets = c["nodes"]
                    .as_array()
                    .or_else(|| c["paths"].as_array())
                    .ok_or("Choose files to read")?;
                for id in targets {
                    let item = if c["nodes"].is_array() {
                        json!({"node":id})
                    } else {
                        json!({"path":id})
                    };
                    nodes.push(node(&space, &item).await?);
                }
                let jobs = nodes.iter().map(|n| async move {
                    let bytes = n.read_all().await?;
                    Ok::<_,fsync_client::Error>(json!({"node":n.id(),"bytes":bytes.len(),"digest":crate::trace::digest(&bytes)}))
                });
                // With zero latency the in-process router can finish an
                // entire HTTP call in the first poll. Opt into a link delay
                // so the SDK can observe overlapping reads and group them.
                let previous = d.wire.link.latency.get();
                let latency = if c["overlap"] == true {
                    previous.max(20)
                } else {
                    previous
                };
                d.wire.link.latency.set(latency);
                let results = futures::future::try_join_all(jobs).await;
                d.wire.link.latency.set(previous);
                return Ok(json!({"files":results?, "latency":latency}));
            }
            "batch" => {
                let mut tx = space.tx();
                let mut ids = vec![];
                for item in c["files"]
                    .as_array()
                    .ok_or("Choose files for this transaction")?
                {
                    let path = item["path"].as_str().ok_or("A path is required")?;
                    let n = tx
                        .put(path, PutSource::Bytes(bytes(item)?), Default::default())
                        .await?;
                    ids.push(n.id());
                }
                tx.commit().await?;
                return Ok(json!({"nodes":ids}));
            }
            "mkdir" => return Ok(json!({"node":space.mkdir(path).await?.id()})),
            "empty-trash" => {
                let roots = space
                    .directory()
                    .await?
                    .trash_roots()
                    .await?
                    .into_iter()
                    .map(|n| n.id)
                    .collect::<Vec<_>>();
                if !roots.is_empty() {
                    let plan = space.plan_trash(&roots).await?;
                    space.discard_trash(plan).await?;
                }
                return Ok(json!({"removed":roots.len()}));
            }
            "pending" => {
                let p = space.pending().await?;
                return Ok(
                    json!({"writes":p.iter().map(|w|json!({"intent":w.intent,"blocked":w.blocked,
                        "bytes":w.pending_bytes,"files":w.staged_files})).collect::<Vec<_>>()}),
                );
            }
            "export-pending" => {
                let id = c["intent"].as_u64().ok_or("Pick an intent")?;
                let files = d.sync.export_pending_files(space.id(), id).await?;
                return Ok(
                    json!({"files":files.into_iter().map(|(name,bytes)|json!({"name":name,"base64":STANDARD.encode(bytes)})).collect::<Vec<_>>()}),
                );
            }
            "cancel" => {
                space
                    .cancel_pending(c["intent"].as_u64().ok_or("Pick an intent")?)
                    .await?
            }
            "checkpoint" => {
                let info = space.checkpoint_now().await?;
                return Ok(
                    json!({"seq":info.seq,"keyring":info.keyring_n,"objections":info.objections}),
                );
            }
            "checkpoints" => {
                let infos = space.checkpoints().await?;
                return Ok(
                    json!({"checkpoints":infos.iter().map(|i|json!({"seq":i.seq,"keyring":i.keyring_n,
                    "signed":i.signed_at_ms,"objections":i.objections})).collect::<Vec<_>>()}),
                );
            }
            "space-usage" => return Ok(serde_json::to_value(space.usage().await?)?),
            "delete-space" => {
                if space.id() == self.home.get() {
                    return Err(
                        "Keep the shared Studio workspace. Choose a space you created.".into(),
                    );
                }
                space.delete().await?
            }
            "flush" => space.flush().await?,
            _ => {
                let n = node(&space, c).await?;
                match op {
                    "preview-write" | "preview-read" => {
                        let slot = if c["slot"] == 1 { 1 } else { 0 };
                        let previews = space.derivative_stream(n.id(), slot)?;
                        let reader = previews.reader().await?;
                        // Like Drive, prefix a derivative with the version it
                        // describes. A stream can retain the earlier preview
                        // while a new version waits for one of its own.
                        let versions = n.conflicts().await?;
                        let [version] = versions.as_slice() else {
                            if op == "preview-read" {
                                return Ok(json!({"slot":slot,"text":null}));
                            }
                            return Err("Choose a saved file with one current version".into());
                        };
                        let id = &version.id.0;
                        if op == "preview-write" {
                            if text.is_empty() || text.len() > 4096 {
                                return Err("Enter a preview of 1 to 4096 bytes".into());
                            }
                            if version.author != crate::identity::account(&d.sync)?
                                || !matches!(version.kind, VersionKind::Content { .. })
                            {
                                return Err("Choose a file version saved by this account.".into());
                            }
                            let mut data = id.to_vec();
                            data.extend_from_slice(text.as_bytes());
                            reader
                                .replace_derivative(n.id(), version.id, slot, &data)
                                .await?;
                            return Ok(json!({"node":n.id(),"slot":slot,"version":version.id}));
                        }
                        let latest = reader.latest(id.len() + 4096).await?;
                        let preview = latest
                            .as_ref()
                            .filter(|e| {
                                !version.author.is_zero()
                                    && e.account == version.author
                                    && matches!(version.kind, VersionKind::Content { .. })
                            })
                            .and_then(|entry| entry.data.strip_prefix(id.as_slice()))
                            .filter(|b| !b.is_empty())
                            .and_then(|b| std::str::from_utf8(b).ok());
                        return Ok(json!({"slot":slot,"version":version.id,"text":preview}));
                    }
                    "read" | "download" => {
                        let range = c["start"].as_u64().zip(c["end"].as_u64());
                        let mut r = if c["version"].is_string() {
                            n.at(serde_json::from_value(c["version"].clone())?)
                                .await?
                                .read(range)
                        } else {
                            n.read(range)
                        };
                        let data = r.read_to_end().await?;
                        let mut out =
                            json!({"bytes":data.len(),"digest":crate::trace::digest(&data)});
                        if op == "download" {
                            out["base64"] = json!(STANDARD.encode(&data))
                        } else {
                            let preview = &data[..data.len().min(65536)];
                            out["text"] = json!(String::from_utf8_lossy(preview));
                            out["binary"] = json!(
                                std::str::from_utf8(preview).is_err() || preview.contains(&0)
                            );
                            out["hex"] = json!(hex::encode(&preview[..preview.len().min(256)]));
                            out["truncated"] = json!(preview.len() != data.len());
                        }
                        return Ok(out);
                    }
                    "pin" => {
                        n.pin(c["on"] == true).await?;
                    }
                    "rename" => n.rename(text).await?,
                    "move" => n.move_to(text).await?,
                    "trash" => n.delete().await?,
                    "untrash" => {
                        n.restore_from_trash().await?;
                    }
                    "versions" => {
                        let mut versions = Vec::new();
                        for v in n.versions().await? {
                            let size = match v.kind {
                                VersionKind::Content { size, .. } => Some(size),
                                _ => None,
                            };
                            versions.push(json!({"id":v.id,"seq":v.seq,"head":v.is_head,"parents":v.parents,"size":size,
                                "author":v.author,"device":v.device}));
                        }
                        return Ok(json!({"versions":versions}));
                    }
                    "resolve" | "restore" => {
                        let id = serde_json::from_value(c["version"].clone())?;
                        let created = if op == "restore" {
                            n.restore(id).await?
                        } else {
                            n.resolve(id).await?
                        };
                        return Ok(json!({"version":created}));
                    }
                    "meta" => {
                        let field = c["field"].as_str().unwrap_or("playground.color");
                        if c["remove"] == true {
                            n.meta().remove(field).await?
                        } else {
                            n.meta().set(field, MetaValue::Text(text.into())).await?
                        }
                    }
                    _ => return Err(format!("Unknown action {op}").into()),
                }
            }
        }
        Ok(json!({}))
    }
}
