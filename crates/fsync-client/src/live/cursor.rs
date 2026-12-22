//! Optional application formats for live text selections. The surrounding
//! presence protocol supplies the space, node, device, encryption and expiry.
use crate::{DeviceId, Error, NodeId, Space};
use serde::{Deserialize, Serialize};

const MARKDOWN: &[u8; 4] = b"FMD1";
const DOCUMENT: &[u8; 4] = b"FDC1";
const MAX_OFFSET: u32 = fsync_document::MAX_VISIBLE as u32;

/// Both endpoints use the channel's coordinates on the same revision.
/// Preserve direction so the caret follows the moving end of a selection.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// First 16 bytes of SHA-256 of the UTF-8 source or document text.
    pub revision: [u8; 16],
    /// Fixed endpoint, possibly after the focus.
    pub anchor: u32,
    /// Moving endpoint where the caret is drawn.
    pub focus: u32,
}

/// Read without transmitting, announce an open document (possibly without
/// an active selection), or withdraw an earlier announcement.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Update {
    /// Inspect the local presence cache without sending.
    Read,
    /// Announce or refresh presence on this channel.
    Show {
        /// No range means the user is viewing without a caret.
        selection: Option<Selection>,
    },
    /// Withdraw presence, for example when changing documents.
    Leave,
}

/// An unexpired remote device on the same channel. Display hints only.
#[derive(Debug, PartialEq, Eq)]
pub struct Participant {
    /// A four-byte caret from an earlier Drive client has no revision.
    pub legacy: Option<u32>,
    /// Device associated with the live frame.
    pub device: DeviceId,
    /// Current selection, if supplied in this channel's format.
    pub selection: Option<Selection>,
}

/// Live channel for one document. An incompatible format is ignored.
pub struct Channel {
    space: Space,
    node: NodeId,
    tag: &'static [u8; 4],
}

impl Channel {
    /// UTF-16 offsets in rendered text, revision over the Markdown source.
    pub fn markdown(space: &Space, node: NodeId) -> Self {
        Self {
            space: space.clone(),
            node,
            tag: MARKDOWN,
        }
    }

    /// Unicode scalar offsets in a Drive document, revision over plain text.
    pub fn document(space: &Space, node: NodeId) -> Self {
        Self {
            space: space.clone(),
            node,
            tag: DOCUMENT,
        }
    }

    /// A local snapshot, excluding the calling device and expired entries.
    pub fn read(&self) -> Result<Vec<Participant>, Error> {
        Ok(self
            .space
            .presence(self.node)?
            .into_iter()
            .filter_map(|p| decode_peer(self.tag, p.device, &p.data))
            .collect())
    }

    /// Apply a transient change then return the current snapshot. Read
    /// requests are local, including in response to another peer moving.
    pub async fn update(&self, update: Update) -> Result<Vec<Participant>, Error> {
        match update {
            Update::Show { selection } => {
                let bytes = encode(self.tag, selection)?;
                self.space.set_presence(self.node, Some(bytes)).await?;
            }
            Update::Leave => {
                self.space.set_presence(self.node, None).await?;
                return Ok(Vec::new());
            }
            Update::Read => {}
        }
        self.read()
    }
}

fn decode_peer(tag: &[u8; 4], device: DeviceId, data: &[u8]) -> Option<Participant> {
    if tag == DOCUMENT && data.len() == 4 {
        let cursor = u32::from_be_bytes(data.try_into().ok()?);
        return (cursor <= MAX_OFFSET).then_some(Participant {
            device,
            selection: None,
            legacy: Some(cursor),
        });
    }
    Some(Participant {
        device,
        selection: decode(tag, data)?,
        legacy: None,
    })
}

fn valid(s: &Selection) -> bool {
    s.anchor <= MAX_OFFSET && s.focus <= MAX_OFFSET
}

fn encode(tag: &[u8; 4], selection: Option<Selection>) -> Result<Vec<u8>, Error> {
    let mut data = tag.to_vec();
    if let Some(s) = selection {
        if !valid(&s) {
            return Err(Error::InvalidArgument("Invalid cursor position".into()));
        }
        data.push(1);
        data.extend(s.revision);
        data.extend(s.anchor.to_be_bytes());
        data.extend(s.focus.to_be_bytes());
    } else {
        data.push(0);
    }
    Ok(data)
}

fn decode(tag: &[u8; 4], data: &[u8]) -> Option<Option<Selection>> {
    let fields = data.strip_prefix(tag)?;
    if fields == [0] {
        return Some(None);
    }
    if fields.len() != 25 || fields[0] != 1 {
        return None;
    }
    let selection = Selection {
        revision: fields[1..17].try_into().ok()?,
        anchor: u32::from_be_bytes(fields[17..21].try_into().ok()?),
        focus: u32::from_be_bytes(fields[21..].try_into().ok()?),
    };
    valid(&selection).then_some(Some(selection))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_systems_and_legacy_carets_do_not_mix() {
        let device = DeviceId([1; 16]);
        let cursor = 123_u32.to_be_bytes();
        assert_eq!(
            decode_peer(DOCUMENT, device, &cursor).unwrap().legacy,
            Some(123)
        );
        assert!(decode_peer(MARKDOWN, device, &cursor).is_none());
        assert!(decode_peer(DOCUMENT, device, &u32::MAX.to_be_bytes()).is_none());
        let visible = encode(MARKDOWN, None).unwrap();
        assert!(decode_peer(DOCUMENT, device, &visible).is_none());
        let doc = encode(
            DOCUMENT,
            Some(Selection {
                revision: [5; 16],
                anchor: 5,
                focus: 7,
            }),
        )
        .unwrap();
        assert!(decode_peer(MARKDOWN, device, &doc).is_none());
        assert_eq!(
            decode_peer(DOCUMENT, device, &doc)
                .unwrap()
                .selection
                .unwrap()
                .focus,
            7
        );
    }

    #[test]
    fn directional_selections_are_distinct_from_viewing_and_leaving() {
        let s = Selection {
            revision: [7; 16],
            anchor: 513,
            focus: 0,
        };
        let bytes = encode(MARKDOWN, Some(s)).unwrap();
        assert_eq!(bytes.len(), 29);
        assert_eq!(&bytes[21..25], &[0, 0, 2, 1]);
        assert_eq!(decode(MARKDOWN, &bytes), Some(Some(s)));
        assert_eq!(
            decode(MARKDOWN, &encode(MARKDOWN, None).unwrap()),
            Some(None)
        );
        for i in 0..bytes.len() {
            assert_eq!(decode(MARKDOWN, &bytes[..i]), None);
        }
        assert_eq!(decode(MARKDOWN, b"FMD1\x00\x01"), None);
        assert_eq!(decode(MARKDOWN, &[0, 0, 0, 2]), None);
        let mut extra = bytes.clone();
        extra.push(0);
        assert_eq!(decode(MARKDOWN, &extra), None);
        let mut future = bytes.clone();
        future[3] = b'2';
        assert_eq!(decode(MARKDOWN, &future), None);
        let mut bad = bytes;
        bad[25] = 255;
        assert_eq!(decode(MARKDOWN, &bad), None);
        assert!(
            encode(
                MARKDOWN,
                Some(Selection {
                    anchor: u32::MAX,
                    ..s
                })
            )
            .is_err()
        );
    }
}
