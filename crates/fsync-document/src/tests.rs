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

/// Compared with literals to show that every host stores the same bytes.
fn digest(bytes: &[u8]) -> String {
    hex(&hash::hash(ctx::DOC_STATE, &[bytes])[..8])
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
}

/// An earlier build judged a change almost on its own once the history before
/// it was close to the budget. Such a change has to stay valid.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn the_cost_of_a_change_and_of_its_history_are_limited_separately() {
    let small = make();
    let large = small
        .replica
        .edit(B, peer(12), None, &[insert(0, &"long ".repeat(400))])
        .unwrap()
        .unwrap();
    let tiny = large
        .replica
        .edit(A, Some(small.peer), None, &[insert(0, "B")])
        .unwrap()
        .unwrap();
    for (history, author, change) in [
        (&small.replica, B, &large), // The change costs more.
        (&large.replica, A, &tiny),  // The history costs more.
    ] {
        let limit = history.cost.max(cost_of(&change.update));
        assert!(change.replica.cost > limit);
        let _exact = Budget::cost(limit);
        let last = history.apply(author, &change.update).unwrap();
        assert_eq!(last.state_hash(), change.replica.state_hash());
        // A fresh device opens the result, and neither accepts more.
        let opened = Replica::restore(&last.snapshot(), last.state_hash()).unwrap();
        assert_eq!(opened.content(), last.content());
        for full in [last, opened] {
            let edit = full.edit(B, None, None, &[insert(0, "x")]);
            assert_eq!(edit.err(), Some(Error::Limit));
            let other = Replica::default()
                .edit(B, peer(40), None, &[insert(0, "x")])
                .unwrap()
                .unwrap()
                .replica;
            for joined in [full.join_independent(&other), other.join_independent(&full)] {
                assert_eq!(joined.err(), Some(Error::Limit));
            }
        }
        let _less = Budget::cost(limit - 1);
        assert_eq!(
            history.apply(author, &change.update).err(),
            Some(Error::Limit)
        );
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn independent_histories_join_up_to_the_cost_of_each() {
    let [a, b] = [(A, 7, "left"), (B, 19, "right and longer")].map(|(author, id, text)| {
        Replica::default()
            .edit(author, peer(id), None, &[insert(0, text)])
            .unwrap()
            .unwrap()
            .replica
    });
    let _exact = Budget::cost(a.cost.max(b.cost));
    let joined = a.join_independent(&b).unwrap();
    assert_eq!(
        joined.snapshot(),
        b.join_independent(&a).unwrap().snapshot()
    );
    assert!(Replica::restore(&joined.snapshot(), joined.state_hash()).is_ok());
    let _less = Budget::cost(a.cost.max(b.cost) - 1);
    for result in [a.join_independent(&b), b.join_independent(&a)] {
        assert_eq!(result.err(), Some(Error::Limit));
    }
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
    // An earlier build put this state into a tree. It can still be copied, and
    // the verdict on a change does not depend on how the state was opened.
    let accepted = Replica::restore_accepted(&bytes, start.replica.state_hash()).unwrap();
    assert_eq!(accepted.content(), start.replica.content());
    let small = Budget::cost(MAX_COST);
    let change = start
        .replica
        .edit(A, Some(start.peer), None, &[insert(0, "B")])
        .unwrap()
        .unwrap();
    drop(small);
    let _smaller = Budget::cost(start.replica.cost / 2 - 1);
    assert_eq!(accepted.apply(A, &change.update).err(), Some(Error::Limit));
    assert_eq!(
        Replica::restore_accepted(&bytes, [0; 32]).err(),
        Some(Error::Invalid)
    );
}

type Workload = (&'static str, fn(&LoroDoc, usize));
const WORKLOADS: [Workload; 13] = [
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
    ("changes", following::<0>),
    ("changes after 1 author", following::<1>),
    ("changes after 9 authors", following::<9>),
    ("changes after 50 authors", following::<50>),
];

/// `n` changes that each follow the latest change of `OTHERS` other authors.
fn following<const OTHERS: u64>(d: &LoroDoc, n: usize) {
    let others: Vec<_> = (0..OTHERS).map(|i| writer(100 + i * 7919)).collect();
    for i in 0..n {
        let updates: Vec<_> = others.iter().map(|other| set_field(other, i)).collect();
        d.import_batch(&updates).unwrap();
        set_field(d, i);
    }
}

/// One change to a field of this author, and its update.
fn set_field(d: &LoroDoc, value: usize) -> Vec<u8> {
    let before = d.oplog_vv();
    let key = d.peer_id().to_string();
    let value = value.to_string();
    d.get_map("fields").insert(&key, value).unwrap();
    d.commit();
    d.export(ExportMode::updates(&before)).unwrap()
}

/// An author outside of any replica. Without a budget, which the engine would
/// compare with its whole history after every change.
fn writer(id: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_record_timestamp(false);
    doc.set_change_merge_interval(0);
    doc.set_peer_id(id).unwrap();
    doc
}

/// The limit relies on this relation: at most the engine's estimate on the
/// smallest host, so that nothing it could load is rejected, and close enough
/// that the engine's own budget is never reached on the largest one.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn portable_cost_follows_the_engine_estimate() {
    let (mut history, mut state) = (0_f64, 0_f64);
    for (name, build) in WORKLOADS {
        let measure = |n| {
            let doc = writer(9);
            build(&doc, n);
            doc.commit();
            let update = doc.export(ExportMode::all_updates()).unwrap();
            let loaded = LoroDoc::new();
            loaded.set_memory_budget(MemoryBudget::new().with_max_doc_bytes(1 << 30));
            loaded.import(&update).unwrap();
            let stats = loaded.memory_stats();
            let history = stats.change_cache_bytes + stats.dag_bytes;
            let state = stats.total_bytes - history;
            let cost = cost_of(&update) as usize;
            [update.len(), cost, history, state].map(|n| n as f64)
        };
        let [small, large] = [200, 600].map(measure);
        let [bytes, cost, in_history, in_state] = [0, 1, 2, 3].map(|i| large[i] - small[i]);
        let ratio = in_history / cost;
        println!("{name}: {ratio:.2}, and {:.2} besides", in_state / cost);
        assert!(ratio >= 1.0, "{name}: {ratio}");
        history = history.max(ratio * (2 * MAX_COST) as f64);
        // Most operations need some bytes of their own in the update.
        let largest = (cost / bytes * MAX_UPDATE as f64).min(MAX_COST as f64);
        state = state.max(in_state / cost * largest);
    }
    // The visible state is limited once a change is accepted, so only that of
    // the change itself counts. This is where the engine would start to
    // reorganize its history, still short of its budget.
    let bytes = history + state;
    println!("at most {bytes}");
    assert!(bytes < 0.85 * MEMORY_BUDGET as f64, "{bytes}");
}

/// Hundreds of concurrent authors, and then changes that follow all of them.
fn fan_in() -> Replica {
    let base = make().replica;
    let mut replica = base.clone();
    let ids: Vec<_> = (0..300_u64)
        .map(|i| (i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (i % 40) & !0x1ff | i)
        .collect();
    for (i, &id) in ids.iter().enumerate() {
        let author = DeviceId([i as u8; 16]);
        let text = format!("{i} ");
        let change = base.edit(author, peer(id), None, &[insert(i % 6, &text)]);
        replica = replica
            .apply(author, &change.unwrap().unwrap().update)
            .unwrap();
    }
    assert_eq!(replica.owners.len(), 301);
    let len = replica.content().text().chars().count();
    // These have to refer to some of the authors before the dependencies do.
    let deletions: Vec<_> = (0..40)
        .map(|i| Edit::Splice {
            at: (i * 97) % (len - 40),
            delete: 1,
            insert: String::new(),
        })
        .collect();
    let change = replica.edit(B, peer(1000), None, &deletions).unwrap();
    change.unwrap().replica
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_change_that_follows_hundreds_of_authors_is_stored_alike_everywhere() {
    let replica = fan_in();
    assert_eq!((replica.updates.len(), replica.cost), (26_143, 86_424));
    assert_eq!(digest(&replica.updates), "f3bb944d2121e61e");
    assert_eq!(
        hex(&replica.state_hash()),
        "a8bb616907017ee141b9f744dfb5a95f76aebf3cd77f8229e5b139a041eb6b78"
    );
    let opened = Replica::restore(&replica.snapshot(), replica.state_hash()).unwrap();
    assert_eq!(opened.content(), replica.content());
}

/// The limit applies to the stored bytes, and to the last one of them.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_shared_history_ends_exactly_at_the_size_limit() {
    let heavy = Heavy::new();
    let mut replica = Replica::default();
    for _ in 0..7 {
        replica = replica.apply(A, &heavy.next(500_000)).unwrap();
    }
    let base = replica.clone();
    for (author, id) in [(B, 12), (A, 13), (B, 14)] {
        let change = base.edit(author, peer(id), None, &[insert(0, "né")]);
        replica = replica
            .apply(author, &change.unwrap().unwrap().update)
            .unwrap();
    }
    let fill = |len: usize| {
        let value = Some("v".repeat(len));
        let key = "k".into();
        replica.edit(A, peer(15), None, &[Edit::Field { key, value }])
    };
    let size = |r: &Replica| r.updates.len() + 20 + r.owners.len() * 27;
    let trial = size(&fill(400_000).unwrap().unwrap().replica);
    let len = 400_000 + MAX_SNAPSHOT - trial;
    let full = fill(len).unwrap().unwrap().replica;
    assert_eq!(size(&full), MAX_SNAPSHOT);
    assert!(full.snapshot().len() <= MAX_SNAPSHOT);
    assert!(Replica::restore(&full.snapshot(), full.state_hash()).is_ok());
    assert_eq!(fill(len + 1).err(), Some(Error::Limit));
}

/// A snapshot of an earlier build holds what its engine wrote, which could be
/// longer than what is stored now.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn snapshots_of_earlier_builds_open_and_become_portable() {
    let replica = fan_in();
    let doc = load_history(&replica.updates).unwrap();
    let raw = doc.export(ExportMode::all_updates()).unwrap();
    assert_ne!(raw, replica.updates);
    // Both describe the same causal graph.
    let engine = load_history(&raw).unwrap();
    for &peer in replica.owners.keys() {
        let change = |d: &LoroDoc| d.get_change(ID::new(peer, 0)).unwrap().deps;
        assert_eq!(change(&engine), change(&doc));
    }
    assert_eq!(doc.get_change(ID::new(1000, 0)).unwrap().deps.len(), 300);
    let mut earlier = replica.clone();
    earlier.updates = raw;
    let opened = Replica::restore(&earlier.snapshot(), replica.state_hash()).unwrap();
    let edit = |r: &Replica| {
        let change = r.edit(A, peer(3), None, &[insert(0, "x")]);
        change.unwrap().unwrap().replica.snapshot()
    };
    assert_eq!(edit(&opened), edit(&replica));
    assert_eq!(
        Replica::restore(&vec![0; MAX_STORED + 1], [0; 32]).err(),
        Some(Error::Limit)
    );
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
    assert_eq!((replica.updates.len(), replica.cost), (2568, 25_384));
    assert_eq!(digest(&replica.updates), "1c2dee35c0b290a5");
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

// The signed change and the editor input are both valid. A device unable to
// reopen its own verified state must not reject either one.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_local_reload_failure_does_not_reject_a_new_update() {
    let base = make().replica;
    let add = |doc: &Replica| doc.edit(B, peer(12), None, &[insert(0, "More ")]);
    let other = add(&Replica::default()).unwrap().unwrap();
    let next = add(&base).unwrap().unwrap();
    let d = base.reload().unwrap();
    let missing = ExportMode::shallow_snapshot_since(ID::new(77, 0));
    assert_eq!(export_local(&d, missing).err(), Some(Error::Engine));
    assert!(export_local(&d, ExportMode::all_updates()).is_ok());
    let mut unreadable = base.clone();
    unreadable.updates.truncate(1);
    assert_eq!(add(&unreadable).err(), Some(Error::Engine));
    assert_eq!(unreadable.apply(B, &next.update).err(), Some(Error::Engine));
    assert_eq!(
        unreadable.join_independent(&other.replica).err(),
        Some(Error::Engine)
    );
    assert_eq!(
        base.apply(B, &next.update).unwrap().state_hash(),
        next.replica.state_hash()
    );
    assert!(base.join_independent(&other.replica).is_ok());
    assert_eq!(
        add(&base).unwrap().unwrap().replica.state_hash(),
        next.replica.state_hash()
    );
    // In restore the input itself is under review.
    assert_eq!(
        Replica::restore(&unreadable.snapshot(), base.state_hash()).err(),
        Some(Error::Invalid)
    );
}

/// How `RULES` judges a set of updates, and what it copies into a new history.
const VERDICTS: &str = "\
rules 1
engine 1.21.2
limits [524288, 4000000, 4131072, 524288, 4096, 8000000, 16384, 100000, 100663296, 201326592, 64]
first change: ef49535ed2568740 500
next change: b3411462100889de 542
repeated change: History
missing change: History
other author: Peer
cut off: Invalid
unknown root: Invalid
number in a field: Invalid
field deletions: 35f41dde5aa61ae1 34496
field values: 697c2819ae278b5e 24496
text: 559371316ca086ce 936
typing: 2000dab82979a880 8496
text deletions: 63a836b6ee69bf11 10536
styles: Invalid
items: b15b29bd63aa4b2b 16096
nested lists: Invalid
nested maps: Invalid
changes: 04314fbe49363b90 22986
changes after 1 author: Invalid
changes after 9 authors: Invalid
changes after 50 authors: Invalid
copy: 112e6d5f8c7ec7f9 502 b98c397d87d20cc7
copy after the last peer: b644aae0bb5a126e 502 544f2d48e78ec1e7
";

/// Devices replay stored documents only when `RULES` is raised. Without that,
/// a device that already accepted or refused an edit keeps the old result and
/// refuses the checkpoints of the others.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn verdicts_change_only_together_with_the_rules() {
    fn state(replica: &Replica) -> String {
        format!("{} {}", &hex(&replica.state_hash())[..16], replica.cost)
    }
    let start = make();
    let next = start
        .replica
        .edit(A, Some(start.peer), None, &[insert(0, "B")])
        .unwrap()
        .unwrap();
    let foreign = writer(7);
    foreign.get_text("other").insert(0, "x").unwrap();
    foreign.commit();
    let field = writer(7);
    field.get_map("fields").insert("size", 9).unwrap();
    field.commit();
    let all = |d: &LoroDoc| d.export(ExportMode::all_updates()).unwrap();

    let empty = Replica::default();
    let mut cases = vec![
        ("first change", &empty, A, start.update.clone()),
        ("next change", &start.replica, A, next.update.clone()),
        ("repeated change", &start.replica, A, start.update.clone()),
        ("missing change", &empty, A, next.update.clone()),
        ("other author", &start.replica, B, next.update.clone()),
        ("cut off", &empty, A, start.update[..99].to_vec()),
        ("unknown root", &empty, A, all(&foreign)),
        ("number in a field", &empty, A, all(&field)),
    ];
    for (name, build) in WORKLOADS {
        let doc = writer(9);
        build(&doc, 200);
        doc.commit();
        cases.push((name, &empty, A, all(&doc)));
    }
    let engine = include_str!("../../../Cargo.toml")
        .lines()
        .find_map(|line| line.strip_prefix("loro = { version = \"="))
        .and_then(|rest| rest.split('"').next())
        .expect("the engine has an exact version");
    let limits = [
        MAX_UPDATE as u64,
        MAX_SNAPSHOT as u64,
        MAX_STORED as u64,
        MAX_VISIBLE as u64,
        MAX_PEERS as u64,
        MAX_OPS as u64,
        MAX_CELLS as u64,
        MAX_CHANGES.into(),
        MAX_COST,
        max_stored_cost(),
        COPY_MARGIN as u64,
    ];
    let mut found = format!("rules {RULES}\nengine {engine}\nlimits {limits:?}\n");
    for (name, replica, author, update) in cases {
        let verdict = match replica.apply(author, &update) {
            Ok(next) => state(&next),
            Err(error) => format!("{error:?}"),
        };
        found += &format!("{name}: {verdict}\n");
    }
    for (name, seed) in [("copy", 9), ("copy after the last peer", u64::MAX)] {
        let (copy, updates) = next.replica.fresh_copy(B, Some(seed)).unwrap();
        let updates = digest(&updates.concat());
        found += &format!("{name}: {} {updates}\n", state(&copy));
    }
    assert!(
        found == VERDICTS,
        "Documents are judged differently from what RULES {RULES} stands for. Raise RULES, \
         and then replace VERDICTS with this:\n{found}"
    );
}
