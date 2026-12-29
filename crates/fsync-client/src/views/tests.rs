//! Spec 9.1/9.2 ordering and definition checks, independent of the storage host.
use super::*;
use crate::{MetaValue, NodeId};
use ViewValue as V;
use definition::encode_key;
use fsync_tree::NodeRecord;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn tuple_order_and_prefixes_survive_arbitrary_bytes() {
    let mut parts = vec![
        V::Missing,
        V::Bool(false),
        V::Bool(true),
        V::Int(i64::MIN),
        V::Int(-2),
        V::Int(-1),
        V::Int(0),
        V::Int(1),
        V::Int(i64::MAX),
        "".into(),
        "\0".into(),
        "\0a".into(),
        "Artist".into(),
        "Artist\0".into(),
        "Artist\0X".into(),
        "ArtistA".into(),
        "x".into(),
        "Å".into(),
        "音楽".into(),
        V::Bytes(vec![]),
        V::Bytes(vec![0]),
        V::Bytes(vec![0, 0]),
        V::Bytes(vec![1]),
        V::Bytes(vec![255]),
        V::Bytes(vec![255, 0]),
    ];
    parts.sort();
    let mut previous = Vec::new();
    for a in &parts {
        let start = encode_key(std::slice::from_ref(a)).unwrap();
        let end = crate::store::prefix_end(&start).unwrap();
        for b in &parts {
            let mut key = encode_key(&[a.clone(), b.clone()]).unwrap();
            key.extend_from_slice(&[255; 16]);
            assert!(key > previous && key >= start && key < end);
            previous = key;
        }
    }
}

