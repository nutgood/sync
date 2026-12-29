//! `TamperTransport` (client.md C-20.2): a [`Transport`] wrapper around the native
//! `ReqwestTransport` that records a call log, can take the device offline, and lets a
//! test rewrite server responses the way a malicious server would.
//!
//! Rules run synchronously inside the transport. Response rules see the real response
//! after the server processed the request; request rules can fail or answer a request
//! without sending it; gates pause one matching request until the test releases it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use fsync_client::{
    HttpRequest, HttpResponse, Method, RealtimeConnection, Transport, TransportError,
};
use fsync_client_native::{ReqwestTransport, WsConnection};
use fsync_proto::codec::{Decoder, Encode, Encoder, from_slice, split_seq};
use fsync_proto::ids::{HEAD_0, Head, SpaceId, batch_id};
use fsync_proto::log::{Batch, log_record_bytes, next_head, split_log_record};
use fsync_proto::realtime::{batches_body, message_bytes, split_message};
use futures::channel::oneshot;

use crate::calls::{self, Call, MethodKey};

/// What a response or realtime rule decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Deliver the (possibly edited) response; keep the rule.
    Keep,
    /// The caller sees `Broken` (the server already processed the request); keep the rule.
    Drop,
    /// Deliver the (possibly edited) response and remove the rule.
    Done,
}

/// What a request rule decided.
pub enum Pre {
    /// Send it.
    Forward,
    /// Do not send it; the caller sees this error ("definitely not delivered" for
    /// `Unavailable`).
    Fail(TransportError),
    /// Do not send it; the caller sees this response.
    Respond(HttpResponse),
}

/// Selects requests by method and path template (C-20.1 call templates).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matcher {
    method: Option<MethodKey>,
    template: &'static str,
    alternate: Option<&'static str>,
}

impl Matcher {
    /// `method` + template.
    pub fn new(method: Method, template: &'static str) -> Self {
        Matcher {
            method: Some(method.into()),
            template,
            alternate: None,
        }
    }

    /// One of the 40 calls.
    pub fn call(c: Call) -> Self {
        Matcher {
            method: Some(c.method),
            template: c.template,
            alternate: None,
        }
    }

    /// A signed append on either the staged or the compact route.
    pub fn append() -> Self {
        Self {
            alternate: Some(calls::COMMIT.template),
            ..Self::call(calls::LOG_APPEND)
        }
    }

    /// Any method on the template.
    pub fn any(template: &'static str) -> Self {
        Matcher {
            method: None,
            template,
            alternate: None,
        }
    }

    fn matches(&self, method: MethodKey, template: Option<&'static str>) -> bool {
        self.method.is_none_or(|m| m == method)
            && template.is_some_and(|t| t == self.template || Some(t) == self.alternate)
    }
}

type ResponseRule = Box<dyn FnMut(&HttpRequest, &mut HttpResponse) -> Action>;
type RequestRule = Box<dyn FnMut(&mut HttpRequest) -> Option<Pre>>;
type RtRule = Box<dyn FnMut(&mut Vec<u8>) -> Action>;

struct Gate {
    matcher: Matcher,
    arrived: Option<oneshot::Sender<()>>,
    release: oneshot::Receiver<()>,
}

/// Test side of a gate: [`GateHandle::arrived`] resolves when a matching request reaches
/// the transport; it waits until [`GateHandle::release`].
pub struct GateHandle {
    arrived: Option<oneshot::Receiver<()>>,
    release: Option<oneshot::Sender<()>>,
}

impl GateHandle {
    /// Waits until a matching request is held (20 s real-time limit).
    pub async fn arrived(&mut self) {
        let Some(rx) = self.arrived.take() else {
            return;
        };
        match tokio::time::timeout(std::time::Duration::from_secs(20), rx).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => panic!("gate dropped before a request arrived"),
            Err(_) => panic!("no matching request reached the gate within 20 s"),
        }
    }

    /// Lets the held request continue.
    pub fn release(&mut self) {
        if let Some(tx) = self.release.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for GateHandle {
    fn drop(&mut self) {
        self.release();
    }
}

/// The true log heads seen in unmodified server responses, per `(space, seq)`. Rules use
/// it to re-chain heads from a record's true predecessor (C-20.2).
#[derive(Clone, Default)]
pub struct HeadBook(Rc<RefCell<HashMap<(SpaceId, u64), Head>>>);

impl HeadBook {
    /// The true head at `seq` (`HEAD_0` at 0).
    pub fn get(&self, space: &SpaceId, seq: u64) -> Option<Head> {
        if seq == 0 {
            return Some(HEAD_0);
        }
        self.0.borrow().get(&(*space, seq)).copied()
    }

    fn record(&self, space: SpaceId, seq: u64, head: Head) {
        self.0.borrow_mut().insert((space, seq), head);
    }

    fn learn_log(&self, space: SpaceId, body: &[u8]) {
        let Ok(items) = split_seq(body) else {
            return;
        };
        for it in items {
            if let Ok((seq, head, b)) = split_log_record(it) {
                self.record(space, seq, head);
                if let Ok(batch) = from_slice::<Batch>(b)
                    && batch.seen_seq > 0
                {
                    self.record(space, batch.seen_seq, batch.seen_head);
                }
            }
        }
    }
}

/// Observed HTTP body traffic. Excludes headers, TLS and realtime frames.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Traffic {
    /// Network calls made, including retries.
    pub requests: u64,
    /// Request body bytes.
    pub sent: u64,
    /// Response body bytes before a simulated loss.
    pub received: u64,
    /// Calls to the shared reference protocol.
    pub references: u64,
    /// Signed reference mutation requests.
    pub commits: u64,
    /// Envelope publication requests, separate from signed mutations.
    pub deliveries: u64,
}

