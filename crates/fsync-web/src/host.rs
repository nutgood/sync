//! Adapter to the worker's asynchronous browser primitives. Binary data crosses
//! this boundary as owned typed arrays, never as strings or JSON numbers.
use fsync_client::{
    BlobKind, BlobWrite, ByteSource, Clock, HostError, HttpRequest, HttpResponse, IdTokenSource,
    LocalFuture, LocalStore, RealtimeConnection, StoreError, TableId, Transport, TransportError,
    WriteBatch, WriteOp,
};
use js_sys::{Array, Date, Uint8Array};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    type AbortController;
    #[wasm_bindgen(constructor)]
    fn new() -> AbortController;
    #[wasm_bindgen(method)]
    fn abort(this: &AbortController);

    #[wasm_bindgen(catch, js_name = driveHost)]
    pub async fn call(op: &str, args: Array) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = driveHost)]
    fn start(op: &str, args: Array) -> Result<js_sys::Promise, JsValue>;
}

macro_rules! args {
    ($($val:expr),* $(,)?) => {{
        let a = Array::new();
        $(a.push(&JsValue::from($val));)*
        a
    }};
}

fn bytes(b: &[u8]) -> Uint8Array {
    Uint8Array::from(b)
}

pub struct Verifier(pub JsValue);

impl fsync_client::ChunkVerifier for Verifier {
    fn verify<'a>(
        &'a self,
        reference: &'a fsync_chunk::ChunkRef,
        sealed: &'a [u8],
    ) -> LocalFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let args = args![
                &self.0,
                bytes(&reference.id.0),
                bytes(reference.key.expose_secret()),
                bytes(&reference.nonce),
                reference.len,
                bytes(sealed)
            ];
            as_bytes(call("verifyChunk", args).await.ok()?).ok()
        })
    }
}

fn message(err: JsValue) -> String {
    err.as_string()
        .or_else(|| {
            js_sys::Reflect::get(&err, &"message".into())
                .ok()?
                .as_string()
        })
        .unwrap_or_else(|| "browser operation failed".into())
}

fn storage(err: JsValue) -> StoreError {
    if js_sys::Reflect::get(&err, &"name".into())
        .ok()
        .and_then(|name| name.as_string())
        .as_deref()
        == Some("QuotaExceededError")
    {
        return StoreError::QuotaExceeded;
    }
    StoreError::Io(message(err))
}

fn corrupt() -> StoreError {
    StoreError::Corrupt("invalid IndexedDB row".into())
}

fn row_key(table: TableId, key: &[u8]) -> String {
    format!("{:02x}{}", table.0, hex::encode(key))
}

fn as_bytes(v: JsValue) -> Result<Vec<u8>, StoreError> {
    Ok(v.dyn_into::<Uint8Array>().map_err(|_| corrupt())?.to_vec())
}

fn opt_bytes(v: JsValue) -> Result<Option<Vec<u8>>, StoreError> {
    (!v.is_null() && !v.is_undefined())
        .then(|| as_bytes(v))
        .transpose()
}

fn network(err: JsValue) -> TransportError {
    if err.as_string().as_deref() == Some("timeout") {
        TransportError::Timeout
    } else {
        TransportError::Broken(message(err))
    }
}

pub struct Browser;

impl Clock for Browser {
    fn now_unix_ms(&self) -> u64 {
        Date::now() as u64
    }
    async fn sleep_ms(&self, ms: u64) {
        let _ = call("sleep", args![ms as f64]).await;
    }
}

impl IdTokenSource for Browser {
    async fn session_id_token(&self) -> Result<Option<String>, HostError> {
        let token = call("sessionIdToken", args![])
            .await
            .map_err(|e| HostError::Other(message(e)))?;
        if token.is_null() {
            return Ok(None);
        }
        token.as_string().map(Some).ok_or(HostError::Cancelled)
    }
    async fn id_token(&self, fresh: bool) -> Result<String, HostError> {
        call("token", args![fresh])
            .await
            .map_err(|e| HostError::Other(message(e)))?
            .as_string()
            .ok_or(HostError::Cancelled)
    }
}

// Dropping a JS promise alone leaves fetch alive. If a read is cancelled
// during an HTTP await, release the network connection as well as the Rust
// future. Each transport call has its own controller.
struct InFlight(Option<AbortController>);

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(controller) = self.0.take() {
            controller.abort();
        }
    }
}

