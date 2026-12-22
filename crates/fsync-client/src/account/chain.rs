//! Account chains: fetch, verify (proto `chain::AccountState`), TOFU pinning (client.md
//! C-6.2) and device validity (C-6.7).

use std::sync::Arc;

use fsync_proto::chain::state::{AccountState, ChainError};
use fsync_proto::codec::split_seq;
use fsync_proto::ids::{self, AccountId, DeviceId};

use crate::api::Auth;
use crate::error::{Error, TamperCheck, TamperReport};
use crate::host::WriteBatch;
use crate::inner::Inner;
use crate::store::{ChainPinRecord, chain_key, put_rec, table};

/// Maps a chain verification failure to its tamper check (C-3.10).
pub(crate) fn chain_check(e: &ChainError) -> TamperCheck {
    match e {
        ChainError::Malformed(_) | ChainError::Suite => TamperCheck::NonCanonical,
        ChainError::Stale { .. } => TamperCheck::ChainChain,
        ChainError::Unauthorized => TamperCheck::ChainSignature,
        ChainError::Rule(_) => TamperCheck::ChainAuthority,
    }
}

fn tamper(a: &AccountId, check: TamperCheck, detail: impl Into<String>) -> Error {
    Error::tamper(TamperReport::account(*a, check, detail))
}

/// The pinned chain of `a` from the local store, replayed and cached (C-6.2 step 4).
pub(crate) async fn load_chain(
    inner: &Inner,
    a: &AccountId,
) -> Result<Option<Arc<AccountState>>, Error> {
    if let Some(c) = inner.chain(a) {
        return Ok(Some(c));
    }
    let Some(pin) = inner
        .db
        .get_rec::<ChainPinRecord>(table::CHAIN_PIN, &a.0)
        .await?
    else {
        return Ok(None);
    };
    let rows = inner.db.scan_prefix(table::CHAIN, &a.0).await?;
    let corrupt = |m: String| Error::Store(crate::host::StoreError::Corrupt(m));
    let mut it = rows.iter();
    let (_, first) = it
        .next()
        .ok_or_else(|| corrupt("chain pin without entries".into()))?;
    let (mut st, _) =
        AccountState::genesis(first).map_err(|e| corrupt(format!("stored chain: {e}")))?;
    for (_, v) in it {
        st.apply(v)
            .map_err(|e| corrupt(format!("stored chain: {e}")))?;
    }
    if st.account_id() != *a || st.pin().n != pin.n || st.pin().hash != pin.hash {
        return Err(corrupt("stored chain does not match its pin".into()));
    }
    let st = Arc::new(st);
    inner.chains.borrow_mut().insert(*a, st.clone());
    Ok(Some(st))
}

/// C-6.2: fetches the chain of `a` after the pin, verifies every new entry, pins and
/// commits it (C-5.3 item 4) before anything from it is used.
pub(crate) async fn fetch_chain(
    inner: &Inner,
    a: &AccountId,
    auth: Auth,
) -> Result<Arc<AccountState>, Error> {
    let _g = inner.chain_lock.lock().await;
    let pinned = load_chain(inner, a).await?;
    // Step 2: `after = pin.n - 1` when `pin.n >= 1`.
    let mut after = pinned.as_ref().and_then(|s| s.pin().n.checked_sub(1));
    // The server returns at most `SERVED_PAGE_MAX` entries per response and stops early
    // before 16 MiB (server.md "client repeats", implementation note server-review-1): a
    // non-empty response is followed by another request after its last entry; an empty
    // one ends the chain.
    let mut owned: Vec<Vec<u8>> = Vec::new();
    loop {
        let body = inner.api.chain_get(a, after, auth.clone()).await?;
        let raw = split_seq(&body)
            .map_err(|e| tamper(a, TamperCheck::NonCanonical, format!("chain response: {e}")))?;
        let Some(last) = raw.last() else {
            break;
        };
        let n = fsync_proto::from_slice::<fsync_proto::chain::ChainEntry>(last)
            .map(|e| e.n)
            .map_err(|e| tamper(a, TamperCheck::NonCanonical, format!("entry: {e}")))?;
        if after.is_some_and(|x| n <= x) {
            return Err(tamper(
                a,
                TamperCheck::NonCanonical,
                "chain response does not advance past `after`",
            ));
        }
        after = Some(n);
        owned.extend(raw.iter().map(|b| b.to_vec()));
    }
    let raw: Vec<&[u8]> = owned.iter().map(|b| b.as_slice()).collect();
    let (state, new) = verify_chain_view(a, pinned.as_deref(), &raw)?;
    if !new.is_empty() {
        let mut b = WriteBatch::default();
        let base = state.len() - new.len() as u32;
        for (i, e) in new.iter().enumerate() {
            b.put(table::CHAIN, chain_key(a, base + i as u32), e.to_vec());
        }
        let pin = state.pin();
        put_rec(
            &mut b,
            table::CHAIN_PIN,
            a.0.to_vec(),
            &ChainPinRecord {
                n: pin.n,
                hash: pin.hash,
            },
        );
        inner.db.commit(b).await?;
    }
    let state = Arc::new(state);
    inner.chains.borrow_mut().insert(*a, state.clone());
    // C-6.3: a key generation granted to this device by another one (a `rotate-key` of a
    // revocation, C-14.4 step 2) is unwrapped as soon as the chain naming it is verified,
    // so epochs wrapped to it (C-14.4 step 4) open without waiting for an `own_chain` call.
    let id = inner.identity.borrow().clone();
    if let Some(id) = id
        && id.account_id() == *a
    {
        crate::account::refresh_holdings(inner, &id, &state).await?;
    }
    Ok(state)
}