#[derive(Default)]
struct NetState {
    traffic: Cell<Traffic>,
    latency: Cell<std::time::Duration>,
    offline: Cell<bool>,
    offline_gen: Cell<u64>,
    offline_notify: tokio::sync::Notify,
    calls: RefCell<Vec<(MethodKey, &'static str)>>,
    other_calls: RefCell<Vec<(MethodKey, String)>>,
    next_id: Cell<u64>,
    response_rules: RefCell<Vec<(u64, Matcher, ResponseRule)>>,
    request_rules: RefCell<Vec<(u64, Matcher, RequestRule)>>,
    gates: RefCell<Vec<Gate>>,
    rt_in: RefCell<Vec<(u64, RtRule)>>,
    rt_out: RefCell<Vec<(u64, RtRule)>>,
    heads: HeadBook,
    /// Replaces the request origin (scheme + authority), for `421 wrong_region` tests.
    alias: RefCell<Option<(String, String)>>,
    /// Name used in traces.
    label: RefCell<String>,
}

/// Shared control of one device's network (C-20.1 `TestDevice::net`). Cheap to clone.
#[derive(Clone, Default)]
pub struct TamperHandle(Rc<NetState>);

/// Identifies an installed rule, for [`TamperHandle::remove`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleId(u64);

impl TamperHandle {
    fn id(&self) -> u64 {
        let n = self.0.next_id.get() + 1;
        self.0.next_id.set(n);
        n
    }

    /// Offline switch: every request fails with `Unavailable` and realtime connections
    /// close (C-20.2).
    pub fn set_offline(&self, offline: bool) {
        self.0.offline.set(offline);
        if offline {
            self.0.offline_gen.set(self.0.offline_gen.get() + 1);
            self.0.offline_notify.notify_waiters();
        }
    }

    /// Names this handle in traces (`FSYNC_E2E_TRACE`).
    pub fn set_label(&self, label: &str) {
        *self.0.label.borrow_mut() = label.to_string();
    }

    /// The trace label.
    pub fn label(&self) -> String {
        self.0.label.borrow().clone()
    }

    /// Whether the offline switch is on.
    pub fn is_offline(&self) -> bool {
        self.0.offline.get()
    }

    /// Set the additional simulated round trip on this device's HTTP transport.
    /// The delay is split between the request and response.
    pub fn set_round_trip(&self, latency: std::time::Duration) {
        self.0.latency.set(latency);
    }

    /// Drain the measured HTTP counters without retaining request bodies.
    pub fn take_traffic(&self) -> Traffic {
        self.0.traffic.take()
    }

    /// Every call made so far (one of the 40 templates).
    pub fn calls(&self) -> Vec<(MethodKey, &'static str)> {
        self.0.calls.borrow().clone()
    }

    /// Requests to paths outside the 40 calls.
    pub fn other_calls(&self) -> Vec<(MethodKey, String)> {
        self.0.other_calls.borrow().clone()
    }

    /// How many times `c` was called.
    pub fn count(&self, c: Call) -> usize {
        self.0
            .calls
            .borrow()
            .iter()
            .filter(|(m, t)| *m == c.method && *t == c.template)
            .count()
    }

    /// Clears the call log.
    pub fn clear_calls(&self) {
        self.0.calls.borrow_mut().clear();
        self.0.other_calls.borrow_mut().clear();
    }

    /// The true heads seen so far.
    pub fn heads(&self) -> HeadBook {
        self.0.heads.clone()
    }

    /// Edits matching responses (C-20.2 `on_http`).
    pub fn on_http(
        &self,
        m: Matcher,
        f: impl FnMut(&HttpRequest, &mut HttpResponse) -> Action + 'static,
    ) -> RuleId {
        let id = self.id();
        self.0
            .response_rules
            .borrow_mut()
            .push((id, m, Box::new(f)));
        RuleId(id)
    }

    /// Intercepts matching requests before they are sent; `None` leaves the rule in place
    /// and forwards, `Some(_)` acts and removes the rule unless it is `Forward`.
    pub fn on_request(
        &self,
        m: Matcher,
        f: impl FnMut(&mut HttpRequest) -> Option<Pre> + 'static,
    ) -> RuleId {
        let id = self.id();
        self.0.request_rules.borrow_mut().push((id, m, Box::new(f)));
        RuleId(id)
    }

    /// Edits inbound realtime frames (C-20.2 `on_rt_in`).
    pub fn on_rt_in(&self, f: impl FnMut(&mut Vec<u8>) -> Action + 'static) -> RuleId {
        let id = self.id();
        self.0.rt_in.borrow_mut().push((id, Box::new(f)));
        RuleId(id)
    }

    /// Edits outbound realtime frames (C-20.2 `on_rt_out`).
    pub fn on_rt_out(&self, f: impl FnMut(&mut Vec<u8>) -> Action + 'static) -> RuleId {
        let id = self.id();
        self.0.rt_out.borrow_mut().push((id, Box::new(f)));
        RuleId(id)
    }

    /// Holds the next matching request until the returned handle releases it.
    pub fn hold(&self, m: Matcher) -> GateHandle {
        let (atx, arx) = oneshot::channel();
        let (rtx, rrx) = oneshot::channel();
        self.0.gates.borrow_mut().push(Gate {
            matcher: m,
            arrived: Some(atx),
            release: rrx,
        });
        GateHandle {
            arrived: Some(arx),
            release: Some(rtx),
        }
    }

    /// Removes one rule.
    pub fn remove(&self, id: RuleId) {
        self.0.response_rules.borrow_mut().retain(|r| r.0 != id.0);
        self.0.request_rules.borrow_mut().retain(|r| r.0 != id.0);
        self.0.rt_in.borrow_mut().retain(|r| r.0 != id.0);
        self.0.rt_out.borrow_mut().retain(|r| r.0 != id.0);
    }

    /// Removes every rule and gate.
    pub fn clear_rules(&self) {
        self.0.response_rules.borrow_mut().clear();
        self.0.request_rules.borrow_mut().clear();
        self.0.rt_in.borrow_mut().clear();
        self.0.rt_out.borrow_mut().clear();
        self.0.gates.borrow_mut().clear();
    }

