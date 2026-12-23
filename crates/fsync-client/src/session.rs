//! Sessions (client.md C-7): opening (C-7.1), request MACs and timestamps (C-7.2), refresh
//! (C-7.3), and the realtime handshake MAC (C-7.4, see `api::realtime`).

use core::cell::{Cell, RefCell};
use std::rc::Rc;

use fsync_crypto::device::DeviceKeys;
use fsync_crypto::kem::KemCiphertext;
use fsync_crypto::rng;
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::{SessionTranscript, session_key, sign_session};
use fsync_proto::ErrorCode;
use fsync_proto::api::{
    SessionCreateRequest, SessionCreateResponse, SessionProveRequest, SessionProveResponse,
    b64_fixed,
};
use fsync_proto::codec::from_slice;
use fsync_proto::ids::{AccountId, DeviceId};
use fsync_proto::json::B64;
use futures::future::{FutureExt, LocalBoxFuture, WeakShared};

use crate::api::{Api, Auth, Req};
use crate::config::SESSION_REFRESH_MARGIN_MS;
use crate::error::Error;
use crate::host::{Host, Method};
use crate::store::{Db, SessionSecret, put_secret, secret_key, table};

/// Who this device is, for opening sessions.
pub(crate) struct Creds {
    pub account_id: AccountId,
    pub device_id: DeviceId,
    pub keys: DeviceKeys,
}

/// An open session (C-7.1 step 6).
pub(crate) struct Session {
    token: String,
    key: SessionKey,
    expires_ms: u64,
    opened_ms: u64,
    offset_ms: i64,
}

impl core::fmt::Debug for Session {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Session")
            .field("expires_ms", &self.expires_ms)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// The bearer token.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// The session key (realtime PROVE, C-7.4).
    pub(crate) fn key(&self) -> &SessionKey {
        &self.key
    }

    /// `fsync-timestamp`: `(now + offset) / 1000` (C-7.2).
    pub(crate) fn timestamp(&self, now_ms: u64) -> u64 {
        let t = (now_ms as i128 + self.offset_ms as i128).max(0);
        (t / 1000) as u64
    }

    /// The request MAC (C-7.2, crypto.md C-17.3).
    pub(crate) fn mac(
        &self,
        method: &str,
        target: &str,
        body_hash: &[u8; 32],
        ts: u64,
    ) -> [u8; 32] {
        self.key.request_mac(method, target, body_hash, ts)
    }

    /// The server's time for local time `now_ms`: `now + offset` (C-7.2).
    pub(crate) fn server_now(&self, now_ms: u64) -> u64 {
        (i128::from(now_ms) + i128::from(self.offset_ms)).clamp(0, i128::from(u64::MAX)) as u64
    }

    /// Local time for the server time `server_ms` (e.g. `WELCOME.expires`): `t - offset`.
    pub(crate) fn local_ms(&self, server_ms: u64) -> u64 {
        (i128::from(server_ms) - i128::from(self.offset_ms)).clamp(0, i128::from(u64::MAX)) as u64
    }

    /// C-7.3: refresh when `now >= expires_at - min(5 min, lifetime / 5)`, evaluated in
    /// server time (`expires_at` and `opened_ms` are server times; `now_ms` is local and is
    /// corrected by the C-7.2 offset).
    pub(crate) fn needs_refresh(&self, now_ms: u64) -> bool {
        needs_refresh(self.opened_ms, self.expires_ms, self.server_now(now_ms))
    }

    fn to_secret(&self) -> SessionSecret {
        SessionSecret {
            key: *self.key.expose_secret(),
            token: self.token.clone(),
            offset_ms: self.offset_ms,
            opened_ms: self.opened_ms,
            expires_ms: self.expires_ms,
        }
    }

    fn from_secret(s: &SessionSecret) -> Session {
        Session {
            token: s.token.clone(),
            key: SessionKey::from_bytes(s.key),
            expires_ms: s.expires_ms,
            opened_ms: s.opened_ms,
            offset_ms: s.offset_ms,
        }
    }
}

