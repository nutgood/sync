use fsync_client::{NodeInfo, NodeKind, views::ViewValue};

pub(super) fn project(node: &NodeInfo) -> Option<Vec<ViewValue>> {
    if node.kind != NodeKind::File {
        return None;
    }
    let media = node
        .media_type
        .as_deref()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let group = match media.split('/').next() {
        Some("image") => "image",
        Some("audio") => "audio",
        Some("video") => "video",
        Some("text") => "document",
        _ if matches!(
            media.as_str(),
            "application/pdf" | "application/json" | "application/msword" | "application/rtf"
        ) || media.starts_with("application/vnd.ms-")
            || media.starts_with("application/vnd.oasis.opendocument.")
            || media.starts_with("application/vnd.openxmlformats-officedocument.") =>
        {
            "document"
        }
        _ => "other",
    };
    Some(vec![group.into(), ViewValue::Text(node.name.clone())])
}
