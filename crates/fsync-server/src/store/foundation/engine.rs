//! Native FoundationDB transactions, run by the same blocking executor as
//! SQLite and PostgreSQL. No process-local state is the source of truth.

pub(crate) mod control;
mod limits;
pub(crate) mod membership;
mod parts;
mod rates;
pub(crate) mod relay;
mod rows;
use super::{FoundationConfig, invalid};
use crate::store::{
    MetaStore, ReadFn, Rows, StoreError, StoreStats, Table, WriteFn, WriteRetry, write_backoff,
};
use foundationdb::{Database, FdbError, RangeOption, Transaction, options::TransactionOption};
use pollster::block_on;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

type Result<T> = std::result::Result<T, StoreError>;
const FORMAT: &[u8] = b"fsync/fdb/1";
const SCHEMA: u8 = 0;
const ROOT_LEN: usize = 11;
const TABLE_START: usize = ROOT_LEN + 1;

// Never give a possibly committed transaction to the outer retry loop.
fn classify(error: FdbError) -> StoreError {
    if error.is_maybe_committed() || error.code() == 1031 {
        StoreError::Interrupted
    } else if error.code() == 2101 {
        StoreError::TooLarge
    } else if error.is_retryable_not_committed() {
        StoreError::Conflict
    } else {
        StoreError::Backend(format!("FoundationDB error {}", error.code()))
    }
}

fn commit(tx: Transaction) -> Result<()> {
    if tracing::enabled!(tracing::Level::TRACE) {
        tracing::trace!(
            bytes = block_on(tx.get_approximate_size()).unwrap_or(-1),
            "FoundationDB transaction size"
        );
    }
    block_on(tx.commit())
        .map(|_| ())
        .inspect_err(|e| tracing::debug!(code = e.code(), "FoundationDB commit failed"))
        .map_err(|e| classify(e.into()))
}

/// Each installation gets a fixed-width prefix. Byte 0 is the format,
/// 1..=127 are protocol tables and higher tags are private to this backend.
#[derive(Clone)]
pub struct FoundationStore {
    db: Arc<Database>,
    root: [u8; ROOT_LEN],
    shared: Arc<membership::Shared>,
    limits: Arc<limits::Limits>,
    lanes: Arc<control::Lanes>,
}

impl FoundationStore {
    /// Open on a blocking thread. libfdb_c starts its single network thread
    /// lazily and the Rust binding owns its process-wide shutdown.
    pub fn open(cfg: &FoundationConfig) -> Result<Self> {
        cfg.validate()?;
        let path = cfg
            .cluster_file
            .as_ref()
            .filter(|p| p.is_file())
            .and_then(|p| p.to_str())
            .ok_or_else(|| invalid("FoundationDB cluster file is unavailable"))?;
        let mut root = [0; ROOT_LEN];
        root[..3].copy_from_slice(b"\x02sy");
        root[3..].copy_from_slice(&cfg.namespace()?);
        let store = Self {
            db: Arc::new(Database::from_path(path).map_err(classify)?),
            root,
            shared: Arc::default(),
            limits: Arc::default(),
            lanes: Arc::default(),
        };
        store.retry(|tx| {
            store.check_clock(tx)?;
            let key = store.key(SCHEMA, &[]);
            match get(tx, &key)?.as_deref() {
                Some(FORMAT) => {}
                Some(_) => return Err(invalid("unsupported FoundationDB metadata format")),
                None => {
                    let (lo, hi) = prefix_range(&store.root);
                    if !range(tx, lo, hi, 1, false)?.is_empty() {
                        return Err(invalid("unmarked FoundationDB subspace is not empty"));
                    }
                    tx.set(&key, FORMAT);
                }
            }
            Ok(())
        })?;
        Ok(store)
    }

    fn key(&self, tag: u8, suffix: &[u8]) -> Vec<u8> {
        [&self.root[..], &[tag], suffix].concat()
    }

    fn begin(&self) -> Result<Transaction> {
        self.begin_with_timeout(4500)
    }

    fn begin_with_timeout(&self, ms: i32) -> Result<Transaction> {
        let tx = self.db.create_trx().map_err(classify)?;
        tx.set_option(TransactionOption::Timeout(ms.into()))
            .map_err(classify)?;
        Ok(tx)
    }

