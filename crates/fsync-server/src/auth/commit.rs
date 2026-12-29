//! Authentication for bounded commits. Parsing and hashing the small body
//! requires no database access. Check the session and MAC in the mutation
//! transaction before reserving bytes or touching any space data.
//!
//! Tokens nobody has checked can hold at most half of the [`CommitSlots`]. Beyond that
//! the session is looked up before its request gets a slot.
use super::*;
use crate::domain::commit::Caller;
use crate::ratelimit::Rate;
use crate::store::WriteTx;
use fsync_proto::api::COMMIT_BYTES;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Most slots one account gets among those of verified sessions.
const SLOTS_PER_ACCOUNT: usize = 64;

/// Bounds the memory of commit bodies, including those of disconnected clients whose
/// transaction or storage write is still completing.
pub(crate) struct CommitSlots {
    open: Arc<Semaphore>,
    verified: Arc<Semaphore>,
    accounts: Accounts,
}

type Accounts = Arc<Mutex<HashMap<[u8; 32], usize>>>;

struct Slot {
    _permit: OwnedSemaphorePermit,
    _account: Option<Box<AccountSlot>>,
}

struct AccountSlot {
    accounts: Accounts,
    account: [u8; 32],
}

fn lock(accounts: &Accounts) -> MutexGuard<'_, HashMap<[u8; 32], usize>> {
    accounts.lock().unwrap_or_else(|e| e.into_inner())
}

impl Drop for AccountSlot {
    fn drop(&mut self) {
        let mut accounts = lock(&self.accounts);
        if let Some(n) = accounts.get_mut(&self.account) {
            *n -= 1;
            if *n == 0 {
                accounts.remove(&self.account);
            }
        }
    }
}

impl CommitSlots {
    pub(crate) fn new(total: usize) -> Self {
        Self {
            open: Arc::new(Semaphore::new(total / 2)),
            verified: Arc::new(Semaphore::new(total - total / 2)),
            accounts: Accounts::default(),
        }
    }

    /// A slot for a session that is only checked in the commit's transaction.
    fn unverified(&self) -> Option<Slot> {
        Some(Slot {
            _permit: self.open.clone().try_acquire_owned().ok()?,
            _account: None,
        })
    }

    fn verified(&self, account: [u8; 32]) -> ApiResult<Slot> {
        let permit = self
            .verified
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError::unavailable())?;
        let mut accounts = lock(&self.accounts);
        let used = accounts.get(&account).copied().unwrap_or(0);
        if used >= SLOTS_PER_ACCOUNT {
            return Err(ApiError::new(ErrorCode::RateLimited)
                .detail("too many concurrent commits for this account")
                .retry_after(1));
        }
        accounts.insert(account, used + 1);
        Ok(Slot {
            _permit: permit,
            _account: Some(Box::new(AccountSlot {
                accounts: self.accounts.clone(),
                account,
            })),
        })
    }
}

pub(crate) struct CommitAuth {
    ip: IpAddr,
    headers: SessionHeaders,
    method: String,
    target: String,
    hash: [u8; 32],
    _slot: Slot,
    charged: bool,
    debit: Option<Debit>,
}

/// If a transaction rolls back, its traffic debit rolls back too. Keep
/// just the bucket name and rate for this one request. Never rely on a
/// session lookup or a debit from an earlier, aborted attempt.
#[derive(Clone, Default)]
pub(crate) struct Debit(Arc<Mutex<Option<(String, Rate)>>>);

impl Debit {
    fn record(&self, bucket: Option<(String, Rate)>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = bucket;
    }

    pub(crate) async fn finish<T>(
        debit: Option<Self>,
        st: &AppState,
        result: ApiResult<T>,
    ) -> ApiResult<T> {
        if result.is_err()
            && let Some(d) = debit
        {
            let bucket = d.0.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((key, rate)) = bucket {
                st.limits().request(&key, rate).await?;
            }
        }
        result
    }
}

