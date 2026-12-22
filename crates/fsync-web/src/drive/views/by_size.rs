use fsync_client::{NodeInfo, NodeKind, views::ViewValue};

pub(super) fn project(node: &NodeInfo) -> Option<Vec<ViewValue>> {
    if node.kind != NodeKind::File {
        return None;
    }
    let bytes = node.size?;
    let group = match bytes {
        0..102_400 => "3",
        102_400..1_048_576 => "2",
        1_048_576..10_485_760 => "1",
        _ => "0",
    };
    // The key sorts largest files first, breaking ties with the name and ID.
    let size = i64::try_from(bytes).unwrap_or(i64::MAX);
    Some(vec![
        group.into(),
        ViewValue::Int(-size),
        ViewValue::Text(node.name.clone()),
    ])
}