    pub(crate) fn maintain(&self, before: Option<i64>) -> Result<i64> {
        let tx = self.begin()?;
        self.fence(&tx)?;
        let version = block_on(tx.get_read_version()).map_err(classify)?;
        if let Some(before) = before {
            if before > version {
                return Err(StoreError::Interrupted);
            }
            self.expire_relay(before)?;
        }
        for _ in 0..8 {
            if self.cleanup_orphans()? < 128 {
                break;
            }
        }
        Ok(version)
    }

    fn retry<T>(&self, f: impl FnMut(&Transaction) -> Result<T>) -> Result<T> {
        self.retry_with_timeout(4500, f)
    }

    fn retry_with_timeout<T>(
        &self,
        ms: i32,
        mut f: impl FnMut(&Transaction) -> Result<T>,
    ) -> Result<T> {
        retry(|| {
            let tx = self.begin_with_timeout(ms)?;
            let v = f(&tx)?;
            commit(tx)?;
            Ok(v)
        })
    }

    fn execute(
        &self,
        plan: Option<&mut WriteRetry>,
        mut f: impl FnMut(&mut Tx<'_>) -> Result<()>,
    ) -> Result<()> {
        let raw = self.begin()?;
        let admission = self.fence(&raw)?;
        let mut tx = Tx {
            store: self,
            plan,
            turn: None,
            counter_gate: None,
            raw,
            report_since: None,
            live: Vec::new(),
            next_event: 0,
            cache: HashMap::new(),
            bulk: HashMap::new(),
            parts: parts::Pending::default(),
            error: None,
        };
        let result = f(&mut tx);
        if let Some(e) = tx.error {
            return Err(e);
        }
        result?;
        if let Some(gate) = tx.counter_gate.take() {
            tx.claim(gate)?;
        }
        if let Some(plan) = tx.plan {
            tx.parts.finish(self, &tx.raw, plan)?;
            self.recheck(&admission)?;
            commit(tx.raw)?;
            if let Some(a) = admission {
                for frame in tx.live {
                    let _ = a.live.send(frame);
                }
            }
        } else {
            self.recheck(&admission)?;
        }
        Ok(())
    }
}

fn retry<T>(mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    for n in 0..4 {
        match attempt() {
            Err(StoreError::Conflict) => std::thread::sleep(write_backoff(n)),
            other => return other,
        }
    }
    attempt()
}

impl MetaStore for FoundationStore {
    fn slots(&self, work: crate::store::Work) -> Option<Arc<tokio::sync::Semaphore>> {
        Some(self.limits.slots(work))
    }
    fn cluster_store(&self) -> Option<&dyn crate::store::ClusterStore> {
        Some(self)
    }
    fn stats(&self) -> Result<Option<StoreStats>> {
        Ok(Some(StoreStats::FoundationDb {
            api_version: 740,
            read_version: block_on(self.begin()?.get_read_version()).map_err(classify)?,
        }))
    }

    fn read(&self, f: &mut ReadFn<'_>) -> Result<()> {
        let mut retried = false;
        retry(|| {
            loop {
                match self.execute(None, |tx| f(tx)) {
                    Err(StoreError::Interrupted) if !retried => retried = true,
                    result => return result,
                }
            }
        })
    }

    fn read_report(&self, f: &mut ReadFn<'_>) -> Result<()> {
        retry(|| {
            self.execute(None, |tx| {
                tx.report_since = Some(Instant::now());
                f(tx)
            })
        })
    }

    fn write(&self, f: &mut WriteFn<'_>) -> Result<()> {
        let mut staged = HashMap::new();
        retry(|| {
            let mut plan = WriteRetry::default();
            std::mem::swap(&mut plan.staged, &mut staged);
            let result = self.write_attempt(&mut plan, f);
            staged = plan.staged;
            result
        })
    }

