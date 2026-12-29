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

/// A history whose cost in memory is far higher than its encoded size. Each
/// step stays below the update limit and leaves the visible list empty.
struct Heavy {
    doc: LoroDoc,
}
impl Heavy {
    fn new() -> Self {
        let doc = LoroDoc::new();
        doc.set_record_timestamp(false);
        doc.set_peer_id(9).unwrap();
        Self { doc }
    }
    fn next(&self, bytes: usize) -> Vec<u8> {
        let before = self.doc.oplog_vv();
        let empty = LoroValue::List(vec![].into());
        let list = self.doc.get_list("items");
        list.insert(0, LoroValue::List(vec![empty; bytes / 2].into()))
            .unwrap();
        list.delete(0, 1).unwrap();
        self.doc.commit();
        self.doc.export(ExportMode::updates(&before)).unwrap()
    }
}

// The expected values are literals so that native and WebAssembly runs of this
// test prove agreement with each other, not only with themselves.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn every_platform_accepts_the_same_history_up_to_the_encoded_limit() {
    let heavy = Heavy::new();
    let mut replica = Replica::default();
    let mut sizes = vec![];
    for _ in 0..7 {
        replica = replica.apply(A, &heavy.next(510_000)).unwrap();
        sizes.push(replica.snapshot().len());
    }
    assert_eq!(
        sizes,
        [
            510_132, 1_020_142, 1_530_152, 2_040_160, 2_550_170, 3_060_178, 3_570_186
        ]
    );
    assert_eq!(
        hex(&replica.state_hash()),
        "fb06d52f7e9243f148f6256de0fa4898a81d606beb9b94a31fd2dfda556993ca"
    );
    // The state remains usable for reads, edits and a cold start.
    let restored = Replica::restore(&replica.snapshot(), replica.state_hash()).unwrap();
    assert_eq!(restored.content(), replica.content());
    let edited = restored
        .edit(B, peer(12), None, &[insert(0, "still here")])
        .unwrap()
        .unwrap();
    assert_eq!(edited.replica.content().text(), "still here");
    // Only the encoded size ends the history, at the same step everywhere.
    assert!(matches!(
        replica.apply(A, &heavy.next(510_000)),
        Err(Error::Limit)
    ));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Budget;
impl Budget {
    fn limit(bytes: usize) -> Self {
        TEST_BUDGET.set(bytes);
        Self
    }
}
impl Drop for Budget {
    fn drop(&mut self) {
        TEST_BUDGET.set(MEMORY_BUDGET);
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn exhausted_memory_is_a_local_failure_and_never_a_verdict() {
    let start = make();
    let saved = start.replica.snapshot();
    let next = start
        .replica
        .edit(A, Some(start.peer), None, &[insert(0, "B")])
        .unwrap()
        .unwrap();
    {
        let _small = Budget::limit(64);
        for error in [
            start.replica.apply(A, &next.update).err(),
            Replica::default().apply(A, &start.update).err(),
            Replica::restore(&saved, start.replica.state_hash()).err(),
            start
                .replica
                .edit(A, Some(start.peer), None, &[insert(0, "B")])
                .err(),
            next.replica
                .version(&start.replica.content().frontier)
                .err(),
            next.replica
                .version_hash(&start.replica.content().frontier)
                .err(),
        ] {
            assert_eq!(error, Some(Error::Memory));
        }
        // Checks that do not depend on the device keep their own reason.
        assert_eq!(
            start.replica.apply(B, &next.update).err(),
            Some(Error::Peer)
        );
        assert_eq!(
            start.replica.apply(A, &start.update).err(),
            Some(Error::History)
        );
    }
    assert!(Error::Memory.is_local() && Error::Rng.is_local());
    assert!(!Error::Limit.is_local() && !Error::Invalid.is_local());
    // The same bytes are valid as soon as there is room.
    assert_eq!(
        start.replica.apply(A, &next.update).unwrap().state_hash(),
        next.replica.state_hash()
    );
}