impl Transport for Browser {
    type Realtime = Socket;
    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let headers = Array::new();
        for (key, value) in req.headers {
            let pair = args![key, value];
            headers.push(&pair);
        }
        let controller = AbortController::new();
        let args = args![
            req.method.as_str(),
            req.url,
            headers,
            bytes(&req.body),
            req.timeout_ms as f64,
            &controller
        ];
        // Uint8Array owns its copy. Free the transport copy before waiting
        // for a slow response, while the session keeps its own retry body.
        drop(req.body);
        let mut in_flight = InFlight(Some(controller));
        let reply = call("http", args).await;
        in_flight.0 = None;
        let reply = Array::from(&reply.map_err(network)?);
        let mut headers = Vec::new();
        let bad = || TransportError::Broken("invalid fetch response".into());
        for pair in Array::from(&reply.get(1)).iter() {
            let h = Array::from(&pair);
            headers.push((
                h.get(0).as_string().ok_or_else(bad)?,
                h.get(1).as_string().ok_or_else(bad)?,
            ));
        }
        Ok(HttpResponse {
            status: reply.get(0).as_f64().ok_or_else(bad)? as u16,
            headers,
            body: as_bytes(reply.get(2)).map_err(|_| bad())?,
        })
    }

    async fn connect_realtime(&self, url: &str) -> Result<Socket, TransportError> {
        let socket = call("connect", args![url]).await.map_err(network)?;
        if socket.is_null() {
            Err(TransportError::Unsupported)
        } else {
            Ok(Socket(socket))
        }
    }
}

pub struct Socket(JsValue);

impl RealtimeConnection for Socket {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        call("send", args![self.0.clone(), bytes(&frame)])
            .await
            .map_err(network)?;
        Ok(())
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let v = call("recv", args![self.0.clone()]).await.map_err(network)?;
        opt_bytes(v).map_err(|_| TransportError::Broken("invalid WebSocket frame".into()))
    }
    async fn close(&self) {
        let _ = call("close", args![self.0.clone()]).await;
    }
}

fn edits(batch: WriteBatch) -> Array {
    let ops = Array::new();
    for op in batch.ops {
        let row = match op {
            WriteOp::Put { table, key, value } => {
                args!["put", row_key(table, &key), bytes(&value)]
            }
            WriteOp::Delete { table, key } => args!["delete", row_key(table, &key)],
            WriteOp::DeleteRange { table, start, end } => {
                args!["range", row_key(table, &start), row_key(table, &end)]
            }
        };
        ops.push(&row);
    }
    ops
}

impl LocalStore for Browser {
    async fn get(&self, t: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        opt_bytes(call("get", args![row_key(t, key)]).await.map_err(storage)?)
    }

    async fn scan(
        &self,
        t: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let result = call(
            "scan",
            args![row_key(t, start), end.map(|k| row_key(t, k)), limit as u32],
        )
        .await
        .map_err(storage)?;
        let mut out = Vec::new();
        for row in Array::from(&result).iter() {
            let row = Array::from(&row);
            let key = row.get(0).as_string().ok_or_else(corrupt)?;
            let key = hex::decode(key.get(2..).ok_or_else(corrupt)?).map_err(|_| corrupt())?;
            out.push((key, as_bytes(row.get(1))?));
        }
        Ok(out)
    }

    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        let ops = edits(batch);
        call("commit", args![ops]).await.map_err(storage)?;
        Ok(())
    }

    async fn blob_put(&self, k: BlobKind, id: &[u8; 32], data: &[u8]) -> Result<(), StoreError> {
        call("blobPut", args![k as u8, hex::encode(id), bytes(data)])
            .await
            .map_err(storage)?;
        Ok(())
    }
    async fn commit_blobs(
        &self,
        k: BlobKind,
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> Result<(), StoreError> {
        let group = Array::new();
        for blob in blobs {
            let item = args![hex::encode(blob.id), bytes(blob.bytes)];
            group.push(&item);
        }
        call("commitBlobs", args![k as u8, group, edits(batch)])
            .await
            .map_err(storage)?;
        Ok(())
    }

    async fn blob_get(&self, k: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        opt_bytes(
            call("blobGet", args![k as u8, hex::encode(id)])
                .await
                .map_err(storage)?,
        )
    }
    async fn blob_delete(&self, k: BlobKind, id: &[u8; 32]) -> Result<(), StoreError> {
        call("blobDelete", args![k as u8, hex::encode(id)])
            .await
            .map_err(storage)?;
        Ok(())
    }
    async fn blob_delete_many(&self, k: BlobKind, ids: &[[u8; 32]]) -> Result<(), StoreError> {
        let keys = Array::new();
        for id in ids {
            keys.push(&hex::encode(id).into());
        }
        call("blobDeleteMany", args![k as u8, keys])
            .await
            .map_err(storage)?;
        Ok(())
    }
    async fn blob_list(&self, k: BlobKind) -> Result<Vec<[u8; 32]>, StoreError> {
        let ids = call("blobList", args![k as u8]).await.map_err(storage)?;
        Array::from(&ids)
            .iter()
            .map(|v| {
                let mut id = [0; 32];
                hex::decode_to_slice(v.as_string().ok_or_else(corrupt)?, &mut id)
                    .map_err(|_| corrupt())?;
                Ok(id)
            })
            .collect()
    }
}