    /// Rewrites every request whose origin is `from` to `to` (an alias of the same server).
    pub fn set_alias(&self, from: &str, to: &str) {
        *self.0.alias.borrow_mut() = Some((from.to_string(), to.to_string()));
    }

    fn template(method: MethodKey, url: &str) -> Option<&'static str> {
        let path = calls::url_path(url);
        // Extension routes are deliberately outside the core conformance
        // suite's fixed call list. Allow fault injection by exact route.
        if method == MethodKey::Post {
            if let Some(key) = path
                .strip_prefix("/v1/spaces/")
                .and_then(|s| s.strip_suffix("/chunks/read-batch"))
                && !key.is_empty()
                && !key.contains('/')
            {
                return Some("/v1/spaces/{space_id}/chunks/read-batch");
            }
            for route in [
                "/v1/references/commit",
                "/v1/references/commit-batch",
                "/v1/references/withdraw-link",
                "/v1/references/history",
                "/v1/references/deliver",
                "/v1/references/deliver-batch",
                "/v1/references/deliver-links",
                "/v1/references/follow",
                "/v1/references/query",
                "/v1/references/compact",
                "/v1/references/acknowledge",
                "/v1/references/inspect",
                "/v1/references/archive",
                "/v1/references/attest",
                "/v1/references/current",
                "/v1/references/fetch",
                "/v1/references/locate",
            ] {
                if path == route {
                    return Some(route);
                }
            }
        }
        calls::template_of(method, path)
    }

    fn log_call(&self, method: MethodKey, url: &str) {
        match Self::template(method, url) {
            Some(t) => self.0.calls.borrow_mut().push((method, t)),
            None => self
                .0
                .other_calls
                .borrow_mut()
                .push((method, calls::url_path(url).to_string())),
        }
    }

    fn apply_request_rules(&self, req: &mut HttpRequest) -> Pre {
        let method: MethodKey = req.method.into();
        let t = Self::template(method, &req.url);
        let mut rules = std::mem::take(&mut *self.0.request_rules.borrow_mut());
        let mut out = Pre::Forward;
        let mut i = 0;
        while i < rules.len() {
            if rules[i].1.matches(method, t)
                && let Some(p) = (rules[i].2)(req)
            {
                match p {
                    Pre::Forward => {}
                    other => {
                        let _ = rules.remove(i);
                        out = other;
                        break;
                    }
                }
            }
            i += 1;
        }
        let mut cur = self.0.request_rules.borrow_mut();
        rules.append(&mut cur);
        *cur = rules;
        out
    }

    fn apply_response_rules(&self, req: &HttpRequest, resp: &mut HttpResponse) -> Action {
        let method: MethodKey = req.method.into();
        let t = Self::template(method, &req.url);
        let mut rules = std::mem::take(&mut *self.0.response_rules.borrow_mut());
        let mut result = Action::Keep;
        rules.retain_mut(|(_, m, f)| {
            if !m.matches(method, t) {
                return true;
            }
            match f(req, resp) {
                Action::Keep => true,
                Action::Drop => {
                    result = Action::Drop;
                    true
                }
                Action::Done => false,
            }
        });
        let mut cur = self.0.response_rules.borrow_mut();
        rules.append(&mut cur);
        *cur = rules;
        result
    }

    fn apply_rt(&self, which: &RefCell<Vec<(u64, RtRule)>>, frame: &mut Vec<u8>) -> Action {
        let mut rules = std::mem::take(&mut *which.borrow_mut());
        let mut result = Action::Keep;
        rules.retain_mut(|(_, f)| match f(frame) {
            Action::Keep => true,
            Action::Drop => {
                result = Action::Drop;
                true
            }
            Action::Done => false,
        });
        let mut cur = which.borrow_mut();
        rules.append(&mut cur);
        *cur = rules;
        result
    }

    fn take_gate(&self, method: MethodKey, url: &str) -> Option<Gate> {
        let t = Self::template(method, url);
        let mut g = self.0.gates.borrow_mut();
        let i = g.iter().position(|x| x.matcher.matches(method, t))?;
        Some(g.remove(i))
    }

    fn learn(&self, req: &HttpRequest, resp: &HttpResponse) {
        if resp.status != 200 {
            return;
        }
        let method: MethodKey = req.method.into();
        if Self::template(method, &req.url) == Some(calls::LOG_GET.template)
            && let Some(s) = space_of(&req.url)
        {
            self.0.heads.learn_log(s, &resp.body);
        }
        if Matcher::append().matches(method, Self::template(method, &req.url))
            && let Some(s) = space_of(&req.url)
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body)
            && let (Some(seq), Some(head)) = (v["seq"].as_u64(), v["head"].as_str())
            && let Some(h) = decode_hex32(head)
        {
            self.0.heads.record(s, seq, Head(h));
        }
    }

    async fn wait_offline(&self) {
        loop {
            let n = self.0.offline_notify.notified();
            if self.0.offline.get() {
                return;
            }
            n.await;
        }
    }
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    let v = hex::decode(s).ok()?;
    v.try_into().ok()
}

/// Whether `FSYNC_E2E_TRACE` is set: every request is printed to stderr.
pub fn trace() -> bool {
    std::env::var_os("FSYNC_E2E_TRACE").is_some()
}

/// The space ID in a `/v1/spaces/{space_id}/...` URL.
pub fn space_of(url: &str) -> Option<SpaceId> {
    let p = calls::url_path(url);
    let rest = p.strip_prefix("/v1/spaces/")?;
    let id = rest.split(['/', '?']).next()?;
    SpaceId::from_hex(id)
}

/// The integer query parameter `name` of `url`.
pub fn query_u64(url: &str, name: &str) -> Option<u64> {
    let q = url.split_once('?')?.1;
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .and_then(|(_, v)| v.parse().ok())
}

/// The C-20.2 transport wrapper.
pub struct TamperTransport {
    inner: ReqwestTransport,
    handle: TamperHandle,
}

