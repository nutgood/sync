//! Short text edits for the native UI. A draft belongs to the exact
//! projected node and space that supplied it. Never infer an edit base from
//! the listing at save time, even after a move, refresh or concurrent edit.
use super::*;
use crate::documents;
use fsync_client::{PutOptions, PutSource, SpaceId, VersionId, document::Frontier};

// Bound memory and leave room for 6x JSON control character escaping.
const LIMIT: usize = 128 * 1024;
const INVALID: &str =
    "The text editor supports UTF-8 files up to 128 KB. Use Preview to open this file.";
const STALE: &str = "This file changed since you opened it. Save a copy of your text before reopening the current version.";

enum Base {
    Document(Frontier),
    File {
        version: VersionId,
        media_type: Option<String>,
        bom: bool,
        crlf: bool,
    },
}

pub(super) struct Draft {
    token: String,
    visible: NodeId,
    node: NodeId,
    space: SpaceId,
    base: Base,
}

fn decode(bytes: Vec<u8>) -> Result<(String, bool, bool)> {
    let mut text = String::from_utf8(bytes).map_err(|_| message(INVALID))?;
    if text.len() > LIMIT || text.contains('\0') {
        return Err(message(INVALID));
    }
    let bom = text.starts_with('\u{feff}');
    if bom {
        text.remove(0);
    }
    // Normalize only a uniform Windows file. Converting every newline on
    // save would also rewrite untouched lines of a mixed-ending file.
    let crlf = text.contains("\r\n")
        && text.as_bytes().iter().enumerate().all(|(i, b)| match b {
            b'\n' => i > 0 && text.as_bytes()[i - 1] == b'\r',
            b'\r' => text.as_bytes().get(i + 1) == Some(&b'\n'),
            _ => true,
        });
    if crlf {
        text = text.replace("\r\n", "\n");
    }
    Ok((text, bom, crlf))
}

impl Worker {
    fn editable(&self, node: NodeId) -> Result<(&Item, Target)> {
        if self.profile()?.paused {
            return Err(message("Resume sync before editing this file."));
        }
        let item = self
            .items
            .iter()
            .find(|item| {
                item.id == node
                    && item.available
                    && !item.conflict
                    && !item.read_only
                    && (item.file() || item.document())
            })
            .ok_or_else(|| message(STALE))?;
        Ok((item, self.target(node, true)?))
    }

    pub(super) async fn open_text(&mut self, node: NodeId, version: VersionId) -> Result<Value> {
        let (item, target) = self.editable(node)?;
        if item.version != Some(version) {
            return Err(message(STALE));
        }
        let file = cloud::node(&target.space, target.node).await?;
        let (text, base) = if item.document() {
            let content = documents::read(&file, version).await?;
            let text = content.text();
            if text.len() > LIMIT {
                return Err(message(INVALID));
            }
            (text, Base::Document(content.frontier))
        } else {
            let (info, mut stream) = file.read_snapshot().await?;
            if info.conflict || info.version != Some(version) {
                return Err(message(STALE));
            }
            if info.size.is_none_or(|len| len > LIMIT as u64) {
                return Err(message(INVALID));
            }
            let (text, bom, crlf) = decode(stream.read_to_end().await?)?;
            (
                text,
                Base::File {
                    version,
                    media_type: info.media_type,
                    bom,
                    crlf,
                },
            )
        };
        let token = hex::encode(crate::random::<24>()?);
        self.editor = Some(Draft {
            token: token.clone(),
            visible: node,
            node: target.node,
            space: target.space.id(),
            base,
        });
        Ok(json!({"token":token,"text":text}))
    }

    pub(super) async fn save_text(
        &mut self,
        node: NodeId,
        token: String,
        text: String,
    ) -> Result<()> {
        if text.len() > LIMIT || text.contains('\0') {
            return Err(message(INVALID));
        }
        let (item, target) = self.editable(node)?;
        let Some(draft) = self.editor.as_ref().filter(|d| {
            d.token == token
                && d.visible == node
                && d.space == target.space.id()
                && d.node == target.node
        }) else {
            return Err(message(STALE));
        };
        let file = cloud::node(&target.space, target.node).await?;
        let path = item.path.clone();
        let size = text.len() as u64;
        match &draft.base {
            Base::Document(frontier) if item.document() => {
                documents::save(&file, frontier, &text).await?;
            }
            Base::File {
                version,
                media_type,
                bom,
                crlf,
            } if item.file() && item.version == Some(*version) => {
                let mut copy = if *crlf {
                    text.replace("\r\n", "\n").replace('\n', "\r\n")
                } else {
                    text
                };
                if *bom {
                    copy.insert(0, '\u{feff}');
                }
                if copy.len() > LIMIT {
                    return Err(message(INVALID));
                }
                let options = PutOptions {
                    media_type: media_type.clone(),
                    ..Default::default()
                };
                file.write_if_current(*version, PutSource::Bytes(copy.into_bytes()), options)
                    .await
                    .map_err(|e| {
                        if matches!(e, fsync_client::Error::VersionGone) {
                            message(STALE)
                        } else {
                            Error::Sync(e)
                        }
                    })?;
            }
            _ => return Err(message(STALE)),
        }
        self.editor = None;
        self.completed("upload", &path, size, "Text editor", Some(node));
        self.schedule(Duration::ZERO);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_bounded_text_and_remembers_windows_line_endings() {
        assert_eq!(
            decode(b"\xef\xbb\xbfA\r\nB".to_vec()).unwrap(),
            ("A\nB".into(), true, true)
        );
        assert_eq!(
            decode("🌳\n".as_bytes().to_vec()).unwrap(),
            ("🌳\n".into(), false, false)
        );
        for mixed in ["a\r\nb\n", "\na\r\n", "a\rb\r\n", "a\r\nb\r"] {
            assert_eq!(
                decode(mixed.as_bytes().to_vec()).unwrap(),
                (mixed.into(), false, false)
            );
        }
        assert!(decode(vec![255]).is_err());
        assert!(decode(vec![0]).is_err());
        assert!(decode(vec![b'a'; LIMIT + 1]).is_err());
    }
}