    fn write_attempt(&self, plan: &mut WriteRetry, f: &mut WriteFn<'_>) -> Result<()> {
        let start = Instant::now();
        plan.local_miss = false;
        let result = self.execute(Some(plan), |tx| f(tx));
        self.shared
            .record(start.elapsed(), &result, plan.local_miss);
        result
    }
}

struct Tx<'a> {
    store: &'a FoundationStore,
    plan: Option<&'a mut WriteRetry>,
    turn: Option<limits::Turn>,
    counter_gate: Option<crate::store::retry::Queue>,
    raw: Transaction,
    report_since: Option<Instant>,
    live: Vec<bytes::Bytes>,
    next_event: u32,
    cache: HashMap<Vec<u8>, Option<Vec<u8>>>,
    bulk: HashMap<Vec<u8>, bool>,
    parts: parts::Pending,
    error: Option<StoreError>,
}

impl Tx<'_> {
    fn checked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        self.renew_report()
            .and_then(|()| f(self))
            .inspect_err(|e| self.error = Some(e.clone()))
    }

    // Only the read_report entry point opts in. A point operation or page
    // always reads a single version. Keep the exclusive key cursor between
    // pages, but drop all caches tied to an earlier snapshot.
    fn renew_report(&mut self) -> Result<()> {
        let Some(start) = self.report_since else {
            return Ok(());
        };
        if start.elapsed() < std::time::Duration::from_secs(1) && self.cache.len() < 32_768 {
            return Ok(());
        }
        debug_assert!(self.plan.is_none());
        let raw = self.store.begin()?;
        self.store.fence(&raw)?;
        self.raw = raw;
        self.cache.clear();
        self.bulk.clear();
        self.parts = parts::Pending::default();
        self.report_since = Some(Instant::now());
        Ok(())
    }

    fn key(&self, table: Table, key: &[u8]) -> Result<Vec<u8>> {
        // Leave room for an inclusive upper bound encoded as key || 0.
        if key.len() >= 10_000 - TABLE_START {
            return Err(invalid("metadata key exceeds FoundationDB key limit"));
        }
        Ok(self.store.key(table.id(), key))
    }
}

fn get(tx: &Transaction, key: &[u8]) -> Result<Option<Vec<u8>>> {
    block_on(tx.get(key, false))
        .map(|v| v.map(|v| v.to_vec()))
        .map_err(classify)
}

fn prefix_range(prefix: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut end = Vec::new();
    crate::store::prefix_successor(prefix, &mut end);
    debug_assert!(!end.is_empty());
    (prefix.to_vec(), end)
}

/// libfdb_c can return a short page with more=true even with a row limit.
fn walk(
    tx: &Transaction,
    lo: Vec<u8>,
    hi: Vec<u8>,
    limit: usize,
    reverse: bool,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<()> {
    if lo >= hi {
        return Ok(());
    }
    let mut opt = RangeOption {
        limit: Some(limit),
        reverse,
        target_bytes: 512 * 1024,
        ..RangeOption::from((lo, hi))
    };
    let mut iteration = 1;
    loop {
        let batch = block_on(tx.get_range(&opt, iteration, false)).map_err(classify)?;
        for row in batch.iter() {
            if !visit(row.key(), row.value())? {
                return Ok(());
            }
        }
        let Some(next) = opt.next_range(&batch) else {
            return Ok(());
        };
        opt = next;
        iteration += 1;
    }
}

fn range(tx: &Transaction, lo: Vec<u8>, hi: Vec<u8>, limit: usize, reverse: bool) -> Result<Rows> {
    let mut rows = Vec::new();
    walk(tx, lo, hi, limit, reverse, |k, v| {
        rows.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })?;
    Ok(rows)
}

#[cfg(test)]
mod errors {
    use super::*;

    #[test]
    fn commit_uncertainty_never_replays_a_callback() {
        for code in [1021, 1031, 1039] {
            let mut tries = 0;
            let result = retry::<()>(|| {
                tries += 1;
                Err(classify(FdbError::from_code(code)))
            });
            assert!(matches!(result, Err(StoreError::Interrupted)));
            assert_eq!(tries, 1);
        }
        assert!(matches!(
            classify(FdbError::from_code(1020)),
            StoreError::Conflict
        ));
        assert!(matches!(
            classify(FdbError::from_code(2101)),
            StoreError::TooLarge
        ));
    }
}

#[cfg(test)]
mod footprint;
#[cfg(test)]
mod tests;