impl TamperTransport {
    /// Wraps a fresh `ReqwestTransport`.
    pub fn new(handle: TamperHandle) -> Self {
        let inner = match ReqwestTransport::new() {
            Ok(t) => t,
            Err(e) => panic!("ReqwestTransport: {e}"),
        };
        TamperTransport { inner, handle }
    }
}

impl Transport for TamperTransport {
    fn offline_hint(&self) -> bool {
        self.handle.is_offline()
    }

    async fn http(&self, mut req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let h = &self.handle;
        let alias = h.0.alias.borrow().clone();
        if let Some((from, to)) = alias
            && let Some(rest) = req.url.strip_prefix(&from)
        {
            req.url = format!("{to}{rest}");
        }
        let method: MethodKey = req.method.into();
        if let Some(mut g) = h.take_gate(method, &req.url) {
            if let Some(tx) = g.arrived.take() {
                let _ = tx.send(());
            }
            let _ = (&mut g.release).await;
        }
        if h.is_offline() {
            return Err(TransportError::Unavailable("offline (test switch)".into()));
        }
        match h.apply_request_rules(&mut req) {
            Pre::Forward => {}
            Pre::Fail(e) => {
                h.log_call(method, &req.url);
                return Err(e);
            }
            Pre::Respond(r) => {
                h.log_call(method, &req.url);
                return Ok(r);
            }
        }
        h.log_call(method, &req.url);
        let latency = h.0.latency.get();
        let path = calls::url_path(&req.url);
        let mut sample = h.0.traffic.get();
        sample.requests += 1;
        sample.sent += req.body.len() as u64;
        sample.references += u64::from(path.starts_with("/v1/references/"));
        sample.commits += u64::from(matches!(
            path,
            "/v1/references/commit" | "/v1/references/commit-batch"
        ));
        sample.deliveries += u64::from(matches!(
            path,
            "/v1/references/deliver"
                | "/v1/references/deliver-batch"
                | "/v1/references/deliver-links"
        ));
        h.0.traffic.set(sample);
        if !latency.is_zero() {
            tokio::time::sleep(latency / 2).await;
        }
        let r = self.inner.http(req.clone_req()).await;
        if !latency.is_zero() {
            tokio::time::sleep(latency - latency / 2).await;
        }
        if let Ok(response) = &r {
            let mut sample = h.0.traffic.get();
            sample.received += response.body.len() as u64;
            h.0.traffic.set(sample);
        }
        if trace() {
            let path = calls::url_path(&req.url);
            match &r {
                Ok(resp) if resp.status >= 400 => eprintln!(
                    "[net {}] {:?} {path} -> {} {}",
                    h.label(),
                    req.method,
                    resp.status,
                    String::from_utf8_lossy(&resp.body[..resp.body.len().min(300)])
                ),
                Ok(resp) => eprintln!(
                    "[net {}] {:?} {path} -> {}",
                    h.label(),
                    req.method,
                    resp.status
                ),
                Err(e) => eprintln!("[net {}] {:?} {path} -> {e}", h.label(), req.method),
            }
        }
        let mut resp = r?;
        h.learn(&req, &resp);
        match h.apply_response_rules(&req, &mut resp) {
            Action::Drop => Err(TransportError::Broken(
                "response dropped by a test rule".into(),
            )),
            _ => Ok(resp),
        }
    }

    type Realtime = TamperRealtime;

    async fn connect_realtime(&self, url: &str) -> Result<TamperRealtime, TransportError> {
        let h = &self.handle;
        let mut url = url.to_string();
        let alias = h.0.alias.borrow().clone();
        if let Some((from, to)) = alias {
            let wf = from.replacen("http", "ws", 1);
            let wt = to.replacen("http", "ws", 1);
            if let Some(rest) = url.strip_prefix(&wf) {
                url = format!("{wt}{rest}");
            }
        }
        if h.is_offline() {
            return Err(TransportError::Unavailable("offline (test switch)".into()));
        }
        h.0.calls
            .borrow_mut()
            .push((calls::REALTIME.method, calls::REALTIME.template));
        let conn = self.inner.connect_realtime(&url).await?;
        Ok(TamperRealtime {
            conn,
            handle: h.clone(),
            gen_at_open: h.0.offline_gen.get(),
        })
    }
}

trait CloneReq {
    fn clone_req(&self) -> HttpRequest;
}

impl CloneReq for HttpRequest {
    fn clone_req(&self) -> HttpRequest {
        HttpRequest {
            method: self.method,
            url: self.url.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
            timeout_ms: self.timeout_ms,
        }
    }
}

/// A realtime connection with the offline switch and frame rules.
pub struct TamperRealtime {
    conn: WsConnection,
    handle: TamperHandle,
    gen_at_open: u64,
}

impl TamperRealtime {
    fn dead(&self) -> bool {
        self.handle.is_offline() || self.handle.0.offline_gen.get() != self.gen_at_open
    }
}

impl RealtimeConnection for TamperRealtime {
    async fn send(&self, mut frame: Vec<u8>) -> Result<(), TransportError> {
        if self.dead() {
            self.conn.close().await;
            return Err(TransportError::Broken("offline (test switch)".into()));
        }
        if trace() {
            eprintln!("[rt-> {}] {}", self.handle.label(), describe_frame(&frame));
        }
        match self.handle.apply_rt(&self.handle.0.rt_out, &mut frame) {
            Action::Drop => Ok(()),
            _ => self.conn.send(frame).await,
        }
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        loop {
            if self.dead() {
                self.conn.close().await;
                return Err(TransportError::Broken("offline (test switch)".into()));
            }
            let r = tokio::select! {
                r = self.conn.recv() => r,
                _ = self.handle.wait_offline() => {
                    self.conn.close().await;
                    return Err(TransportError::Broken("offline (test switch)".into()));
                }
            };
            let Some(mut frame) = r? else {
                return Ok(None);
            };
            learn_rt(&self.handle.0.heads, &frame);
            if trace() {
                eprintln!("[rt<- {}] {}", self.handle.label(), describe_frame(&frame));
            }
            match self.handle.apply_rt(&self.handle.0.rt_in, &mut frame) {
                Action::Drop => continue,
                _ => return Ok(Some(frame)),
            }
        }
    }