impl CommitAuth {
    pub(crate) async fn read<T>(
        state: &AppState,
        request: Request,
        decode: impl FnOnce(&[u8]) -> ApiResult<T>,
    ) -> ApiResult<(Self, T)> {
        let (parts, body) = request.into_parts();
        let ip = client_ip(state, &parts.headers, &parts.extensions);
        // Public/unknown schemes were charged in middleware. This route
        // accepts no link bearer, even one with access to this space.
        match auth_scheme(&parts.headers) {
            AuthScheme::Session(_) => {}
            AuthScheme::Link(_) => {
                charge_ip(state, &parts).await?;
                return Err(ApiError::unauthorized());
            }
            _ => return Err(ApiError::unauthorized()),
        }
        let parsed = SessionHeaders::parse(&parts.headers).and_then(|headers| {
            headers.check_skew(state.now_ms())?;
            Ok(headers)
        });
        let headers = match parsed {
            Ok(h) => h,
            Err(e) => {
                charge_ip(state, &parts).await?;
                return Err(e);
            }
        };
        // No unbounded queue of decoded bodies ahead of authentication.
        // A file also acquires normal per-account upload admission inside
        // its first transaction, before releasing this slot.
        let mut paid = parts.extensions.get::<Charged>().is_some();
        let slot = match state.commit_slots.unverified() {
            Some(slot) => slot,
            None => {
                let session = authenticate_session_headers(state, &parts).await?;
                paid = true;
                state.commit_slots.verified(session.ctx.account_id)?
            }
        };
        let data = crate::runtime::time::timeout(
            std::time::Duration::from_secs(state.cfg.uploads.idle_timeout_secs),
            read_body(
                state,
                &parts.headers,
                body,
                BodyLimit::new(COMMIT_BYTES as usize),
            ),
        )
        .await
        .unwrap_or_else(|_| Err(ApiError::invalid("commit body timed out")));
        let decoded = data.and_then(|body| {
            let media = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .unwrap_or("")
                .trim();
            if !media.eq_ignore_ascii_case("application/cbor") {
                return Err(ApiError::invalid("Content-Type must be application/cbor"));
            }
            Ok((body_hash(&body), decode(&body)?))
        });
        // A clustered store can either join the traffic debit to the
        // mutation (PostgreSQL) or use its existing group admission path.
        // Requests without a usable body still need normal accounting.
        let cluster = !paid && state.cfg.cluster && state.rate.enabled();
        let debit = (cluster
            && state
                .meta
                .cluster_store()
                .is_some_and(|db| db.transactional_traffic()))
        .then(Debit::default);
        let charged = paid || (cluster && debit.is_none());
        if !paid && (charged || decoded.is_err()) {
            authenticate_session_headers(state, &parts).await?;
        }
        let (hash, input) = decoded?;
        Ok((
            Self {
                ip,
                headers,
                method: parts.method.to_string(),
                target: request_target(&parts),
                hash,
                _slot: slot,
                charged,
                debit,
            },
            input,
        ))
    }

    pub(crate) fn debit(&self) -> Option<Debit> {
        self.debit.clone()
    }

    pub(crate) fn authenticate(
        &mut self,
        st: &AppState,
        tx: &mut dyn WriteTx,
        now: Ms,
    ) -> ApiResult<Caller> {
        let token = crate::ids::token_hash(&self.headers.token);
        let result = session::lookup_session_tx(&st.chains, tx, &token, now);
        // A serializable transaction may retry the closure. Recheck the
        // session on every attempt but debit the request only once.
        if !self.charged {
            let (key, rate) = match &result {
                Ok(found) => (
                    format!("a:{}", hex::encode(found.ctx.account_id)),
                    st.rate.account_rate(),
                ),
                Err(_) => (format!("p:{}", self.ip), st.rate.ip_rate()),
            };
            if let Some(debit) = &self.debit {
                debit.record(None);
                let wait = tx.charge_request(blake3::hash(key.as_bytes()).as_bytes(), rate)?;
                if !wait.is_zero() {
                    return Err(crate::ratelimit::limited(wait));
                }
                debit.record(Some((key, rate)));
            } else {
                st.rate.check(&key, rate)?;
                self.charged = true;
            }
        }
        let found = result?;
        self.headers
            .verify(&found.key, &self.method, &self.target, &self.hash)?;
        Ok(Caller::session(self.ip, found.ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_slots_are_shared_between_accounts() {
        let slots = CommitSlots::new(256);
        let open: Vec<_> = std::iter::from_fn(|| slots.unverified()).collect();
        assert_eq!(open.len(), 128);
        let mut first: Vec<_> = (0..SLOTS_PER_ACCOUNT)
            .map(|_| slots.verified([1; 32]).ok().unwrap())
            .collect();
        let full = slots.verified([1; 32]).err().unwrap();
        assert_eq!(*full.code(), ErrorCode::RateLimited);
        // The refused request gave its permit back.
        let second: Vec<_> = (0..SLOTS_PER_ACCOUNT)
            .map(|_| slots.verified([2; 32]).ok().unwrap())
            .collect();
        let full = slots.verified([3; 32]).err().unwrap();
        assert_eq!(*full.code(), ErrorCode::Unavailable);
        first.pop();
        drop(slots.verified([1; 32]).ok().unwrap());
        drop((open, first, second));
        assert!(lock(&slots.accounts).is_empty());
        assert_eq!(slots.verified.available_permits(), 128);
    }
}