/// A File/Blob is sliced in the worker. Only the current slice enters WASM memory.
pub struct Upload(pub JsValue, pub u64);

impl fsync_client::ScannedSource for Upload {
    fn sealer(&self) -> Option<fsync_chunk::StartSeal> {
        let size = js_sys::Reflect::get(&self.0, &"size".into())
            .ok()?
            .as_f64()?;
        let (cores, memory) = crate::drive::browser_capacity();
        if size < 128. * 1024. * 1024. || cores < 16. || memory? < 8. {
            return None;
        }
        Some(Box::new(|key, nonce, data| {
            // Start eagerly. Waiting for the Rust future to be polled would
            // serialize the workers when the writer drains them in order.
            let result = start(
                "sealChunk",
                args![bytes(key.expose_secret()), bytes(nonce), bytes(data)],
            )
            .map(wasm_bindgen_futures::JsFuture::from);
            Box::pin(async move { as_bytes(result.ok()?.await.ok()?).ok() })
        }))
    }

    fn next_block<'a>(
        &'a mut self,
        keys: Option<&'a [u8; 176]>,
    ) -> LocalFuture<'a, Result<fsync_client::ScannedBlock, HostError>> {
        Box::pin(async move {
            let invalid = || HostError::Other("Invalid file block".into());
            let block = fsync_chunk::chunker::SCAN_BLOCK;
            let key = keys.map_or(JsValue::UNDEFINED, |k| JsValue::from(bytes(k)));
            let raw = call(
                "scanBlock",
                args![
                    self.0.clone(),
                    self.1 as f64,
                    block as u32,
                    (fsync_chunk::consts::WINDOW - 1) as u32,
                    key
                ],
            )
            .await
            .map_err(|e| HostError::Other(message(e)))?;
            let pair = raw.dyn_into::<Array>().map_err(|_| invalid())?;
            let data = pair
                .get(0)
                .dyn_into::<Uint8Array>()
                .map_err(|_| invalid())?;
            if data.length() as usize > block {
                return Err(invalid());
            }
            let hints = pair.get(1);
            let candidates = if hints.is_undefined() {
                None
            } else {
                Some(
                    hints
                        .dyn_into::<js_sys::Uint32Array>()
                        .map_err(|_| invalid())?
                        .to_vec(),
                )
            };
            self.1 += u64::from(data.length());
            Ok(fsync_client::ScannedBlock {
                bytes: data.to_vec(),
                candidates,
            })
        })
    }
}

impl ByteSource for Upload {
    fn read<'a>(&'a mut self, dest: &'a mut [u8]) -> LocalFuture<'a, Result<usize, HostError>> {
        Box::pin(async move {
            let v = call(
                "slice",
                args![self.0.clone(), self.1 as f64, dest.len() as u32],
            )
            .await
            .map_err(|e| HostError::Other(message(e)))?;
            let chunk = v
                .dyn_into::<Uint8Array>()
                .map_err(|_| HostError::Other("file read failed".into()))?;
            let n = chunk.length() as usize;
            let out = dest
                .get_mut(..n)
                .ok_or_else(|| HostError::Other("file slice too long".into()))?;
            chunk.copy_to(out);
            self.1 += n as u64;
            Ok(n)
        })
    }
}

pub async fn receive(sink: &JsValue, data: &[u8]) -> Result<(), fsync_client::Error> {
    call("receive", args![sink.clone(), bytes(data)])
        .await
        .map_err(|e| HostError::Other(message(e)))?;
    Ok(())
}