    async fn close(&self) {
        self.conn.close().await;
    }
}

/// A one-line description of a realtime frame, for tracing.
pub fn describe_frame(frame: &[u8]) -> String {
    match from_slice::<fsync_proto::realtime::Message>(frame) {
        Ok(m) => {
            let mut s = format!("{:?}", m.frame);
            let mut end = s.len().min(400);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
            format!("#{} {s}", m.id)
        }
        Err(e) => format!("undecodable ({e})"),
    }
}

fn learn_rt(heads: &HeadBook, frame: &[u8]) {
    let Ok((ty, _, body)) = split_message(frame) else {
        return;
    };
    if ty != "BATCHES" {
        return;
    }
    if let Ok((space, recs)) = decode_batches_body(body) {
        for r in recs {
            heads.record(space, r.seq, r.head);
        }
    }
}

// ------------------------------------------------------------------ tamper helpers

/// A log record with its batch kept as raw bytes, so a test can also produce
/// non-canonical encodings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawRecord {
    /// Position.
    pub seq: u64,
    /// Head at `seq`.
    pub head: Head,
    /// Batch bytes.
    pub batch: Vec<u8>,
}

impl RawRecord {
    /// Decodes the batch (panics on undecodable bytes: tests edit genuine batches).
    pub fn decode(&self) -> Batch {
        match from_slice::<Batch>(&self.batch) {
            Ok(b) => b,
            Err(e) => panic!("undecodable batch in a test rule: {e}"),
        }
    }

    /// Replaces the batch with `b` re-encoded canonically (signature and root kept).
    pub fn set(&mut self, b: &Batch) {
        self.batch = b.to_cbor();
    }
}

/// Parses a `GET .../log` body.
pub fn parse_log(body: &[u8]) -> Vec<RawRecord> {
    let items = match split_seq(body) {
        Ok(i) => i,
        Err(e) => panic!("log body is not a CBOR sequence: {e}"),
    };
    items
        .into_iter()
        .map(|it| match split_log_record(it) {
            Ok((seq, head, b)) => RawRecord {
                seq,
                head,
                batch: b.to_vec(),
            },
            Err(e) => panic!("bad log record: {e}"),
        })
        .collect()
}

