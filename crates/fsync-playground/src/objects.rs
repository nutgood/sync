//! Browser-local, immutable object storage. The inspector gets bounded
//! prefixes of the bytes the server received, never a device's decryption key.
use crate::trace::{Trace, digest};
use bytes::Bytes;
use fsync_server::{BlobError, BlobKey, BlobStore, blob::BoxFut};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Mutex};

pub struct Objects {
    data: Mutex<BTreeMap<BlobKey, Bytes>>,
    trace: Trace,
}

impl Objects {
    pub fn new(trace: Trace) -> Self {
        Self {
            data: Mutex::default(),
            trace,
        }
    }
    pub fn snapshot(&self) -> Vec<Value> {
        self.data.lock().unwrap().iter().map(|(k,b)|{
            let sample=&b[..b.len().min(256)];
            json!({"key":k.to_hex(),"bytes":b.len(),"digest":digest(b),"hex":hex::encode(sample)})
        }).collect()
    }
}

impl BlobStore for Objects {
    fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let mut map = self.data.lock().unwrap();
            if map.get(&key).is_some_and(|old| old != &data) {
                return Err(BlobError::Unavailable("object mismatch"));
            }
            self.trace.record("object",json!({"op":"put","key":key.to_hex(),"bytes":data.len(),"existing":map.contains_key(&key)}));
            map.insert(key, data);
            Ok(())
        })
    }
    fn get_range(
        &self,
        key: BlobKey,
        offset: u64,
        len: u64,
    ) -> BoxFut<'_, Result<Bytes, BlobError>> {
        Box::pin(async move {
            let map = self.data.lock().unwrap();
            let b = map.get(&key).ok_or(BlobError::NotFound)?;
            let end = offset
                .checked_add(len)
                .filter(|v| *v <= b.len() as u64)
                .ok_or(BlobError::Range)?;
            self.trace.record(
                "object",
                json!({"op":"read","key":key.to_hex(),"offset":offset,"bytes":len}),
            );
            Ok(b.slice(offset as usize..end as usize))
        })
    }
    fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
        Box::pin(async move {
            let n = self.data.lock().unwrap().get(&key).map(|b| b.len() as u64);
            self.trace
                .record("object", json!({"op":"stat","key":key.to_hex(),"bytes":n}));
            Ok(n)
        })
    }
    fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
        Box::pin(async move {
            let bytes = self
                .data
                .lock()
                .unwrap()
                .remove(&key)
                .map_or(0, |b| b.len());
            self.trace.record(
                "object",
                json!({"op":"delete","key":key.to_hex(),"bytes":bytes}),
            );
            Ok(())
        })
    }
}
