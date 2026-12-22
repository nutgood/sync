//! Small applications of the lower-level APIs. Only the worker sees the raw
//! log, envelopes and blob descriptors. The UI receives sanitized projections.
use fsync_client::{DeviceId, Error, ManifestId, PutSource, SpaceId, streams::Entry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use wasm_bindgen::JsValue;

use super::Drive;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pixel {
    x: u8,
    y: u8,
    color: String,
}
impl Pixel {
    fn valid(&self) -> bool {
        self.x < 12
            && self.y < 8
            && self.color.len() == 7
            && self.color.starts_with('#')
            && self.color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
    }
}

struct Canvas {
    pixels: Vec<String>,
    authors: BTreeSet<DeviceId>,
    pending: usize,
    changes: usize,
}

impl Default for Canvas {
    fn default() -> Self {
        Self {
            pixels: vec!["#ffffff".to_owned(); 12 * 8],
            authors: BTreeSet::new(),
            pending: 0,
            changes: 0,
        }
    }
}

fn valid(edits: &[Pixel]) -> bool {
    (1..=96).contains(&edits.len()) && edits.iter().all(Pixel::valid)
}

/// Log-ordered registers, one per pixel. A stroke never replaces the entire image.
fn paint(canvas: &mut Canvas, event: &Entry) -> Result<(), Error> {
    if event.through != 0 || event.data.len() > 8192 {
        return Ok(());
    }
    let Ok(edits) = serde_json::from_slice::<Vec<Pixel>>(&event.data) else {
        return Ok(());
    };
    if !valid(&edits) {
        return Ok(());
    }
    for edit in edits {
        let i = usize::from(edit.y) * 12 + usize::from(edit.x);
        canvas.pixels[i] = edit.color;
    }
    canvas.pending += usize::from(event.pending);
    canvas.changes += 1;
    canvas.authors.insert(event.device);
    Ok(())
}

impl Drive {
    pub(super) async fn mosaic(
        &self,
        space: SpaceId,
        edits: Option<Vec<Pixel>>,
    ) -> Result<Value, Error> {
        let board = self
            .space(space)
            .await?
            .register_type("org.fsync.drive.mosaic", 1, paint)?;
        if let Some(pixels) = edits {
            if !valid(&pixels) {
                return Err(Error::InvalidArgument("Invalid mosaic changes".into()));
            }
            let data = serde_json::to_vec(&pixels)
                .map_err(|_| Error::InvalidArgument("Invalid stroke".into()))?;
            board.append(&data).await?;
        }
        let c = board.state().await?;
        Ok(json!({"pixels":c.pixels,"authors":c.authors,"changes":c.changes,"pending":c.pending}))
    }

    pub(super) async fn log_page(&self, space: SpaceId, after: u64) -> Result<Value, Error> {
        let log = self.space(space).await?.log();
        let page = log.read(after, 16).await?;
        let entries: Vec<_> = page
            .entries
            .iter()
            .map(|r| {
                let kinds: Vec<_> = r
                    .batch
                    .ops
                    .iter()
                    .map(|o| format!("{:?}", o.kind()).to_lowercase())
                    .collect();
                json!({"seq":r.seq,"head":r.head,"bytes":r.bytes.len(),"account":r.batch.account_id,
            "device":r.batch.device_id,"deviceSeq":r.batch.device_seq,"kinds":kinds})
            })
            .collect();
        Ok(json!({"base":page.base,"through":page.through,"next":page.next,"entries":entries}))
    }

    pub(super) async fn put_blob(
        &self,
        space: SpaceId,
        name: String,
        media: String,
        transfer: JsValue,
    ) -> Result<Value, Error> {
        let mime = if media.is_empty() {
            "application/octet-stream"
        } else {
            &media
        };
        let source = PutSource::Reader(Box::new(crate::host::Upload(transfer, 0)));
        let blob = self
            .space(space)
            .await?
            .blobs()
            .put(&name, source, mime)
            .await?;
        Ok(json!(blob.id()))
    }

    pub(super) async fn get_blob(
        &self,
        space: SpaceId,
        id: ManifestId,
        sink: &JsValue,
    ) -> Result<(), Error> {
        let mut reader = self.space(space).await?.blobs().get_by_id(id, None).await?;
        while let Some(next) = reader.next().await {
            crate::host::receive(sink, &next?).await?;
        }
        Ok(())
    }

    pub(super) async fn blob_list(&self, space: SpaceId) -> Result<Value, Error> {
        let blobs = self.space(space).await?.blobs().list().await?;
        Ok(Value::Array(
            blobs
                .iter()
                .rev()
                .map(|r| {
                    json!({
                        "name":r.name(),"id":r.id(),"bytes":r.size(),"media":r.media_type()
                    })
                })
                .collect(),
        ))
    }
}
