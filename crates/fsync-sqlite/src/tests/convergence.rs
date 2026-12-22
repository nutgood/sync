//! Exercise recordings of three independently advancing SQLite projections.
//! Each operation observes only its local prefix. Replay the same events in
//! different dependency-respecting orders and compare values and conflicts.
use super::*;

#[derive(Default)]
struct Device {
    model: Model,
    seen: u64,
}

struct Event {
    source: DeviceId,
    bytes: Vec<u8>,
    action: String,
    deps: u64,
}

struct Picker(u64);
impl Picker {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn issue(layout: &Layout, choice: &mut Picker, source: DeviceId, device: &Device) -> Option<Event> {
    let m = &device.model;
    let p = Projection::build(layout, m).unwrap();
    let alternatives = p.conflicts.iter().find_map(|c| {
        if let Conflict::Insert { row, alternatives } = c {
            Some((row, alternatives))
        } else {
            None
        }
    });
    let action;
    let delta = if let Some((row, versions)) = alternatives
        && choice.next(3) != 0
    {
        let key = row.internal(layout).unwrap();
        if choice.next(2) == 0 {
            action = format!("combine {key:?}");
            m.combine(layout, key).unwrap()
        } else {
            let winner = versions[choice.next(versions.len())].0;
            action = format!("choose {key:?} from {}", winner.device().0[0]);
            m.retain(layout, key, Some(winner)).unwrap()
        }
    } else {
        let id = choice.next(2);
        let text = choice.next(4);
        let sql = match choice.next(10) {
            0..=2 => format!(
                r#"INSERT OR IGNORE INTO t VALUES({id},'item{text}',1,'["{text}"]','line{text}')"#
            ),
            3 => format!("INSERT OR REPLACE INTO t VALUES({id},'item{text}',2,'[]','copy')"),
            4 => format!("DELETE FROM t WHERE id={id}"),
            5 => format!("UPDATE t SET id=1-id WHERE id={id}"),
            6 => format!(r#"UPDATE t SET tags='["{text}"]' WHERE id={id}"#),
            7 => format!("UPDATE t SET title='edit{text}' WHERE id={id}"),
            _ => format!("UPDATE t SET n=n+1,note=note||'{text}' WHERE id={id}"),
        };
        let d = stage(layout, m, &p, source, |tx| tx.batch(&sql)).ok()?.1?;
        action = sql;
        d
    };
    let bytes = delta.encode().unwrap();
    let mut proposed = m.clone();
    let revision = proposed.apply_local(layout, source, &bytes).ok()?;
    delta
        .check_visible(
            &proposed,
            &Projection::build(layout, &proposed).ok()?,
            revision,
        )
        .ok()?;
    Some(Event {
        source,
        bytes,
        action,
        deps: device.seen,
    })
}

impl Device {
    fn receive(&mut self, layout: &Layout, events: &[Event], index: usize) {
        let e = &events[index];
        assert_eq!(self.seen & e.deps, e.deps);
        self.model.apply(layout, e.source, &e.bytes).unwrap();
        self.seen |= 1 << index;
    }
}

#[test]
fn concurrent_edits_converge_in_causal_orders() {
    let schema = Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, title TEXT UNIQUE, n INTEGER, tags TEXT, note TEXT)")
        .column("t","n",Merge::Counter).column("t","tags",Merge::Set).column("t","note",Merge::Text);
    let layout = Layout::compile(&schema).unwrap();
    let trials = std::env::var("FSYNC_SQLITE_TRIALS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(32u64);
    let first = std::env::var("FSYNC_SQLITE_FIRST")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    // Trial 485 reorders a choice, replacement and a concurrent join.
    for seed in (first..=trials).chain((trials < 485).then_some(485)) {
        let mut choice = Picker(seed.wrapping_mul(0x9e3779b97f4a7c15));
        let mut devices: [Device; 3] = Default::default();
        let mut events = Vec::<Event>::new();
        for _ in 0..24 {
            let d = choice.next(3);
            if choice.next(4) == 0 {
                let need = devices[choice.next(3)].seen & !devices[d].seen;
                for i in 0..events.len() {
                    if need & (1 << i) != 0 {
                        devices[d].receive(&layout, &events, i);
                    }
                }
            }
            let Some(event) = issue(
                &layout,
                &mut choice,
                DeviceId([1 + d as u8; 16]),
                &devices[d],
            ) else {
                continue;
            };
            events.push(event);
            devices[d].receive(&layout, &events, events.len() - 1);
        }

        let mut expected = None;
        for order in 0..4 {
            let mut replica = Device::default();
            let mut steps = vec![];
            for _ in 0..events.len() {
                let ready = events
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| {
                        (replica.seen & (1 << i) == 0 && (replica.seen & e.deps) == e.deps)
                            .then_some(i)
                    })
                    .collect::<Vec<_>>();
                let index = match order {
                    0 => 0,
                    1 => ready.len() - 1,
                    _ => choice.next(ready.len()),
                };
                steps.push(ready[index]);
                replica.receive(&layout, &events, ready[index]);
            }
            let view = Projection::build(&layout, &replica.model).unwrap();
            let observed = (view.visible, view.conflicts);
            if expected.as_ref().is_some_and(|v| v != &observed) {
                for (i, e) in events.iter().enumerate() {
                    eprintln!("{i:>2} | {} ({:b}) {}", e.source.0[0], e.deps, e.action);
                }
                eprintln!("order {steps:?}");
            }
            assert_eq!(
                &observed,
                expected.get_or_insert_with(|| observed.clone()),
                "trial {seed}, order {order}"
            );
        }
    }
}
