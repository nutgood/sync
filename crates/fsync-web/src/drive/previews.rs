//! Derived content never becomes a visible file, an inline journal payload
//! or a public attachment. Readers who lack the earlier sharing period can
//! derive it again from the current original.
use super::Drive;
use fsync_client::{AccountStatus, ByteSource, Error, NodeId, SpaceId, VersionId, VersionKind};
use serde::Deserialize;
use serde_json::{Value, json};
use wasm_bindgen::JsValue;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Part {
    Cover,
    Pdf,
}

impl Drive {
    pub(super) async fn preview(
        &self,
        space: SpaceId,
        node: NodeId,
        version: VersionId,
        part: Part,
        publish: bool,
        transfer: JsValue,
    ) -> Result<Value, Error> {
        let (slot, name, limit) = match part {
            Part::Cover => (0, "cover", 192 * 1024),
            Part::Pdf => (1, "pdf", 32 * 1024 * 1024),
        };
        let miss = Ok(json!(false));
        let space = self.space(space).await?;
        let reader = space.derivative_stream(node, slot)?.reader().await?;
        // A different writer must not supply a preview for somebody else's
        // version. If a checkpoint lacks attribution, use the original.
        let Some(head) = space
            .node_by_id(node)
            .await?
            .ok_or(Error::NotFound)?
            .conflicts()
            .await?
            .into_iter()
            .next()
        else {
            return miss;
        };
        if head.id != version
            || head.author.is_zero()
            || !matches!(head.kind, VersionKind::Content { .. })
        {
            return miss;
        }
        if publish {
            let AccountStatus::Ready { account_id, .. } = self.device()?.account_status() else {
                return Err(Error::NoAccount);
            };
            if head.author != account_id {
                return miss;
            }
            let mut data = version.0.to_vec();
            let mut source = crate::host::Upload(transfer, 0);
            let mut buf = vec![0; 128 * 1024];
            loop {
                let n = source.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                if data.len() + n > version.0.len() + limit {
                    return Err(Error::TxTooLarge);
                }
                data.extend_from_slice(&buf[..n]);
            }
            if data.len() == version.0.len() {
                return miss;
            }
            reader
                .replace_derivative(node, version, slot, &data)
                .await?;
        } else {
            let max = version.0.len() + limit;
            let matches = |entry: &fsync_client::streams::Entry| {
                entry.account == head.author
                    && entry.data.len() > version.0.len()
                    && entry.data.starts_with(&version.0)
            };
            let entry = match reader.latest(max).await?.filter(matches) {
                Some(entry) => entry,
                None => {
                    // Older installations used ordinary encrypted event logs.
                    // These are read-only fallbacks, with the same signer,
                    // byte, current-version and sharing-period checks.
                    let previous = space.stream(&format!("drive.preview.{name}.{node}"), 1)?;
                    let legacy = previous.reader().await?;
                    match legacy.latest(max).await {
                        Ok(Some(entry)) if matches(&entry) => entry,
                        Ok(_) | Err(Error::VersionGone | Error::NotFound | Error::TxTooLarge) => {
                            return miss;
                        }
                        Err(e) => return Err(e),
                    }
                }
            };
            for chunk in entry.data[version.0.len()..].chunks(256 * 1024) {
                crate::host::receive(&transfer, chunk).await?;
            }
        }
        Ok(json!(true))
    }
}