/// C-7.3 refresh rule.
pub(crate) fn needs_refresh(opened_ms: u64, expires_ms: u64, now_ms: u64) -> bool {
    let lifetime = expires_ms.saturating_sub(opened_ms);
    let margin = SESSION_REFRESH_MARGIN_MS.min(lifetime / 5);
    now_ms >= expires_ms.saturating_sub(margin)
}

type Refresh = LocalBoxFuture<'static, Result<Rc<Session>, Error>>;

/// Owns the current session; opens a new one when needed (C-7.1, C-7.3).
pub(crate) struct SessionManager {
    host: Host,
    db: Db,
    current: RefCell<Option<Rc<Session>>>,
    loaded: Cell<bool>,
    refreshing: RefCell<Option<WeakShared<Refresh>>>,
    generation: Cell<u64>,
    creds: RefCell<Option<Rc<Creds>>>,
}

impl SessionManager {
    pub(crate) fn new(host: Host, db: Db) -> Self {
        SessionManager {
            host,
            db,
            current: RefCell::new(None),
            loaded: Cell::new(false),
            refreshing: RefCell::new(None),
            generation: Cell::new(0),
            creds: RefCell::new(None),
        }
    }

    /// Sets (or clears) the identity sessions are opened for.
    pub(crate) fn set_creds(&self, c: Option<Rc<Creds>>) {
        self.detach();
        *self.creds.borrow_mut() = c;
        *self.current.borrow_mut() = None;
        self.loaded.set(false);
    }

    pub(crate) fn creds(&self) -> Option<Rc<Creds>> {
        self.creds.borrow().clone()
    }

    /// Drops the cached session; the next request opens a new one (C-7.3).
    pub(crate) fn invalidate(&self) {
        *self.current.borrow_mut() = None;
        self.loaded.set(true);
    }

    /// A late reply to a long poll must not clear a newer session.
    pub(crate) fn rejected(&self, session: &Rc<Session>) {
        if self
            .current
            .borrow()
            .as_ref()
            .is_some_and(|s| Rc::ptr_eq(s, session))
        {
            self.invalidate();
        }
    }