/// Pure part of C-6.2 steps 3–4: checks a served chain view against the pin and verifies
/// the entries after it. Returns the new state and the raw new entries.
pub(crate) fn verify_chain_view<'a>(
    a: &AccountId,
    pinned: Option<&AccountState>,
    raw: &[&'a [u8]],
) -> Result<(AccountState, Vec<&'a [u8]>), Error> {
    match pinned {
        Some(p) => {
            // Step 3: the first returned entry is the pinned one.
            let pin = p.pin();
            let Some(first) = raw.first() else {
                return Err(tamper(
                    a,
                    TamperCheck::ChainRollback,
                    format!("server returned no entry at the pinned index {}", pin.n),
                ));
            };
            let n = fsync_proto::from_slice::<fsync_proto::chain::ChainEntry>(first)
                .map(|e| e.n)
                .map_err(|e| tamper(a, TamperCheck::NonCanonical, format!("entry: {e}")))?;
            if n != pin.n || ids::chain_entry_hash(first) != pin.hash {
                return Err(tamper(
                    a,
                    TamperCheck::ChainFork,
                    format!("entry {n} differs from the pinned entry {}", pin.n),
                ));
            }
            let mut st = p.clone();
            let mut new = Vec::new();
            for e in &raw[1..] {
                st.apply(e)
                    .map_err(|err| tamper(a, chain_check(&err), format!("entry: {err}")))?;
                new.push(*e);
            }
            Ok((st, new))
        }
        None => {
            // TOFU: the first chain seen is trusted; entry 0 is authenticated by the ID.
            let Some(first) = raw.first() else {
                return Err(tamper(a, TamperCheck::ChainRollback, "empty chain"));
            };
            let (mut st, _) = AccountState::genesis(first)
                .map_err(|err| tamper(a, chain_check(&err), format!("entry 0: {err}")))?;
            // Step 4: `account_id == H(ACCOUNT_ID; entry0)`.
            if st.account_id() != *a {
                return Err(tamper(
                    a,
                    TamperCheck::ChainChain,
                    "entry 0 does not hash to the account ID",
                ));
            }
            let mut new = vec![*first];
            for e in &raw[1..] {
                st.apply(e)
                    .map_err(|err| tamper(a, chain_check(&err), format!("entry: {err}")))?;
                new.push(*e);
            }
            Ok((st, new))
        }
    }
}

/// Outcome of a C-6.7 device-validity lookup.
#[derive(Debug)]
pub(crate) enum Validity {
    /// Valid; the chain to verify with.
    Valid(Arc<AccountState>),
    /// The server cannot supply `L` entries (`KeyringRule`).
    ChainTooShort,
    /// Unknown device or removed before `L` (`DeviceNotValid`).
    NotValid,
}