/// Encodes records as a `GET .../log` body.
pub fn encode_log(recs: &[RawRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in recs {
        out.extend(log_record_bytes(r.seq, &r.head, &r.batch));
    }
    out
}

/// Renumbers `recs` from `first_seq` and recomputes every head from `prev`, as a malicious
/// server presenting a self-consistent log would (C-20.2).
pub fn rechain(recs: &mut [RawRecord], first_seq: u64, prev: Head) {
    let mut h = prev;
    for (i, r) in recs.iter_mut().enumerate() {
        r.seq = first_seq + i as u64;
        h = next_head(&h, &batch_id(&r.batch));
        r.head = h;
    }
}

/// C-20.2 `mutate_log_records`: decodes a `GET .../log` response, lets `f` edit the
/// records, then renumbers and re-chains every head from the first record's true
/// predecessor (`after` of the request; its head from `heads`). Empty responses are left
/// alone unless `f` adds records.
pub fn mutate_log_records(
    heads: &HeadBook,
    req: &HttpRequest,
    resp: &mut HttpResponse,
    f: impl FnOnce(&mut Vec<RawRecord>),
) {
    if resp.status != 200 {
        return;
    }
    let Some(space) = space_of(&req.url) else {
        return;
    };
    let after = query_u64(&req.url, "after").unwrap_or(0);
    let mut recs = parse_log(&resp.body);
    f(&mut recs);
    let Some(prev) = heads.get(&space, after) else {
        panic!("mutate_log_records: the true head at seq {after} is unknown");
    };
    rechain(&mut recs, after + 1, prev);
    resp.body = encode_log(&recs);
}

/// Like [`mutate_log_records`] but without renumbering or re-chaining (T-03).
pub fn mutate_log_records_raw(resp: &mut HttpResponse, f: impl FnOnce(&mut Vec<RawRecord>)) {
    if resp.status != 200 {
        return;
    }
    let mut recs = parse_log(&resp.body);
    f(&mut recs);
    resp.body = encode_log(&recs);
}

/// C-20.2 `rebuild_merkle_and_keep_sig`: after editing ops, recomputes the batch's Merkle
/// root so the batch decodes, but keeps the (now invalid) signature.
pub fn rebuild_merkle_and_keep_sig(b: &mut Batch) {
    b.set_root();
}

/// Splits a CBOR-sequence body of raw entries (`GET .../keyring`, `GET .../chain`).
pub fn parse_entries(body: &[u8]) -> Vec<Vec<u8>> {
    match split_seq(body) {
        Ok(v) => v.into_iter().map(<[u8]>::to_vec).collect(),
        Err(e) => panic!("entries body is not a CBOR sequence: {e}"),
    }
}

/// C-20.2 `mutate_keyring_entries`: edits the raw entries of a keyring response.
pub fn mutate_keyring_entries(resp: &mut HttpResponse, f: impl FnOnce(&mut Vec<Vec<u8>>)) {
    if resp.status != 200 {
        return;
    }
    let mut e = parse_entries(&resp.body);
    f(&mut e);
    resp.body = e.concat();
}

/// C-20.2 `mutate_chain_entries`: edits the raw entries of an account chain response.
pub fn mutate_chain_entries(resp: &mut HttpResponse, f: impl FnOnce(&mut Vec<Vec<u8>>)) {
    mutate_keyring_entries(resp, f)
}

fn decode_batches_body(
    body: &[u8],
) -> Result<(SpaceId, Vec<RawRecord>), fsync_proto::codec::DecodeError> {
    // `{records: [* LogRecord], space_id}` (E-13.2), decoded loosely so the raw batch
    // bytes are kept.
    let mut d = Decoder::new(body);
    let n = d.map()?;
    let mut recs = Vec::new();
    let mut space = None;
    for _ in 0..n {
        match d.text()? {
            "records" => {
                let k = d.array()?;
                for _ in 0..k {
                    let (seq, head, b) = split_log_record(d.raw()?)?;
                    recs.push(RawRecord {
                        seq,
                        head,
                        batch: b.to_vec(),
                    });
                }
            }
            "space_id" => space = Some(d.decode::<SpaceId>()?),
            _ => d.skip()?,
        }
    }
    let space = space.ok_or(fsync_proto::codec::DecodeError::Invalid(
        "BATCHES without space_id",
    ))?;
    Ok((space, recs))
}

/// C-20.2 `mutate_rt_batches`: edits the records of a realtime `BATCHES` push and
/// re-chains from the first record's true predecessor. Returns whether the frame was a
/// `BATCHES` push.
pub fn mutate_rt_batches(
    heads: &HeadBook,
    frame: &mut Vec<u8>,
    f: impl FnOnce(&mut Vec<RawRecord>),
) -> bool {
    let Ok((ty, id, body)) = split_message(frame) else {
        return false;
    };
    if ty != "BATCHES" {
        return false;
    }
    let Ok((space, mut recs)) = decode_batches_body(body) else {
        return false;
    };
    let Some(first) = recs.first().map(|r| r.seq) else {
        return false;
    };
    let Some(prev) = heads.get(&space, first - 1) else {
        panic!(
            "mutate_rt_batches: the true head at seq {} is unknown",
            first - 1
        );
    };
    f(&mut recs);
    rechain(&mut recs, first, prev);
    let triples: Vec<(u64, Head, &[u8])> = recs
        .iter()
        .map(|r| (r.seq, r.head, r.batch.as_slice()))
        .collect();
    let body = batches_body(&space, &triples);
    *frame = message_bytes("BATCHES", id, &body);
    true
}

/// Re-encodes a canonical CBOR item with its first unsigned integer of value `v` written
/// in a longer, non-minimal form (encoding.md E-2 forbids it; T-16).
pub fn non_minimal_uint(item: &[u8], key: &str) -> Vec<u8> {
    // Find `text(key)` followed by an unsigned integer and widen the integer by one size.
    let mut e = Encoder::new();
    e.text(key);
    let pat = e.into_vec();
    let Some(pos) = item.windows(pat.len()).position(|w| w == pat.as_slice()) else {
        panic!("key {key:?} not found");
    };
    let at = pos + pat.len();
    let ib = item[at];
    assert_eq!(ib >> 5, 0, "value of {key:?} is not an unsigned integer");
    let (val, len) = match ib & 0x1f {
        n @ 0..=23 => (u64::from(n), 1),
        24 => (u64::from(item[at + 1]), 2),
        25 => (
            u64::from(u16::from_be_bytes([item[at + 1], item[at + 2]])),
            3,
        ),
        26 => (
            u64::from(u32::from_be_bytes([
                item[at + 1],
                item[at + 2],
                item[at + 3],
                item[at + 4],
            ])),
            5,
        ),
        _ => panic!("value too wide to widen"),
    };
    let widened: Vec<u8> = match len {
        1 => vec![0x18, val as u8],
        2 => {
            let mut v = vec![0x19];
            v.extend((val as u16).to_be_bytes());
            v
        }
        3 => {
            let mut v = vec![0x1a];
            v.extend((val as u32).to_be_bytes());
            v
        }
        _ => {
            let mut v = vec![0x1b];
            v.extend(val.to_be_bytes());
            v
        }
    };
    let mut out = item[..at].to_vec();
    out.extend(widened);
    out.extend(&item[at + len..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracing_truncates_only_at_a_character_boundary() {
        use fsync_proto::realtime::{Frame, Message, Notify};
        for pad in 0..4 {
            let frame = Frame::Notify(Notify {
                r#ref: "x".repeat(pad),
                kind: "🛶".repeat(180),
            });
            let bytes = Message::new(0, frame).to_cbor();
            let description = describe_frame(&bytes);
            assert!(description.starts_with("#0 Notify"), "{description}");
            assert!((400..=403).contains(&description.len()));
        }
    }

    #[test]
    fn query_and_space() {
        let s = "00112233445566778899aabbccddeeff";
        let u = format!("http://h:1/v1/spaces/{s}/log?after=7&limit=100");
        assert_eq!(query_u64(&u, "after"), Some(7));
        assert_eq!(query_u64(&u, "limit"), Some(100));
        assert_eq!(query_u64(&u, "wait"), None);
        assert_eq!(space_of(&u).map(|x| x.to_hex()), Some(s.to_string()));
        assert_eq!(space_of("http://h/v1/spaces"), None);
        assert_eq!(space_of("http://h/v1/spaces/zz/log"), None);
    }

    /// encoding.md E-2: the widened integer decodes to nothing canonical.
    #[test]
    fn widen_uint() {
        let mut e = Encoder::new();
        e.map(1);
        e.text("device_seq");
        e.u64(5);
        let v = e.into_vec();
        let w = non_minimal_uint(&v, "device_seq");
        assert_eq!(w.len(), v.len() + 1);
        let mut d = Decoder::new(&w);
        assert_eq!(d.map().unwrap(), 1);
        assert_eq!(d.text().unwrap(), "device_seq");
        assert!(d.u64().is_err(), "non-minimal integer must be rejected");
    }

    /// C-20.2: re-chaining recomputes every head from the predecessor.
    #[test]
    fn rechain_heads() {
        let mut recs = vec![
            RawRecord {
                seq: 9,
                head: HEAD_0,
                batch: vec![0xa0],
            },
            RawRecord {
                seq: 9,
                head: HEAD_0,
                batch: vec![0x80],
            },
        ];
        rechain(&mut recs, 3, HEAD_0);
        assert_eq!(recs[0].seq, 3);
        assert_eq!(recs[1].seq, 4);
        let h1 = next_head(&HEAD_0, &batch_id(&[0xa0]));
        assert_eq!(recs[0].head, h1);
        assert_eq!(recs[1].head, next_head(&h1, &batch_id(&[0x80])));
        let enc = encode_log(&recs);
        assert_eq!(parse_log(&enc), recs);
    }
}

// ------------------------------------------------------------------ consistent forked views

/// An edit of the true log, addressed by true `seq` (C-20.4 manipulations).
pub enum Edit {
    /// Swap two records.
    Swap(u64, u64),
    /// Drop a record (the log is presented without it).
    Drop(u64),
    /// Insert a batch after the record at this seq (0 = at the start).
    InsertAfter(u64, Vec<u8>),
    /// Replace a record's batch bytes.
    Rewrite(u64, BatchRewrite),
}

/// A function from a true batch's bytes to the bytes served instead.
pub type BatchRewrite = Box<dyn Fn(&[u8]) -> Vec<u8>>;

struct ForkState {
    space: SpaceId,
    from: u64,
    edits: Vec<Edit>,
    /// True records with `seq >= from`, by true seq.
    truth: std::collections::BTreeMap<u64, Vec<u8>>,
    /// The served records with `seq >= from` (renumbered, re-chained), rebuilt on demand.
    served: Vec<RawRecord>,
    heads: HeadBook,
    enabled: bool,
}

impl ForkState {
    /// Rebuilds the served window from the true records `from..=upto` (contiguous).
    fn rebuild(&mut self, upto: u64) -> bool {
        let mut recs = Vec::new();
        for s in self.from..=upto {
            match self.truth.get(&s) {
                Some(b) => recs.push(RawRecord {
                    seq: s,
                    head: HEAD_0,
                    batch: b.clone(),
                }),
                None => return false,
            }
        }
        for e in &self.edits {
            match e {
                Edit::Swap(a, b) => {
                    let ia = recs.iter().position(|r| r.seq == *a);
                    let ib = recs.iter().position(|r| r.seq == *b);
                    if let (Some(x), Some(y)) = (ia, ib) {
                        recs.swap(x, y);
                    }
                }
                Edit::Drop(a) => recs.retain(|r| r.seq != *a),
                Edit::InsertAfter(a, bytes) => {
                    let at = if *a < self.from {
                        Some(0)
                    } else {
                        recs.iter().position(|r| r.seq == *a).map(|i| i + 1)
                    };
                    if let Some(i) = at {
                        recs.insert(
                            i,
                            RawRecord {
                                seq: u64::MAX,
                                head: HEAD_0,
                                batch: bytes.clone(),
                            },
                        );
                    }
                }
                Edit::Rewrite(a, f) => {
                    for r in recs.iter_mut().filter(|r| r.seq == *a) {
                        r.batch = f(&r.batch);
                    }
                }
            }
        }
        let Some(prev) = self.heads.get(&self.space, self.from - 1) else {
            return false;
        };
        rechain(&mut recs, self.from, prev);
        self.served = recs;
        true
    }

    fn served_at(&self, seq: u64) -> Option<&RawRecord> {
        self.served.iter().find(|r| r.seq == seq)
    }
}

/// A consistent manipulated view of one space's log for one device (C-20.4): the log
/// responses and the space summary are rewritten together so that the device sees a
/// self-consistent log built from the true records with `edits` applied from true seq
/// `from` on, as a malicious server presenting a fork would.
#[derive(Clone)]
pub struct ForkView(Rc<RefCell<ForkState>>);

impl ForkView {
    /// Installs the view on `net` for `space`, editing from true seq `from` (>= 1).
    pub fn install(net: &TamperHandle, space: SpaceId, from: u64, edits: Vec<Edit>) -> ForkView {
        let st = Rc::new(RefCell::new(ForkState {
            space,
            from: from.max(1),
            edits,
            truth: Default::default(),
            served: Vec::new(),
            heads: net.heads(),
            enabled: true,
        }));
        let v = ForkView(st);
        let v1 = v.clone();
        net.on_http(Matcher::call(calls::LOG_GET), move |req, resp| {
            v1.on_log(req, resp);
            Action::Keep
        });
        let v2 = v.clone();
        net.on_http(Matcher::call(calls::SPACE_GET), move |req, resp| {
            v2.on_summary(req, resp);
            Action::Keep
        });
        v
    }

    /// Stops manipulating (later responses are the server's).
    pub fn disable(&self) {
        self.0.borrow_mut().enabled = false;
    }

    /// The served head at `seq`, if the view has served it.
    pub fn served_head(&self, seq: u64) -> Option<Head> {
        self.0.borrow().served_at(seq).map(|r| r.head)
    }

    fn on_log(&self, req: &HttpRequest, resp: &mut HttpResponse) {
        let mut st = self.0.borrow_mut();
        if !st.enabled || resp.status != 200 || space_of(&req.url) != Some(st.space) {
            return;
        }
        let after = query_u64(&req.url, "after").unwrap_or(0);
        let recs = parse_log(&resp.body);
        let from = st.from;
        let mut max_true = after;
        for r in &recs {
            max_true = max_true.max(r.seq);
            if r.seq >= from {
                st.truth.insert(r.seq, r.batch.clone());
            }
        }
        let upto = st.truth.keys().next_back().copied().unwrap_or(from - 1);
        if upto >= from && !st.rebuild(upto) {
            return;
        }
        let mut out: Vec<RawRecord> = recs.into_iter().filter(|r| r.seq < from).collect();
        out.extend(st.served.iter().filter(|r| r.seq > after).cloned());
        resp.body = encode_log(&out);
    }

    fn on_summary(&self, req: &HttpRequest, resp: &mut HttpResponse) {
        let mut st = self.0.borrow_mut();
        if !st.enabled || resp.status != 200 || space_of(&req.url) != Some(st.space) {
            return;
        }
        let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body) else {
            return;
        };
        let Some(seq) = v["seq"].as_u64() else {
            return;
        };
        if seq < st.from {
            return;
        }
        // Only when every true record up to `seq` is known can the served position be
        // computed; otherwise the summary is left as is (the device fetches the log).
        if !(st.from..=seq).all(|s| st.truth.contains_key(&s)) || !st.rebuild(seq) {
            return;
        }
        let Some(last) = st.served.last().cloned() else {
            return;
        };
        v["seq"] = serde_json::json!(last.seq);
        v["head"] = serde_json::json!(last.head.to_hex());
        resp.body = serde_json::to_vec(&v).unwrap_or_default();
    }
}

// ------------------------------------------------------------------ leaking server

#[derive(Default)]
struct LeakState {
    keyring: std::collections::BTreeMap<u32, Vec<u8>>,
    log: std::collections::BTreeMap<u64, RawRecord>,
    summary: Option<serde_json::Value>,
    cbor_headers: Vec<(String, String)>,
    json_headers: Vec<(String, String)>,
}

/// A server that leaks one space to a device that is no longer authorized (spec 2.3: the
/// server is not trusted to enforce removal). `record` captures the genuine keyring
/// entries, log records and summary an authorized observer is served; `serve` hands them
/// to another device as if it were still a member (`GET /v1/spaces`, `GET
/// /v1/spaces/{id}`, `.../keyring`, `.../log`), so the test checks that keys, not access
/// control, keep new content from it.
#[derive(Clone, Default)]
pub struct Leak(Rc<RefCell<LeakState>>);

impl Leak {
    /// Captures what `observer` is served for `space`.
    pub fn record(observer: &TamperHandle, space: SpaceId) -> Leak {
        let leak = Leak::default();
        let l = leak.clone();
        observer.on_http(Matcher::call(calls::KEYRING_GET), move |req, resp| {
            if resp.status == 200 && space_of(&req.url) == Some(space) {
                let mut st = l.0.borrow_mut();
                st.cbor_headers = resp.headers.clone();
                for e in split_seq(&resp.body).unwrap_or_default() {
                    if let Ok(k) = from_slice::<fsync_proto::keyring::KeyringEntry>(e) {
                        st.keyring.insert(k.n, e.to_vec());
                    }
                }
            }
            Action::Keep
        });
        let l = leak.clone();
        observer.on_http(Matcher::call(calls::LOG_GET), move |req, resp| {
            if resp.status == 200 && space_of(&req.url) == Some(space) {
                let mut st = l.0.borrow_mut();
                st.cbor_headers = resp.headers.clone();
                for r in parse_log(&resp.body) {
                    st.log.insert(r.seq, r);
                }
            }
            Action::Keep
        });
        let l = leak.clone();
        observer.on_http(Matcher::call(calls::SPACE_GET), move |req, resp| {
            if resp.status == 200
                && space_of(&req.url) == Some(space)
                && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body)
            {
                let mut st = l.0.borrow_mut();
                st.json_headers = resp.headers.clone();
                st.summary = Some(v);
            }
            Action::Keep
        });
        leak
    }

    /// Number of keyring entries captured.
    pub fn keyring_len(&self) -> usize {
        self.0.borrow().keyring.len()
    }

    /// The captured keyring entries with index `>= from`, decoded.
    pub fn entries_from(&self, from: u32) -> Vec<fsync_proto::keyring::KeyringEntry> {
        self.0
            .borrow()
            .keyring
            .range(from..)
            .filter_map(|(_, e)| from_slice(e).ok())
            .collect()
    }

    /// The highest log seq captured.
    pub fn last_seq(&self) -> u64 {
        self.0.borrow().log.keys().next_back().copied().unwrap_or(0)
    }

    /// Serves the captured space to `victim` in place of the server's refusals.
    pub fn serve(&self, victim: &TamperHandle, space: SpaceId) {
        let l = self.clone();
        victim.on_http(Matcher::call(calls::SPACE_LIST), move |_, resp| {
            let st = l.0.borrow();
            let Some(sum) = st.summary.clone() else {
                return Action::Keep;
            };
            let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&resp.body) else {
                return Action::Keep;
            };
            if let Some(items) = v["items"].as_array_mut()
                && !items.iter().any(|i| i["space_id"] == sum["space_id"])
            {
                items.push(sum);
                resp.body = serde_json::to_vec(&v).unwrap_or_default();
            }
            Action::Keep
        });
        let l = self.clone();
        victim.on_http(Matcher::call(calls::SPACE_GET), move |req, resp| {
            let st = l.0.borrow();
            if space_of(&req.url) == Some(space)
                && let Some(sum) = &st.summary
            {
                resp.status = 200;
                resp.headers = st.json_headers.clone();
                resp.body = serde_json::to_vec(sum).unwrap_or_default();
            }
            Action::Keep
        });
        let l = self.clone();
        victim.on_http(Matcher::call(calls::KEYRING_GET), move |req, resp| {
            let st = l.0.borrow();
            if space_of(&req.url) == Some(space) && !st.keyring.is_empty() {
                let start = query_u64(&req.url, "after").map_or(0, |a| a + 1);
                let start = u32::try_from(start).unwrap_or(u32::MAX);
                resp.status = 200;
                resp.headers = st.cbor_headers.clone();
                resp.body = st
                    .keyring
                    .range(start..)
                    .flat_map(|(_, e)| e.clone())
                    .collect();
            }
            Action::Keep
        });
        let l = self.clone();
        victim.on_http(Matcher::call(calls::LOG_GET), move |req, resp| {
            let st = l.0.borrow();
            if space_of(&req.url) == Some(space) && !st.log.is_empty() {
                let after = query_u64(&req.url, "after").unwrap_or(0);
                let limit = query_u64(&req.url, "limit").unwrap_or(u64::MAX);
                let recs: Vec<RawRecord> = st
                    .log
                    .range(after + 1..)
                    .take(usize::try_from(limit).unwrap_or(usize::MAX))
                    .map(|(_, r)| r.clone())
                    .collect();
                resp.status = 200;
                resp.headers = st.cbor_headers.clone();
                resp.body = encode_log(&recs);
            }
            Action::Keep
        });
    }
}
