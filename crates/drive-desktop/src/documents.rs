//! The offline mirror never treats a collaborative document as a blob.
//! Drive and Finder present it as a real .txt file, loaded on demand.
use crate::{Error, Result, cloud::Item, disk, message};
use fsync_client::{
    Node, VersionId,
    document::{Content, Frontier, MAX_TEXT_BYTES},
};
use std::{collections::BTreeSet, io::Read, path::Path};

pub fn is_document_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("txt"))
}

/// Keep old extensionless documents addressable without changing the names
/// stored in the tree. Never hide a real sibling with the same filename.
pub fn project(items: &mut [Item]) {
    if !items.iter().any(Item::document) {
        return;
    }
    let mut names = items
        .iter()
        .filter(|i| !i.document())
        .map(|i| (i.parent, disk::fold(disk::leaf(&i.path))))
        .collect::<BTreeSet<_>>();
    for item in items.iter_mut().filter(|i| i.document()) {
        let name = disk::leaf(&item.path);
        let mut visible = if is_document_name(name) {
            name.to_owned()
        } else {
            format!("{name}.txt")
        };
        if !disk::usable(&visible) || !names.insert((item.parent, disk::fold(&visible))) {
            let short: String = if disk::usable(name) {
                name.chars().take(44).collect()
            } else {
                "Document".into()
            };
            for index in 1.. {
                visible = format!("{short} ({}-{index}).txt", &item.id.to_hex()[..8]);
                if names.insert((item.parent, disk::fold(&visible))) {
                    break;
                }
            }
        }
        item.path = disk::child(disk::parent(&item.path), &visible);
        item.available = item.version.is_some();
        item.local = false;
        item.linked = false;
        item.selected = false;
    }
}

pub fn load(path: &Path, data: &Path) -> Result<String> {
    let (_, file, stamp) = disk::open_import(path, data)?;
    if stamp.len > (2 * MAX_TEXT_BYTES + 2) as u64 {
        return Err(message("This Drive document exceeds the file size limit."));
    }
    let mut bytes = Vec::with_capacity(stamp.len as usize);
    file.take(stamp.len + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != stamp.len {
        return Err(Error::Changed);
    }
    plain_text(&bytes)
}

fn plain_text(bytes: &[u8]) -> Result<String> {
    let invalid = || message("Save the document as plain text in UTF-8 or UTF-16.");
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
    if text.contains('\0') || text.len() > MAX_TEXT_BYTES {
        return Err(invalid());
    }
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

pub async fn read(node: &Node, version: VersionId) -> Result<Content> {
    let (revision, content) = node.document().await?.read_revision().await?;
    if VersionId(revision) != version {
        return Err(Error::Changed);
    }
    Ok(content)
}

pub async fn save(node: &Node, original: &Frontier, text: &str) -> Result<()> {
    let document = node.document().await?;
    document
        .edit_text_at(original, text)
        .await
        .map_err(|error| match error {
            fsync_client::Error::VersionGone => Error::Changed,
            other => other.into(),
        })?;
    Ok(())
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
            assert!(plain_text(invalid).is_err());
        }
    }
}
