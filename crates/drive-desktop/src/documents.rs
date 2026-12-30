//! The offline mirror never treats a collaborative document as a blob.
//! Drive and Finder present it as a real .txt file, loaded on demand.
use crate::{Error, Result, cloud::Item, disk, message};
use fsync_client::{
    Node, NodeId, NodeInfo, NodeKind, VersionId,
    document::{Content, Frontier, MAX_TEXT_BYTES},
};
use std::{collections::BTreeSet, io::Read, path::Path};

pub fn is_document_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("txt"))
}

/// Keep old extensionless documents addressable without changing the names
/// stored in the tree. Never hide a real sibling with the same filename.
fn filename(id: NodeId, name: &str, mut reserve: impl FnMut(String) -> bool) -> String {
    let visible = if is_document_name(name) {
        name.to_owned()
    } else {
        format!("{name}.txt")
    };
    if disk::usable(&visible) && reserve(disk::fold(&visible)) {
        return visible;
    }
    let short: String = if disk::usable(name) {
        name.chars().take(44).collect()
    } else {
        "Document".into()
    };
    let mut index = 1;
    loop {
        let alias = format!("{short} ({}-{index}).txt", &id.to_hex()[..8]);
        if reserve(disk::fold(&alias)) {
            return alias;
        }
        index += 1;
    }
}

/// Call after pagination so synthetic names never become directory cursors.
/// Reserve ordinary files first, then documents already ending in .txt.
pub fn project_children(children: &mut [NodeInfo]) {
    if !children.iter().any(|i| i.kind == NodeKind::Document) {
        return;
    }
    let mut names: BTreeSet<_> = children
        .iter()
        .filter(|i| i.kind != NodeKind::Document)
        .map(|i| disk::fold(&i.name))
        .collect();
    let mut docs: Vec<_> = children
        .iter_mut()
        .filter(|i| i.kind == NodeKind::Document)
        .collect();
    docs.sort_by_key(|i| (!is_document_name(&i.name), i.id));
    for doc in docs {
        doc.name = filename(doc.id, &doc.name, |n| names.insert(n));
    }
}

/// A shared document's real type becomes known when we open its mount.
/// All other entries have already reserved their names during enumeration.
pub fn project_mounts(items: &mut [Item]) {
    let document_root = |i: &Item| i.share == Some(i.id) && i.document();
    let mut names: BTreeSet<_> = items
        .iter()
        .filter(|i| !document_root(i))
        .map(|i| (i.parent, disk::fold(disk::leaf(&i.path))))
        .collect();
    for item in items.iter_mut().filter(|i| document_root(i)) {
        let name = filename(item.id, disk::leaf(&item.path), |n| {
            names.insert((item.parent, n))
        });
        item.path = disk::child(disk::parent(&item.path), &name);
        item.available = item.version.is_some() && item.path.len() <= disk::MAX_PATH_BYTES;
    }
}

/// The file itself cannot become a document. Trying again never helps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TextFault {
    #[error("Save the document as plain text in UTF-8 or UTF-16.")]
    Encoding,
    #[error("This Drive document exceeds the file size limit.")]
    Size,
}

pub fn load(path: &Path, data: &Path) -> Result<String> {
    let (_, file, stamp) = disk::open_import(path, data)?;
    Ok(decode(file, stamp)?.0)
}

/// The mirror lists the reason next to the file and keeps syncing others.
pub fn read_text(file: std::fs::File, stamp: disk::Stamp) -> Result<(String, [u8; 32])> {
    decode(file, stamp).map_err(|error| match error {
        Error::Text(fault) => message(fault.to_string()),
        other => other,
    })
}

fn decode(file: std::fs::File, stamp: disk::Stamp) -> Result<(String, [u8; 32])> {
    if stamp.len > (2 * MAX_TEXT_BYTES + 2) as u64 {
        return Err(TextFault::Size.into());
    }
    let mut bytes = Vec::with_capacity(stamp.len as usize);
    (&file).take(stamp.len + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != stamp.len || disk::Stamp::read(&file.metadata()?) != stamp {
        return Err(Error::Changed);
    }
    Ok((plain_text(&bytes)?, blake3::hash(&bytes).into()))
}

fn plain_text(bytes: &[u8]) -> std::result::Result<String, TextFault> {
    let invalid = || TextFault::Encoding;
    let text = if bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff") {
        if !bytes.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let little = bytes[0] == 0xff;
        char::decode_utf16(bytes[2..].as_chunks::<2>().0.iter().map(|&units| {
            if little {
                u16::from_le_bytes(units)
            } else {
                u16::from_be_bytes(units)
            }
        }))
        .collect::<std::result::Result<String, _>>()
        .map_err(|_| invalid())?
    } else {
        std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map_err(|_| invalid())?
            .to_owned()
    };
    if text.contains('\0') {
        return Err(invalid());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(TextFault::Size);
    }
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// The current text with the version Finder lists for exactly that text.
pub async fn latest(node: &Node) -> Result<(VersionId, Content)> {
    let (revision, content) = node.document().await?.read_revision().await?;
    Ok((VersionId(revision), content))
}

pub async fn read(node: &Node, version: VersionId) -> Result<Content> {
    let (revision, content) = latest(node).await?;
    if revision != version {
        return Err(Error::Changed);
    }
    Ok(content)
}

pub async fn save(node: &Node, original: &Frontier, text: &str) -> Result<Frontier> {
    let document = node.document().await?;
    document
        .edit_text_at(original, text)
        .await
        .map_err(|error| match error {
            fsync_client::Error::VersionGone => Error::Changed,
            other => other.into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_editor_encodings_and_line_endings() {
        let input = "Résumé 📎\r\n";
        let expected = "Résumé 📎\n";
        assert_eq!(plain_text(input.as_bytes()).unwrap(), expected);
        for little in [true, false] {
            let bytes: Vec<_> = format!("\u{feff}{input}")
                .encode_utf16()
                .flat_map(|u| {
                    if little {
                        u.to_le_bytes()
                    } else {
                        u.to_be_bytes()
                    }
                })
                .collect();
            assert_eq!(plain_text(&bytes).unwrap(), expected);
        }
        assert_eq!(plain_text(b"\xef\xbb\xbfBody").unwrap(), "Body");
        assert_eq!(plain_text(b"").unwrap(), "");
        for invalid in [&b"\xf0"[..], b"\xff\xfe\xff", b"\0ABC"] {
            assert_eq!(plain_text(invalid), Err(TextFault::Encoding));
        }
        let long = vec![b'a'; MAX_TEXT_BYTES + 1];
        assert_eq!(plain_text(&long), Err(TextFault::Size));
    }
}
