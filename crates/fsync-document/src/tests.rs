use super::*;

const A: DeviceId = DeviceId([17; 16]);
const B: DeviceId = DeviceId([33; 16]);
fn peer(id: u64) -> Option<Peer> {
    Some(Peer { id, next: 0 })
}
fn insert(at: usize, s: &str) -> Edit {
    Edit::Splice {
        at,
        delete: 0,
        insert: s.into(),
    }
}
fn make() -> Change {
    Replica::default()
        .edit(
            A,
            peer(9),
            None,
            &[
                insert(0, "Lake 🛶"),
                Edit::Format {
                    start: 0,
                    end: 4,
                    style: Style::Bold,
                    enabled: true,
                },
                Edit::Field {
                    key: "trip".into(),
                    value: Some("Alps".into()),
                },
                Edit::InsertItem {
                    at: 0,
                    value: "Pier".into(),
                },
            ],
        )
        .unwrap()
        .unwrap()
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn versions_styles_and_checked_snapshots() {
    let a = make();
    let initial = a.replica.content();
    assert_eq!(initial.text(), "Lake 🛶");
    assert_eq!(initial.runs[0].styles, [Style::Bold]);
    assert_eq!(initial.fields["trip"], "Alps");
    assert_eq!(initial.items, ["Pier"]);
    let bytes = a.replica.snapshot();
    let b = Replica::restore(&bytes, a.replica.state_hash()).unwrap();
    assert_eq!(b.content(), initial);
    assert!(Replica::restore(&bytes, [1; 32]).is_err());
    let mut wrong_owner = bytes;
    let index = wrong_owner.windows(16).position(|x| x == A.0).unwrap();
    wrong_owner[index] ^= 1;
    assert!(Replica::restore(&wrong_owner, a.replica.state_hash()).is_err());
    let next = b
        .edit(
            A,
            Some(a.peer),
            None,
            &[
                insert(6, "!"),
                Edit::Format {
                    start: 0,
                    end: 4,
                    style: Style::Bold,
                    enabled: false,
                },
                Edit::Field {
                    key: "trip".into(),
                    value: None,
                },
                Edit::DeleteItem { at: 0 },
            ],
        )
        .unwrap()
        .unwrap();
    assert_eq!(next.peer.id, 9);
    assert_eq!(next.replica.content().text(), "Lake 🛶!");
    assert!(next.replica.content().runs[0].styles.is_empty());
    assert_eq!(next.replica.version(&initial.frontier).unwrap(), *initial);
    let copy = Replica::default()
        .edit(B, peer(23), None, &initial.copy_edits())
        .unwrap()
        .unwrap();
    assert_eq!(copy.replica.content().runs, initial.runs);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn history_restart_retains_only_current_values_and_rejects_old_frontiers() {
    let original = make();
    let redacted = original
        .replica
        .edit(
            B,
            peer(10),
            None,
            &[
                Edit::Splice {
                    at: 0,
                    delete: 4,
                    insert: "Path".into(),
                },
                Edit::Field {
                    key: "trip".into(),
                    value: Some("Europe".into()),
                },
                Edit::DeleteItem { at: 0 },
                Edit::InsertItem {
                    at: 0,
                    value: "Lunch".into(),
                },
                Edit::Format {
                    start: 0,
                    end: 4,
                    style: Style::Italic,
                    enabled: true,
                },
            ],
        )
        .unwrap()
        .unwrap()
        .replica;
    let (next, updates) = redacted.fresh_copy(A, Some(9)).unwrap();
    // Even a peer-seed collision cannot resurrect an earlier frontier.
    assert_eq!(
        next.content().frontier.keys().copied().collect::<Vec<_>>(),
        [11]
    );
    assert!(next.version(&original.replica.content().frontier).is_err());
    assert!(next.version(&redacted.content().frontier).is_err());
    assert_eq!(
        next.state_hash(),
        redacted.fresh_copy(A, Some(9)).unwrap().0.state_hash()
    );
    let rebuilt = updates.iter().fold(Replica::default(), |copy, update| {
        copy.apply(A, update).unwrap()
    });
    assert_eq!(rebuilt.content(), next.content());
    let restored = Replica::restore(&next.snapshot(), next.state_hash()).unwrap();
    for n in 1..=restored.content().frontier[&11] {
        if let Ok(content) = restored.version(&[(11, n)].into()) {
            assert!(!content.text().contains("Lake"));
            assert!(content.items.iter().all(|v| v != "Pier"));
            assert!(content.fields.values().all(|v| v != "Alps"));
        }
    }
    let (empty, changes) = Replica::default().fresh_copy(B, Some(u64::MAX)).unwrap();
    assert_eq!(empty.content(), &Content::default());
    assert!(changes.is_empty());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn concurrent_edit_converges_and_stale_editor_keeps_remote_text() {
    let start = make();
    let base = &start.replica;
    let a = base
        .edit(A, Some(start.peer), None, &[insert(6, " Alice")])
        .unwrap()
        .unwrap();
    let b = base
        .edit(B, peer(12), None, &[insert(6, " Bob")])
        .unwrap()
        .unwrap();
    let ab = a.replica.apply(B, &b.update).unwrap();
    let ba = b.replica.apply(A, &a.update).unwrap();
    assert_eq!(ab.content(), ba.content());
    assert_eq!(ab.state_hash(), ba.state_hash());
    let merged = a
        .replica
        .edit(
            B,
            peer(12),
            Some(&base.content().frontier),
            &[insert(6, " Bob")],
        )
        .unwrap()
        .unwrap();
    assert_eq!(merged.replica.state_hash(), ab.state_hash());
    assert!(merged.replica.content().text().contains(" Alice"));
    assert!(merged.replica.content().text().contains(" Bob"));
    let stale = merged
        .replica
        .edit(A, Some(start.peer), None, &[insert(0, "New ")])
        .unwrap()
        .unwrap();
    assert_ne!(stale.peer.id, start.peer.id);
    assert_eq!(
        Replica::restore(&ab.snapshot(), ab.state_hash())
            .unwrap()
            .content(),
        ab.content()
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn peer_counters_budgets_and_malformed_updates() {
    let start = make();
    let next = start
        .replica
        .edit(A, Some(start.peer), None, &[insert(0, "B")])
        .unwrap()
        .unwrap();
    assert!(matches!(
        start.replica.apply(B, &next.update),
        Err(Error::Peer)
    ));
    assert!(matches!(
        start.replica.apply(A, &start.update),
        Err(Error::History)
    ));
    assert!(matches!(
        Replica::default().apply(A, &next.update),
        Err(Error::History)
    ));
    assert!(start.replica.apply(A, &vec![42; MAX_UPDATE + 1]).is_err());
    for end in 0..start.update.len() {
        assert!(Replica::default().apply(A, &start.update[..end]).is_err())
    }
    let foreign = fresh().unwrap();
    foreign.get_text("other").insert(0, "ignore").unwrap();
    assert!(
        Replica::default()
            .apply(B, &foreign.export(ExportMode::all_updates()).unwrap())
            .is_err()
    );
    assert!(
        Replica::default()
            .apply(B, &foreign.export(ExportMode::snapshot()).unwrap())
            .is_err()
    );
    let combined = fresh().unwrap();
    combined.import(&start.update).unwrap();
    combined.set_peer_id(7).unwrap();
    combined.get_text("text").insert(0, "mixed").unwrap();
    assert!(
        Replica::default()
            .apply(A, &combined.export(ExportMode::all_updates()).unwrap())
            .is_err()
    );
    assert_eq!(start.replica.content().text(), "Lake 🛶");
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn join_independent_preserves_both_peer_histories() {
    let first = Replica::default()
        .edit(A, peer(7), None, &[insert(0, "left")])
        .unwrap()
        .unwrap();
    let next = first
        .replica
        .edit(A, Some(first.peer), None, &[insert(0, "!")])
        .unwrap()
        .unwrap();
    let right = Replica::default()
        .edit(B, peer(19), None, &[insert(0, "right")])
        .unwrap()
        .unwrap();
    let joined = first.replica.join_independent(&right.replica).unwrap();
    assert_eq!(
        joined.state_hash(),
        right
            .replica
            .join_independent(&first.replica)
            .unwrap()
            .state_hash()
    );
    let updated = joined.apply(A, &next.update).unwrap();
    assert_eq!(
        updated.state_hash(),
        next.replica
            .join_independent(&right.replica)
            .unwrap()
            .state_hash()
    );
    let text = updated.content().text();
    assert!(text.contains("!left") && text.contains("right"));
    assert!(matches!(
        joined.join_independent(&right.replica),
        Err(Error::Peer)
    ));
    assert!(Replica::restore(&updated.snapshot(), updated.state_hash()).is_ok());
}