/// C-6.7: makes sure the pinned chain of `a` has at least `min_len` entries and knows
/// `device` (fetching if not), then decides validity (`removed_n >= L`).
pub(crate) async fn device_validity(
    inner: &Inner,
    a: &AccountId,
    device: &DeviceId,
    min_len: u32,
) -> Result<Validity, Error> {
    let mut chain = load_chain(inner, a).await?;
    let need_fetch = match &chain {
        None => true,
        Some(c) => c.len() < min_len || c.device(device).is_none(),
    };
    if need_fetch {
        chain = Some(fetch_chain(inner, a, Auth::Session).await?);
    }
    let Some(c) = chain else {
        return Ok(Validity::NotValid);
    };
    if c.len() < min_len {
        return Ok(Validity::ChainTooShort);
    }
    if c.device_valid(device, min_len) {
        Ok(Validity::Valid(c))
    } else {
        Ok(Validity::NotValid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixtures::AccountFixture;

    /// client.md C-6.2 / spec 4.2 TOFU: a fresh chain verifies from entry 0 and its
    /// account ID authenticates entry 0.
    #[test]
    fn verify_fresh_chain() {
        let f = AccountFixture::new("dev");
        let raw: Vec<&[u8]> = f.entries.iter().map(|e| e.as_slice()).collect();
        let (st, new) = verify_chain_view(&f.account_id, None, &raw).unwrap();
        assert_eq!(st.account_id(), f.account_id);
        assert_eq!(new.len(), f.entries.len());
        // Another account ID: ChainChain.
        let other = AccountId([9; 32]);
        let e = verify_chain_view(&other, None, &raw).unwrap_err();
        assert!(matches!(e, Error::Tamper(r) if r.check == TamperCheck::ChainChain));
    }

    /// client.md C-6.2 step 3: a resumed view must start with the pinned entry; empty →
    /// rollback; different → fork.
    #[test]
    fn resumed_view_checks() {
        let mut f = AccountFixture::new("dev");
        let raw: Vec<&[u8]> = f.entries.iter().map(|e| e.as_slice()).collect();
        let (pinned, _) = verify_chain_view(&f.account_id, None, &raw).unwrap();
        // Extend with a second device.
        f.enroll_second_device("second");
        let all: Vec<&[u8]> = f.entries.iter().map(|e| e.as_slice()).collect();
        let resumed = &all[(pinned.pin().n as usize)..];
        let (st, new) = verify_chain_view(&f.account_id, Some(&pinned), resumed).unwrap();
        assert_eq!(st.len(), pinned.len() + 1);
        assert_eq!(new.len(), 1);
        // Empty response: rollback.
        let e = verify_chain_view(&f.account_id, Some(&st), &[]).unwrap_err();
        assert!(matches!(e, Error::Tamper(r) if r.check == TamperCheck::ChainRollback));
        // A different entry at the pinned index: fork.
        let e = verify_chain_view(&f.account_id, Some(&st), &all[..1]).unwrap_err();
        assert!(matches!(e, Error::Tamper(r) if r.check == TamperCheck::ChainFork));
    }

    /// spec 4.2: a tampered entry fails verification (signature) and a non-canonical one
    /// is `NonCanonical`.
    #[test]
    fn tampered_entries() {
        let mut f = AccountFixture::new("dev");
        f.enroll_second_device("second");
        let mut bad = f.entries[1].clone();
        // Flip a byte inside the signature (the `sig` value starts near the front).
        let pos = bad.len() / 2;
        bad[pos] ^= 1;
        let raw: Vec<&[u8]> = vec![&f.entries[0], &bad];
        let e = verify_chain_view(&f.account_id, None, &raw).unwrap_err();
        assert!(matches!(e, Error::Tamper(_)));
        // Truncated entry.
        let t = &f.entries[1][..f.entries[1].len() - 3];
        let raw: Vec<&[u8]> = vec![&f.entries[0], t];
        let e = verify_chain_view(&f.account_id, None, &raw).unwrap_err();
        assert!(matches!(e, Error::Tamper(r) if r.check == TamperCheck::NonCanonical));
        // Out of order: entry 1 first.
        let raw: Vec<&[u8]> = vec![&f.entries[1], &f.entries[0]];
        assert!(verify_chain_view(&f.account_id, None, &raw).is_err());
        // Replayed entry 1 twice.
        let raw: Vec<&[u8]> = vec![&f.entries[0], &f.entries[1], &f.entries[1]];
        let e = verify_chain_view(&f.account_id, None, &raw).unwrap_err();
        assert!(matches!(e, Error::Tamper(r) if r.check == TamperCheck::ChainChain));
    }

    /// client.md C-6.7 / C-22 SI-23: a device removed at chain index `r` stays valid for a
    /// keyring prefix whose minimum chain length is `L <= r`, and is invalid for `L > r`.
    #[test]
    fn removed_device_validity() {
        let mut f = AccountFixture::new("dev");
        let i = f.enroll_second_device("second");
        f.remove_other(i);
        let st = f.chain();
        let d = DeviceId(f.others[i].device_id());
        let r = st.device(&d).unwrap().removed_n.unwrap();
        assert_eq!(r, 2);
        assert!(st.device_valid(&d, 0));
        assert!(st.device_valid(&d, r));
        assert!(!st.device_valid(&d, r + 1));
        assert!(!st.device_current(&d));
        // An unknown device is never valid.
        assert!(!st.device_valid(&DeviceId([7; 16]), 0));
    }
}
