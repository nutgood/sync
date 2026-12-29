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
    fn cost(units: u64) -> Self {
        TEST_COST.set(units);
        Self
    }
}
impl Drop for Budget {
    fn drop(&mut self) {
        TEST_BUDGET.set(MEMORY_BUDGET);
        TEST_COST.set(MAX_COST);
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

fn cost_of(update: &[u8]) -> u64 {
    cost::measure(update, u64::MAX).unwrap()
}

/// Many operations that share one run in every column of the encoding.
fn deletions(count: usize) -> Vec<u8> {
    let doc = LoroDoc::new();
    doc.set_record_timestamp(false);
    doc.set_peer_id(9).unwrap();
    let text = doc.get_text("text");
    text.insert(0, &"x".repeat(2 * count)).unwrap();
    for at in 0..count {
        text.delete(at, 1).unwrap();
    }
    doc.commit();
    doc.export(ExportMode::all_updates()).unwrap()
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn costly_updates_are_rejected_before_the_engine_loads_them() {
    let start = make();
    let update = deletions(500);
    assert!(update.len() < 1500 && cost_of(&update) > 20_000);
    let next = {
        let _small = Budget::cost(20_000);
        // Not even a device without memory for the engine reports a local error.
        TEST_BUDGET.set(64);
        let error = start.replica.apply(A, &update).err().unwrap();
        assert_eq!(error, Error::Limit);
        assert!(!error.is_local());
        TEST_BUDGET.set(MEMORY_BUDGET);
        // The history before it is unharmed and accepts the next change.
        start
            .replica
            .edit(A, Some(start.peer), None, &[insert(0, "B")])
            .unwrap()
            .unwrap()
    };
    assert_eq!(next.replica.content().text(), "BLake 🛶");
    // The history and the update count together, whatever their order.
    let total = start.replica.cost + cost_of(&next.update);
    let _exact = Budget::cost(total);
    assert!(start.replica.apply(A, &next.update).is_ok());
    let _less = Budget::cost(total - 1);
    assert_eq!(
        start.replica.apply(A, &next.update).err(),
        Some(Error::Limit)
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_history_over_the_cost_of_a_change_still_opens_and_can_be_copied() {
    let start = make();
    let _small = Budget::cost(start.replica.cost - 1);
    let bytes = start.replica.snapshot();
    let opened = Replica::restore(&bytes, start.replica.state_hash()).unwrap();
    assert_eq!(opened.content(), start.replica.content());
    let edit = opened.edit(A, Some(start.peer), None, &[insert(0, "B")]);
    assert_eq!(edit.err(), Some(Error::Limit));
    let _smaller = Budget::cost(start.replica.cost / 2 - 1);
    assert_eq!(
        Replica::restore(&bytes, start.replica.state_hash()).err(),
        Some(Error::Limit)
    );
}

type Workload = (&'static str, fn(&LoroDoc, usize));
const WORKLOADS: [Workload; 9] = [
    ("field deletions", |d, n| {
        let fields = d.get_map("fields");
        for _ in 0..n {
            fields.insert("key", true).unwrap();
            fields.delete("key").unwrap();
        }
    }),
    ("field values", |d, n| {
        let fields = d.get_map("fields");
        for i in 0..n {
            fields.insert("key", format!("{i:08}")).unwrap();
        }
    }),
    ("text", |d, n| {
        d.get_text("text").insert(0, &"é".repeat(n)).unwrap();
    }),
    ("typing", |d, n| {
        for _ in 0..n {
            d.get_text("text").insert(0, "x").unwrap();
        }
    }),
    ("text deletions", |d, n| {
        let text = d.get_text("text");
        text.insert(0, &"x".repeat(2 * n)).unwrap();
        for at in 0..n {
            text.delete(at, 1).unwrap();
        }
    }),
    ("styles", |d, n| {
        let text = d.get_text("text");
        text.insert(0, "hello").unwrap();
        for i in 0..n {
            text.mark(0..5, "bold", i % 2 == 0).unwrap();
        }
    }),
    ("items", |d, n| {
        for i in 0..n {
            d.get_list("items").insert(0, format!("{i:08}")).unwrap();
        }
    }),
    ("nested lists", |d, n| {
        let empty = LoroValue::List(vec![].into());
        let value = LoroValue::List(vec![empty; n].into());
        d.get_list("items").insert(0, value).unwrap();
    }),
    ("nested maps", |d, n| {
        let entry = std::collections::HashMap::from([("abc".into(), LoroValue::I64(-70_000))]);
        let value = LoroValue::List(vec![LoroValue::Map(entry.into()); n].into());
        d.get_list("items").insert(0, value).unwrap();
    }),
];

/// The limit relies on this relation: at most the engine's estimate on the
/// smallest host, so that nothing it could load is rejected, and close enough
/// that the engine's own budget is never reached on the largest one.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn portable_cost_follows_the_engine_estimate() {
    for (name, build) in WORKLOADS {
        let measure = |n| {
            let doc = LoroDoc::new();
            doc.set_peer_id(9).unwrap();
            build(&doc, n);
            doc.commit();
            let update = doc.export(ExportMode::all_updates()).unwrap();
            let loaded = LoroDoc::new();
            loaded.set_memory_budget(MemoryBudget::new().with_max_doc_bytes(1 << 30));
            loaded.import(&update).unwrap();
            let engine = loaded.memory_stats().change_cache_bytes;
            (cost_of(&update) as f64, engine as f64)
        };
        let (small, large) = (measure(300), measure(900));
        let ratio = (large.1 - small.1) / (large.0 - small.0);
        let expected = if cfg!(target_pointer_width = "32") {
            1.0..1.1
        } else {
            1.0..1.6
        };
        assert!(expected.contains(&ratio), "{name}: {ratio}");
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn ordinary_shared_history_costs_the_same_everywhere() {
    // Three authors edit at the same time and then build on each other's work.
    let mut replica = make().replica;
    let mut peers = [
        (A, peer(9)),
        (B, peer(12)),
        (DeviceId([65; 16]), peer(70_000)),
    ];
    peers[0].1 = Some(Peer {
        id: 9,
        next: replica.content().frontier[&9],
    });
    for round in 0..12 {
        let base = replica.clone();
        for (n, (author, peer)) in peers.iter_mut().enumerate() {
            let at = (round * 5 + n * 3) % base.content().text().chars().count();
            let change = base
                .edit(
                    *author,
                    *peer,
                    None,
                    &[
                        insert(at, "né🌅"),
                        Edit::Splice {
                            at,
                            delete: 2,
                            insert: "z".into(),
                        },
                        Edit::Format {
                            start: 0,
                            end: 3,
                            style: Style::Code,
                            enabled: n == 1,
                        },
                        Edit::Field {
                            key: format!("k{n}"),
                            value: (round % 3 > 0).then(|| "v".repeat(round)),
                        },
                        Edit::InsertItem {
                            at: 0,
                            value: format!("{n}-{round}"),
                        },
                    ],
                )
                .unwrap()
                .unwrap();
            *peer = Some(change.peer);
            replica = replica.apply(*author, &change.update).unwrap();
        }
        let saved = Replica::restore(&replica.snapshot(), replica.state_hash()).unwrap();
        assert_eq!(saved.content(), replica.content());
        assert_eq!(saved.cost, replica.cost);
    }
    assert_eq!(replica.content().frontier.len(), 3);
    // The engine's own encoding has a different length on some hosts.
    let size = cost::size(&replica.updates).unwrap();
    assert!(size.abs_diff(replica.updates.len()) < 40);
    assert_eq!((size, replica.cost), (2568, 22_936));
    assert_eq!(
        hex(&replica.state_hash()),
        "1125a442acbff61968a12d43f455789723b62f48704c2adb8cc14f2ef1f1ab96"
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn counting_damaged_updates_ends_with_a_result() {
    let update = make().update;
    for at in 0..update.len() {
        for byte in [0, 1, 0x7f, 0x80, 0xff] {
            let mut damaged = update.clone();
            damaged[at] = byte;
            let _ = cost::measure(&damaged, 10_000);
        }
        assert!(cost::measure(&update[..at], 10_000).is_err() || at == 0 || at == 22);
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn history_restart_keeps_an_item_that_fills_a_whole_update() {
    // The first change of a peer has the shortest encoding. In the copy, the
    // same item follows other content and has larger counters.
    let item = |len: usize| Edit::InsertItem {
        at: 0,
        value: "v".repeat(len),
    };
    let size = |len| {
        let change = Replica::default().edit(A, peer(9), None, &[item(len)]);
        change.unwrap().unwrap().update.len()
    };
    let len = MAX_UPDATE - (size(MAX_UPDATE - 200) - (MAX_UPDATE - 200));
    let full = Replica::default()
        .edit(A, peer(9), None, &[item(len)])
        .unwrap()
        .unwrap();
    assert_eq!(full.update.len(), MAX_UPDATE);
    let source = full
        .replica
        .edit(B, peer(12), None, &[insert(0, "abc")])
        .unwrap()
        .unwrap()
        .replica;
    let seed = Some(u64::MAX / 3);
    let (copy, _) = source.fresh_copy(B, seed).unwrap();
    assert_eq!(copy.content().items, source.content().items);
    assert_eq!(copy.content().text(), "abc");
    let copy = Replica::restore(&copy.snapshot(), copy.state_hash()).unwrap();
    let edited = copy.edit(A, None, None, &[Edit::DeleteItem { at: 0 }]);
    assert!(edited.unwrap().unwrap().replica.content().items.is_empty());
    // Updates of an ordinary copy are sent to other devices, which only
    // accept the normal size.
    assert_eq!(source.fresh_copy(B, None).err(), Some(Error::Limit));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn an_engine_panic_is_not_a_verdict() {
    let error = isolated::<()>(|| panic!("expected by this test")).unwrap_err();
    assert_eq!(error, Error::Engine);
    assert!(error.is_local());
}