    fn detach(&self) {
        self.refreshing.borrow_mut().take();
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    fn check_generation(&self, generation: u64) -> Result<(), Error> {
        if self.generation.get() != generation {
            return Err(crate::HostError::Cancelled.into());
        }
        Ok(())
    }

    /// A valid session, opening one if there is none or it is due for refresh.
    pub(crate) async fn current(&self, api: &Api) -> Result<Rc<Session>, Error> {
        let now = self.host.now_ms();
        if let Some(s) = self.current.borrow().clone()
            && !s.needs_refresh(now)
        {
            return Ok(s);
        }
        self.refresh(api, false).await
    }

    /// A long poll or a speculative read may be left unpolled while
    /// another request is served. Any waiter must be able to finish the
    /// same refresh. A weak reference lets the last caller cancel the
    /// request and avoids a cycle from the HTTP layer back to itself.
    async fn refresh(&self, api: &Api, force: bool) -> Result<Rc<Session>, Error> {
        let generation = self.generation.get();
        let active = self
            .refreshing
            .borrow()
            .as_ref()
            .and_then(WeakShared::upgrade);
        let work = if let Some(active) = active.filter(|f| f.peek().is_none()) {
            active
        } else {
            let api = api.clone();
            let work = async move { api.sessions.load_or_open(&api, force, generation).await }
                .boxed_local()
                .shared();
            self.refreshing.replace(work.downgrade());
            work
        };
        let result = work.await;
        self.check_generation(generation)?;
        result
    }

    async fn load_or_open(
        &self,
        api: &Api,
        force: bool,
        generation: u64,
    ) -> Result<Rc<Session>, Error> {
        if !force && !self.loaded.get() {
            let record = self.db.secret(secret_key::SESSION).await?;
            self.check_generation(generation)?;
            self.loaded.set(true);
            if let Some(rec) = record {
                let s: SessionSecret = from_slice(&rec.data)
                    .map_err(|e| Error::Protocol(format!("stored session: {e}")))?;
                let s = Rc::new(Session::from_secret(&s));
                if !s.needs_refresh(self.host.now_ms()) {
                    *self.current.borrow_mut() = Some(s.clone());
                    return Ok(s);
                }
            }
        }
        let s = Rc::new(self.open(api).await?);
        self.check_generation(generation)?;
        let mut b = crate::host::WriteBatch::default();
        put_secret(
            &mut b,
            secret_key::SESSION,
            "session",
            fsync_proto::codec::Encode::to_cbor(&s.to_secret()),
        );
        self.db.commit(b).await?;
        self.check_generation(generation)?;
        self.loaded.set(true);
        *self.current.borrow_mut() = Some(s.clone());
        Ok(s)
    }

    /// Forces a new session now (realtime re-HELLO before `expires`, C-7.4).
    pub(crate) async fn reopen(&self, api: &Api) -> Result<Rc<Session>, Error> {
        self.refresh(api, true).await
    }

    /// C-7.1.
    async fn open(&self, api: &Api) -> Result<Session, Error> {
        let creds = self.creds().ok_or(Error::NoAccount)?;
        let api_url = api.instance()?.api.clone();
        let mut fresh = false;
        let mut signin_retried = false;
        loop {
            // Step 1-2.
            let started = self.host.now_ms();
            let client_nonce = rng::random32()?;
            let id_token = match &self.host.id_tokens {
                Some(src) if fresh => Some(src.id_token(true).await?),
                Some(src) => src.session_id_token().await?,
                None => None,
            };
            let req = SessionCreateRequest {
                id_token,
                account_id: creds.account_id,
                device_id: creds.device_id,
                client_nonce: B64(client_nonce.to_vec()),
            };
            let resp = api
                .send_public(
                    Req::new(Method::Post, "/v1/sessions")
                        .json(&req)?
                        .auth(Auth::None),
                )
                .await;
            let resp = match resp {
                Ok(r) => r,
                Err(Error::Server { code, .. })
                    if code == ErrorCode::SigninRequired && !signin_retried =>
                {
                    signin_retried = true;
                    fresh = true;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let created: SessionCreateResponse = serde_json::from_slice(&resp.body)
                .map_err(|e| Error::Protocol(format!("session response: {e}")))?;
            let server_nonce: [u8; 32] = b64_fixed(&created.server_nonce)
                .ok_or_else(|| Error::Protocol("server_nonce is not 32 bytes".into()))?;
            let kct = KemCiphertext::from_bytes(&created.kem_ciphertext.0)
                .map_err(|_| Error::Protocol("invalid kem_ciphertext".into()))?;
            // Step 3.
            let ss = creds
                .keys
                .kem
                .decapsulate(&kct)
                .map_err(|_| Error::Protocol("kem_ciphertext does not decapsulate".into()))?;
            let key = session_key(
                &ss,
                &creds.account_id.0,
                &creds.device_id.0,
                &client_nonce,
                &server_nonce,
            );
            // Step 4.
            let t = SessionTranscript {
                api: &api_url,
                account_id: creds.account_id.0,
                device_id: creds.device_id.0,
                kem_ciphertext: &kct,
                client_nonce,
                server_nonce,
            };
            let sig = sign_session(&creds.keys.sig, &t)?;
            // Step 5: within 60 s of step 2, else restart.
            if self.host.now_ms().saturating_sub(started) > 60_000 {
                continue;
            }
            let prove = SessionProveRequest {
                sig: B64(sig.as_bytes().to_vec()),
            };
            let r = api
                .send_public(
                    Req::new(
                        Method::Post,
                        format!("/v1/sessions/{}/prove", created.session_id),
                    )
                    .json(&prove)?
                    .auth(Auth::None),
                )
                .await?;
            let proved: SessionProveResponse = serde_json::from_slice(&r.body)
                .map_err(|e| Error::Protocol(format!("prove response: {e}")))?;
            let now = self.host.now_ms();
            let offset_ms = r
                .header("date")
                .or(resp.header("date"))
                .and_then(parse_http_date)
                .map(|server_s| (server_s as i64) * 1000 - now as i64)
                .unwrap_or(0);
            let expires_ms = proved.expires_at.0.saturating_mul(1000);
            let mut s = Session {
                token: proved.session_token,
                key,
                expires_ms,
                opened_ms: 0,
                offset_ms,
            };
            // Server time of the open, so the C-7.3 lifetime is `expires_at - opened`.
            s.opened_ms = s.server_now(now);
            return Ok(s);
        }
    }

    /// Installs a session directly (unit tests with scripted transports).
    #[cfg(test)]
    pub(crate) fn install_for_test(&self, token: &str, key: [u8; 32]) {
        *self.current.borrow_mut() = Some(Rc::new(tests_support::session(token, key)));
        self.loaded.set(true);
    }

    /// Ends the session (`DELETE /v1/sessions/current`) and forgets it.
    pub(crate) async fn sign_out(&self, api: &Api) -> Result<(), Error> {
        let r = api.session_delete().await;
        self.detach();
        *self.current.borrow_mut() = None;
        let mut b = crate::host::WriteBatch::default();
        b.delete(table::SECRETS, secret_key::SESSION);
        self.db.commit(b).await?;
        self.loaded.set(true);
        r
    }
}

/// Parses an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`, RFC 9110 5.6.7) into Unix
/// seconds (C-7.2 clock offset).
pub(crate) fn parse_http_date(s: &str) -> Option<u64> {
    let s = s.trim();
    let (_, rest) = s.split_once(", ")?;
    let mut it = rest.split(' ');
    let day: u32 = it.next()?.parse().ok()?;
    let mon = match it.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':');
    let h: u64 = hms.next()?.parse().ok()?;
    let m: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    if it.next()? != "GMT" || it.next().is_some() {
        return None;
    }
    if !(1..=31).contains(&day) || h > 23 || m > 59 || sec > 60 || year < 1970 {
        return None;
    }
    let days = days_from_civil(year, mon, day);
    u64::try_from(days)
        .ok()
        .map(|d| d * 86_400 + h * 3600 + m * 60 + sec)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_work_can_complete_a_paused_refresh_and_ignore_a_late_rejection() {
        use crate::testing::{TestIdTokens, config, flows};
        use crate::{HostError, IdTokenSource, Sync};
        use futures::{channel::oneshot, poll};
        use pollster::block_on;

        struct Paused {
            tokens: TestIdTokens,
            wait: Rc<RefCell<Option<oneshot::Receiver<()>>>>,
            calls: Rc<Cell<usize>>,
        }
        impl IdTokenSource for Paused {
            async fn id_token(&self, fresh: bool) -> Result<String, HostError> {
                self.tokens.id_token(fresh).await
            }
            async fn session_id_token(&self) -> Result<Option<String>, HostError> {
                self.calls.set(self.calls.get() + 1);
                let wait = self.wait.take();
                if let Some(rx) = wait {
                    rx.await.map_err(|_| HostError::Cancelled)?;
                }
                self.tokens.session_id_token().await
            }
        }

        let srv = flows::server();
        let wait = Rc::new(RefCell::new(None));
        let calls = Rc::new(Cell::new(0));
        let host = Host::new(
            srv.clone(),
            crate::store::memory::MemoryStore::new(),
            srv.clock.clone(),
        )
        .with_id_tokens(Paused {
            tokens: TestIdTokens::new("refresh@example.org"),
            wait: wait.clone(),
            calls: calls.clone(),
        });
        let sync = block_on(Sync::open(config("test"), host)).unwrap();
        flows::signed_up(&sync);
        let api = &sync.inner.api;
        let sessions = &api.sessions;
        let old = block_on(sessions.current(api)).unwrap();
        sessions.rejected(&old);
        calls.set(0);
        let (tx, rx) = oneshot::channel();
        wait.replace(Some(rx));
        block_on(async {
            let mut paused = Box::pin(sessions.current(api));
            assert!(poll!(&mut paused).is_pending());
            tx.send(()).unwrap();
            // A parked future (e.g. log polling) is not polled again
            // until the foreground operation finishes.
            let mut foreground = Box::pin(sessions.current(api));
            // Each of the two fake HTTP exchanges yields once. Bound
            // the wait without polling the original caller or a timer.
            let current = (0..4)
                .find_map(|_| foreground.as_mut().now_or_never())
                .expect("another caller must be able to complete the refresh")
                .unwrap();
            assert!(Rc::ptr_eq(&current, &paused.await.unwrap()));
            assert!(!Rc::ptr_eq(&old, &current));
            sessions.rejected(&old);
            assert!(Rc::ptr_eq(&current, &sessions.current(api).await.unwrap()));
            assert_eq!(calls.get(), 1);

            sessions.rejected(&current);
            let (tx, rx) = oneshot::channel();
            wait.replace(Some(rx));
            let mut abandoned = Box::pin(sessions.current(api));
            assert!(poll!(&mut abandoned).is_pending());
            drop(abandoned);
            assert!(tx.send(()).is_err(), "the cancelled refresh is still held");
            sessions.current(api).await.unwrap();
            assert_eq!(calls.get(), 3);
        });
    }

    /// client.md C-7.2: the `Date` header parses to Unix seconds.
    #[test]
    fn http_date() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 UTC"), None);
        assert_eq!(parse_http_date("06 Nov 1994 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 25:49:37 GMT"), None);
    }

    /// client.md C-7.3: refresh when `now >= expires_at - min(5 min, lifetime/5)`.
    #[test]
    fn refresh_margin() {
        // 1 h lifetime: margin 5 min.
        let opened = 1_000_000;
        let exp = opened + 3_600_000;
        assert!(!needs_refresh(opened, exp, exp - 300_001));
        assert!(needs_refresh(opened, exp, exp - 300_000));
        // 10 min lifetime: margin 2 min.
        let exp = opened + 600_000;
        assert!(!needs_refresh(opened, exp, exp - 120_001));
        assert!(needs_refresh(opened, exp, exp - 120_000));
        // Already expired.
        assert!(needs_refresh(opened, exp, exp + 1));
    }

    /// client.md C-7.2: timestamp corrects for the measured clock offset.
    #[test]
    fn timestamp_offset() {
        let s = Session {
            token: "t".into(),
            key: SessionKey::from_bytes([1; 32]),
            expires_ms: 0,
            opened_ms: 0,
            offset_ms: -120_000,
        };
        assert_eq!(s.timestamp(1_000_000), 880);
        let s = Session {
            offset_ms: 5_500,
            ..s
        };
        assert_eq!(s.timestamp(1_000_000), 1005);
    }

    /// client.md C-7.2 / C-7.3: the refresh rule is evaluated in server time. A local clock
    /// 2 h ahead of the server does not see a fresh 1 h session as due; one 2 h behind
    /// still refreshes at the margin.
    #[test]
    fn refresh_in_server_time() {
        let server_open = 1_800_000_000_000u64;
        let exp = server_open + 3_600_000;
        for skew in [7_200_000i64, -7_200_000] {
            let local_open = (server_open as i64 + skew) as u64;
            let s = Session {
                token: "t".into(),
                key: SessionKey::from_bytes([1; 32]),
                expires_ms: exp,
                opened_ms: server_open,
                offset_ms: -skew,
            };
            assert!(!s.needs_refresh(local_open));
            assert!(!s.needs_refresh(local_open + 3_600_000 - 300_001));
            assert!(s.needs_refresh(local_open + 3_600_000 - 300_000));
            assert_eq!(s.local_ms(exp), local_open + 3_600_000);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// A session with a fixed token and key.
    pub(crate) fn session(token: &str, key: [u8; 32]) -> Session {
        Session {
            token: token.to_string(),
            key: SessionKey::from_bytes(key),
            expires_ms: u64::MAX,
            opened_ms: 0,
            offset_ms: 0,
        }
    }
}