fn file() -> NodeRecord {
    NodeRecord {
        name: Some("Mix.FLAC".into()),
        parent: Some(ROOT),
        kind: kind::FILE,
        meta: [("artist".into(), MetaValue::Text("Atlas".into()).to_bytes())].into(),
        ..Default::default()
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn projection_filter_code_hash_and_codec() {
    let fields = vec![
        ViewField::Meta("artist".into()),
        ViewField::Extension,
        ViewField::Size,
    ];
    let all = ViewDef::new("byArtist", 1, fields.clone());
    let files = ViewDef::filtered(
        "byArtist",
        2,
        fields.clone(),
        vec![(ViewField::Kind, "file".into())],
    );
    assert_eq!(
        all.code_hash(),
        ViewDef::new("another", 56, fields).code_hash()
    );
    assert_ne!(all.code_hash(), files.code_hash());
    // v1 CBOR source: [1, ["artist", 1, 5], [[2, "file"]]].
    let source = b"\x83\x01\x83\x66artist\x01\x05\x81\x82\x02\x64file";
    assert_eq!(files.code_hash(), fsync_crypto::ids::view_code_hash(source));
    let id = NodeId([5; 16]);
    let row = files.row(id, file()).unwrap().unwrap();
    assert_eq!(row.key, vec!["Atlas".into(), "flac".into(), V::Missing]);
    let mut encoded = b"\x04Atlas\0\0\x04flac\0\0\x01".to_vec();
    encoded.extend_from_slice(&id.0);
    assert_eq!(row.entry_key().unwrap(), encoded);
    assert_eq!(decode_row(&row.to_cbor()).unwrap(), row);
    let mut damaged = row.to_cbor();
    damaged.push(0);
    assert!(decode_row(&damaged).is_err());
    let mut folder = file();
    folder.kind = kind::FOLDER;
    assert!(files.row(id, folder).unwrap().is_none());
    assert!(all.row(ROOT, NodeRecord::root()).unwrap().is_none());
    let mut gone = file();
    gone.deleted = true;
    assert!(all.row(id, gone).unwrap().is_none());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn scoped_keys_are_bounded_and_distinct_even_when_fields_tie() {
    let view = ViewDef::new("byName", 1, vec![ViewField::Name]);
    let a = view.row(NodeId([1; 16]), file()).unwrap().unwrap();
    let b = view.row(NodeId([2; 16]), file()).unwrap().unwrap();
    assert!(a.entry_key().unwrap() < b.entry_key().unwrap());
    assert!(encode_key(&[V::Bytes(vec![0; MAX_KEY])]).is_err());
    assert!(
        ViewQuery::prefix(vec![V::Missing, V::Missing])
            .bounds(1)
            .is_err()
    );
    assert!(
        ViewQuery {
            after: Some(vec![4; 16]),
            ..ViewQuery::prefix(vec![V::Int(19)])
        }
        .bounds(1)
        .is_err()
    );
    assert!(
        ViewQuery {
            limit: 0,
            ..ViewQuery::default()
        }
        .bounds(1)
        .is_err()
    );
    assert!(
        ViewQuery {
            limit: 1025,
            ..ViewQuery::default()
        }
        .bounds(1)
        .is_err()
    );
    assert!(
        ViewDef::new("", 1, vec![ViewField::Name])
            .validate()
            .is_err()
    );
    assert!(ViewDef::new("empty", 1, vec![]).validate().is_err());
    assert!(
        ViewDef::custom("odd", 1, 1, b"program", |_| Some(vec![]))
            .row(NodeId([1; 16]), file())
            .is_err()
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn bounded_subscription_coalesces_and_reclaims_dropped_receivers() {
    let r = Registry::default();
    let (tx, mut rx) = mpsc::channel(1);
    r.listeners.borrow_mut().push(tx);
    for _ in 0..10_000 {
        r.invalidate();
    }
    let mut count = 0;
    while rx.try_recv().is_ok() {
        count += 1;
    }
    assert!((1..=2).contains(&count));
    drop(rx);
    r.invalidate();
    assert!(r.listeners.borrow().is_empty());
}

fn subscribed() -> (crate::Sync, Space, ViewSubscription) {
    use crate::objects::tests::setup;
    let (_srv, sync, space) = setup("views@example.org");
    let view = space
        .define_view(ViewDef::new("byName", 1, vec![ViewField::Name]))
        .unwrap();
    let mut updates = view
        .subscribe(ViewQuery {
            read: ViewRead::Local,
            ..ViewQuery::default()
        })
        .unwrap();
    assert_eq!(due(&mut updates).unwrap().unwrap().total, 0);
    (sync, space, updates)
}

/// Poll without hanging the test when a subscription waits for a change.
fn due(updates: &mut ViewSubscription) -> Option<Result<ViewPage, Error>> {
    use futures::future::{Either, select};
    pollster::block_on(async {
        let next = std::pin::pin!(updates.next());
        let idle = std::pin::pin!(async {
            for _ in 0..1000 {
                crate::testing::yield_now().await;
            }
        });
        match select(next, idle).await {
            Either::Left((page, _)) => Some(page),
            Either::Right(_) => None,
        }
    })
}

#[test]
fn cancelled_subscription_call_does_not_lose_its_update() {
    let (_sync, space, mut updates) = subscribed();
    assert!(due(&mut updates).is_none());
    pollster::block_on(space.mkdir("/new")).unwrap();
    {
        // Time out while the query waits for the space, after the signal
        // has already been taken from the channel.
        let cell = space.cell().unwrap();
        crate::tree::invalidate(&cell);
        let _busy = pollster::block_on(cell.state.lock());
        assert!(due(&mut updates).is_none());
    }
    assert_eq!(due(&mut updates).unwrap().unwrap().total, 1);
    // One delivery per change. A finished call leaves nothing due.
    assert!(due(&mut updates).is_none());
}

#[test]
fn failed_subscription_query_is_retried_without_another_change() {
    let (_sync, space, mut updates) = subscribed();
    pollster::block_on(space.mkdir("/new")).unwrap();
    let cell = space.cell().unwrap();
    cell.rec.borrow_mut().fault = Some(fsync_proto::codec::Bytes(vec![]));
    assert!(due(&mut updates).unwrap().is_err());
    cell.rec.borrow_mut().fault = None;
    assert_eq!(due(&mut updates).unwrap().unwrap().total, 1);
    assert!(due(&mut updates).is_none());
}
