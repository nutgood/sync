//! Epoch keys (client.md C-8.4): unwrapping `SEK_e` through direct wraps, member-entry
//! wraps, the parent mount key and history wraps/bridges, the derived per-epoch keys and the
//! in-memory `KeyCache` (`Inner::sek_cache`).

use core::cell::Cell;
use std::rc::Rc;

use fsync_crypto::CryptoError;
use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::{BridgeKey, DedupKey, KeySeed, SpaceEpochKey, SpaceTagKey};
use fsync_crypto::wrap::{kem_unwrap, sym_unwrap};
use fsync_proto::ids::{MemberId, SpaceId};
use fsync_proto::keyring::{
    EpochBody, History, KeyringBody, MemberBody, MemberKind, WrapType, WrapUse,
};

use crate::inner::{Identity, Inner, KeyringView};

/// Keys of one epoch of one space (C-8.4): `SEK_e` and the three secrets unwrapped from the
/// epoch entry under `K_meta`.
pub(crate) struct EpochKeys {
    pub confidentiality: fsync_proto::Confidentiality,
    pub epoch: u32,
    pub sek: SpaceEpochKey,
    pub stk: SpaceTagKey,
    /// DK; object chunking (C-10.1) and page sealing (C-11.1).
    #[allow(dead_code)]
    pub dk: DedupKey,
    pub mount_seed: KeySeed,
    /// Written to table 9.
    pub persisted: Cell<bool>,
}

impl core::fmt::Debug for EpochKeys {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EpochKeys")
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

impl EpochKeys {
    pub(crate) fn plaintext(&self, space: SpaceId) -> Option<fsync_chunk::plaintext::Plaintext> {
        fsync_chunk::plaintext::Plaintext::scope(self.confidentiality, space)
    }

    /// `STK`, `DK` and the mount seed from the epoch entry (C-8.4, `MetaStk`/`MetaDk`/
    /// `MetaMountSeed` under `K_meta = SEK_e.meta_key()`).
    pub(crate) fn open(
        space: &SpaceId,
        confidentiality: fsync_proto::Confidentiality,
        body: &EpochBody,
        sek: SpaceEpochKey,
    ) -> Result<EpochKeys, CryptoError> {
        let km = sek.meta_key();
        let stk = sym_unwrap(&km, &body.stk_wrap, &body.stk_ad(space))?;
        let dk = sym_unwrap(&km, &body.dk_wrap, &body.dk_ad(space))?;
        let ms = sym_unwrap(&km, &body.mount_wrap, &body.mount_ad(space))?;
        Ok(EpochKeys {
            confidentiality,
            epoch: body.epoch,
            sek,
            stk: SpaceTagKey::from_slice(&stk[..])?,
            dk: DedupKey::from_slice(&dk[..])?,
            mount_seed: KeySeed::from_slice(&ms[..])?,
            persisted: Cell::new(false),
        })
    }

    /// `K_op` (crypto.md C-13).
    pub(crate) fn payloads(&self) -> fsync_proto::op::PayloadCodec {
        use fsync_proto::{Confidentiality, op::PayloadCodec};
        match self.confidentiality {
            Confidentiality::E2ee => PayloadCodec::E2ee(self.sek.op_key()),
            Confidentiality::Plaintext => PayloadCodec::Plaintext,
        }
    }
}

/// The epoch body of epoch `e` in a keyring view.
pub(crate) fn epoch_body(view: &KeyringView, e: u32) -> Option<(u32, &EpochBody)> {
    let n = view.state.epoch_entry(e)?;
    match &view.entries.get(n as usize)?.body {
        KeyringBody::Epoch(b) if b.epoch == e => Some((n, b)),
        _ => None,
    }
}

/// Maximum nesting of parent spaces followed while deriving (guards against malicious
/// cross-space references).
const MAX_DEPTH: u32 = 64;

/// Derives epoch keys for this device (C-8.4), consulting and filling `Inner::sek_cache`.
/// `pending` overrides the committed keyring view of one space (entries being verified).
pub(crate) struct Deriver<'a> {
    pub inner: &'a Inner,
    pub id: Option<Rc<Identity>>,
    pub pending: Option<(SpaceId, Rc<KeyringView>)>,
    // Only alive during this keyring commit. Normal epoch keys persist
    // for offline use, never a reusable group or signing credential.
    server: Option<(SpaceId, fsync_proto::ids::KeyId, Rc<KemKeyPair>)>,
    depth: Cell<u32>,
}

impl<'a> Deriver<'a> {
    pub(crate) fn new(inner: &'a Inner) -> Self {
        Deriver {
            inner,
            id: inner.identity.borrow().clone(),
            pending: None,
            server: None,
            depth: Cell::new(0),
        }
    }

    pub(crate) fn with_pending(mut self, s: SpaceId, v: Rc<KeyringView>) -> Self {
        self.pending = Some((s, v));
        self
    }

    /// Fetch the device-bound recipient only on first join or rotation.
    /// A direct member (including the publisher) uses its own normal wraps.
    pub(crate) async fn load_server_key(
        &mut self,
        s: &SpaceId,
        view: &KeyringView,
    ) -> Result<(), crate::Error> {
        use fsync_crypto::wrap::KemWrapAd;
        let Some(record) = view.state.server_access_at(view.state.len()) else {
            return Ok(());
        };
        let Some(id) = self.id.as_ref() else {
            return Ok(());
        };
        let account = id.account_id();
        if self.inner.link.borrow().is_some()
            || view
                .state
                .member_at(view.state.len(), &MemberId::from(account))
                .is_some()
        {
            return Ok(());
        }
        // A reader may have no entries of their own in the space's log.
        // Restore the local device approval even in that case.
        crate::account::chain::load_chain(self.inner, &account).await?;
        if view
            .state
            .current_epoch()
            .is_some_and(|e| self.cached(s, e).is_some())
        {
            return Ok(());
        }
        let grant = match self.inner.api.server_grant(*s).await {
            Ok(g) if g.key_id == record.key_id => g,
            result => {
                // A page boundary can land on a grant that was revoked
                // and replaced, or superseded by direct membership. Only
                // skip that *historical* key, never a missing current one.
                let base = self.inner.space_cell(s).and_then(|cell| cell.base());
                if self
                    .inner
                    .api
                    .space_get(s, base)
                    .await
                    .is_ok_and(|head| head.keyring_n >= view.state.len())
                {
                    return Ok(());
                }
                return Err(result.err().unwrap_or_else(|| {
                    crate::Error::Protocol("Server access changed while joining this space.".into())
                }));
            }
        };
        let ad = KemWrapAd::ServerShareToDevice {
            space_id: s.0,
            key_id: grant.key_id.0,
            account_id: account.0,
            device_id: id.device_id().0,
        };
        let seed = kem_unwrap(&id.creds.keys.kem, &grant.wrapped.0, &ad)?;
        let pair = KemKeyPair::from_seed(&KeySeed::from_slice(&seed[..])?);
        if fsync_proto::ids::key_id(pair.public_key().as_bytes()) != record.key_id {
            return Err(crate::Error::Protocol(
                "The recipient does not match the owner's grant.".into(),
            ));
        }
        self.server = Some((*s, record.key_id, Rc::new(pair)));
        Ok(())
    }

    fn server_key(&self, s: &SpaceId, key: &fsync_proto::ids::KeyId) -> Option<Rc<KemKeyPair>> {
        let (space, key_id, pair) = self.server.as_ref()?;
        (space == s && key_id == key).then(|| pair.clone())
    }

    fn view(&self, s: &SpaceId) -> Option<Rc<KeyringView>> {
        if let Some((p, v)) = &self.pending
            && p == s
        {
            return Some(v.clone());
        }
        self.inner.space_cell(s).and_then(|c| c.view())
    }

    fn cached(&self, s: &SpaceId, e: u32) -> Option<Rc<EpochKeys>> {
        self.inner.sek_cache.borrow().get(&(*s, e)).cloned()
    }

    fn insert(&self, s: &SpaceId, k: EpochKeys) -> Rc<EpochKeys> {
        let k = Rc::new(k);
        self.inner
            .sek_cache
            .borrow_mut()
            .insert((*s, k.epoch), k.clone());
        k
    }

    /// `SEK_e` and its keys, if obtainable by C-8.4 steps 1–4 (order 1, 2, 4, 3).
    pub(crate) fn epoch_keys(&self, s: &SpaceId, e: u32) -> Option<Rc<EpochKeys>> {
        if self.inner.plaintext_only()
            && self.view(s)?.state.confidentiality() != fsync_proto::Confidentiality::Plaintext
        {
            return None;
        }
        if let Some(k) = self.cached(s, e) {
            return Some(k);
        }
        if self.depth.get() >= MAX_DEPTH {
            return None;
        }
        self.depth.set(self.depth.get() + 1);
        let r = self.derive(s, e);
        self.depth.set(self.depth.get() - 1);
        r
    }

    fn derive(&self, s: &SpaceId, e: u32) -> Option<Rc<EpochKeys>> {
        let view = self.view(s)?;
        if let Some(k) = self.direct(s, &view, e) {
            return Some(k);
        }
        // Step 3: walk down from the lowest higher epoch obtainable directly.
        let current = view.state.current_epoch()?;
        let mut up = None;
        for u in (e + 1)..=current {
            if let Some(k) = self.cached(s, u).or_else(|| self.direct(s, &view, u)) {
                up = Some(k);
                break;
            }
        }
        let mut k = up?;
        while k.epoch > e {
            let below = self.history_step(s, &view, &k)?;
            k = below;
        }
        Some(k)
    }

    /// Steps 1, 2, 4 for epoch `e`.
    fn direct(&self, s: &SpaceId, view: &KeyringView, e: u32) -> Option<Rc<EpochKeys>> {
        let (_, body) = epoch_body(view, e)?;
        let sek = self
            .step_direct(s, body)
            .or_else(|| self.step_member_entry(s, view, e))
            .or_else(|| self.step_mount(s, view, body))?;
        let k = EpochKeys::open(s, view.state.confidentiality(), body, sek).ok()?;
        Some(self.insert(s, k))
    }

    /// Step 1: the epoch entry's `MemberWrap` addressed to this account and a key
    /// generation this device holds (`EpochKeyToMember`).
    fn step_direct(&self, s: &SpaceId, body: &EpochBody) -> Option<SpaceEpochKey> {
        if let Some(k) = self.step_link(s, body) {
            return Some(k);
        }
        if let Some(w) = body
            .wraps
            .iter()
            .find(|w| w.member == fsync_proto::keyring::SERVER_MEMBER)
            && let Some(kp) = self.server_key(s, &w.key_id)
        {
            let ad = w.ad(s, body.epoch, MemberKind::Server, WrapUse::Epoch);
            let k = kem_unwrap(&kp, &w.wrapped, &ad).ok()?;
            return SpaceEpochKey::from_slice(&k[..]).ok();
        }
        let id = self.id.as_ref()?;
        let me = MemberId::from(id.account_id());
        let w = body.wraps.iter().find(|w| w.member == me)?;
        let kp = id.akey(&w.key_id, w.key_gen)?;
        let ad = w.ad(s, body.epoch, MemberKind::Person, WrapUse::Epoch);
        let k = kem_unwrap(&kp, &w.wrapped, &ad).ok()?;
        SpaceEpochKey::from_slice(&k[..]).ok()
    }

    /// Step 5: link clients unwrap the `MemberWrap` addressed to their `link_id` with the link
    /// KEM key (`EpochKeyToLink`).
    fn step_link(&self, s: &SpaceId, body: &EpochBody) -> Option<SpaceEpochKey> {
        let link = self.inner.link.borrow().clone()?;
        let w = body.wraps.iter().find(|w| w.member == link.link_id)?;
        let ad = w.ad(s, body.epoch, MemberKind::Link, WrapUse::Epoch);
        let k = kem_unwrap(&link.kem, &w.wrapped, &ad).ok()?;
        SpaceEpochKey::from_slice(&k[..]).ok()
    }

    /// The private key this client holds for a member record of `member`: an account key
    /// generation, or the link key (C-8.4 steps 2, 5).
    fn record_key(
        &self,
        s: &SpaceId,
        r: &fsync_proto::keyring::MemberRecord,
    ) -> Option<Rc<KemKeyPair>> {
        if r.kind == MemberKind::Server {
            return self.server_key(s, &r.key_id);
        }
        if let Some(link) = self.inner.link.borrow().as_ref()
            && r.member == link.link_id
        {
            return Some(Rc::new(KemKeyPair::from_seed(link.kem.seed())));
        }
        let id = self.id.as_ref()?;
        if r.member != MemberId::from(id.account_id()) {
            return None;
        }
        id.akey(&r.key_id, r.key_gen)
    }

    /// Step 2: a `member` add of this account carrying a `sek` `KeyWrap` for epoch `e`.
    fn step_member_entry(&self, s: &SpaceId, view: &KeyringView, e: u32) -> Option<SpaceEpochKey> {
        for entry in view.entries.iter().rev() {
            let KeyringBody::Member(MemberBody::Add(a)) = &entry.body else {
                continue;
            };
            let Some(kp) = self.record_key(s, &a.record) else {
                continue;
            };
            for kw in &a.wraps {
                if kw.r#type == WrapType::Sek && kw.epoch == e {
                    let ad = kw.ad(s, &a.record);
                    if let Ok(k) = kem_unwrap(&kp, &kw.wrapped, &ad) {
                        return SpaceEpochKey::from_slice(&k[..]).ok();
                    }
                }
            }
        }
        None
    }

    /// Step 4: the epoch entry's `ParentWrap` opened with the parent's mount seed.
    fn step_mount(
        &self,
        s: &SpaceId,
        view: &KeyringView,
        body: &EpochBody,
    ) -> Option<SpaceEpochKey> {
        let parent = view.state.parent()?;
        let pw = body.parent_wrap.as_ref()?;
        let seed = self.mount_seed_for(&parent, &pw.mount_public)?;
        let kp = KemKeyPair::from_seed(&seed);
        let ad = pw.ad(s, body.epoch, &parent, WrapUse::Epoch);
        let k = kem_unwrap(&kp, &pw.wrapped, &ad).ok()?;
        SpaceEpochKey::from_slice(&k[..]).ok()
    }

    /// The mount seed of parent `p` whose public key is `mount_public`: the newest epoch
    /// entry of `p` after which the current mount key equals it (C-8.4 step 4).
    pub(crate) fn mount_seed_for(&self, p: &SpaceId, mount_public: &[u8]) -> Option<KeySeed> {
        let pv = self.view(p)?;
        let current = pv.state.current_epoch()?;
        for pe in (0..=current).rev() {
            let n = pv.state.epoch_entry(pe)?;
            let (key, _) = pv.state.mount_public_at(n + 1);
            if key.as_bytes() == mount_public {
                let k = self.epoch_keys(p, pe)?;
                return Some(k.mount_seed.clone());
            }
        }
        None
    }

    /// Step 3: `SEK_e` from `SEK_{e+1}` (`HistoryWrap`) or from the bridge key of epoch
    /// `e+1` (`HistoryBridge`).
    fn history_step(
        &self,
        s: &SpaceId,
        view: &KeyringView,
        up: &EpochKeys,
    ) -> Option<Rc<EpochKeys>> {
        let e1 = up.epoch;
        let e = e1.checked_sub(1)?;
        if let Some(k) = self.cached(s, e) {
            return Some(k);
        }
        let (_, body1) = epoch_body(view, e1)?;
        let ad = body1.history_ad(s);
        let sek = match body1.history.as_ref()? {
            History::Wrap { r#box } => {
                let k = sym_unwrap(&up.sek.history_key(), r#box, &ad).ok()?;
                SpaceEpochKey::from_slice(&k[..]).ok()?
            }
            History::Bridge {
                r#box,
                wraps,
                parent_wrap,
            } => {
                let b = self.bridge_key(s, view, e1, wraps, parent_wrap.as_ref())?;
                let k = sym_unwrap(&b.as_aead_key(), r#box, &ad).ok()?;
                SpaceEpochKey::from_slice(&k[..]).ok()?
            }
        };
        let (_, body) = epoch_body(view, e)?;
        let k = EpochKeys::open(s, view.state.confidentiality(), body, sek).ok()?;
        Some(self.insert(s, k))
    }

    /// The bridge key `B_{e1}` (C-8.4 step 3).
    fn bridge_key(
        &self,
        s: &SpaceId,
        view: &KeyringView,
        e1: u32,
        wraps: &[fsync_proto::keyring::MemberWrap],
        parent_wrap: Option<&fsync_proto::keyring::ParentWrap>,
    ) -> Option<BridgeKey> {
        if let Some(w) = wraps
            .iter()
            .find(|w| w.member == fsync_proto::keyring::SERVER_MEMBER)
            && let Some(kp) = self.server_key(s, &w.key_id)
        {
            let ad = w.ad(s, e1, MemberKind::Server, WrapUse::Bridge);
            if let Ok(k) = kem_unwrap(&kp, &w.wrapped, &ad) {
                return BridgeKey::from_slice(&k[..]).ok();
            }
        }
        if let Some(link) = self.inner.link.borrow().clone()
            && let Some(w) = wraps.iter().find(|w| w.member == link.link_id)
        {
            let ad = w.ad(s, e1, MemberKind::Link, WrapUse::Bridge);
            if let Ok(k) = kem_unwrap(&link.kem, &w.wrapped, &ad) {
                return BridgeKey::from_slice(&k[..]).ok();
            }
        }
        for entry in view.entries.iter().rev() {
            let KeyringBody::Member(MemberBody::Add(a)) = &entry.body else {
                continue;
            };
            if a.record.kind.is_account() {
                continue;
            }
            if let Some(kp) = self.record_key(s, &a.record) {
                for kw in &a.wraps {
                    if kw.r#type == WrapType::Bridge
                        && kw.epoch == e1
                        && let Ok(k) = kem_unwrap(&kp, &kw.wrapped, &kw.ad(s, &a.record))
                    {
                        return BridgeKey::from_slice(&k[..]).ok();
                    }
                }
            }
        }
        if let Some(id) = self.id.as_ref() {
            let me = MemberId::from(id.account_id());
            if let Some(w) = wraps.iter().find(|w| w.member == me)
                && let Some(kp) = id.akey(&w.key_id, w.key_gen)
            {
                let ad = w.ad(s, e1, MemberKind::Person, WrapUse::Bridge);
                if let Ok(k) = kem_unwrap(&kp, &w.wrapped, &ad) {
                    return BridgeKey::from_slice(&k[..]).ok();
                }
            }
            // A member entry's bridge KeyWrap.
            for entry in view.entries.iter().rev() {
                let KeyringBody::Member(MemberBody::Add(a)) = &entry.body else {
                    continue;
                };
                if a.record.member != me {
                    continue;
                }
                let Some(kp) = id.akey(&a.record.key_id, a.record.key_gen) else {
                    continue;
                };
                for kw in &a.wraps {
                    if kw.r#type == WrapType::Bridge
                        && kw.epoch == e1
                        && let Ok(k) = kem_unwrap(&kp, &kw.wrapped, &kw.ad(s, &a.record))
                    {
                        return BridgeKey::from_slice(&k[..]).ok();
                    }
                }
            }
        }
        // Inherited member: the bridge's parent wrap (`BridgeKeyToParentMount`).
        let parent = view.state.parent()?;
        let pw = parent_wrap?;
        let seed = self.mount_seed_for(&parent, &pw.mount_public)?;
        let kp = KemKeyPair::from_seed(&seed);
        let ad = pw.ad(s, e1, &parent, WrapUse::Bridge);
        let k = kem_unwrap(&kp, &pw.wrapped, &ad).ok()?;
        BridgeKey::from_slice(&k[..]).ok()
    }

    /// The bridge key `B_b` of history-break epoch `b`, if this device can open it (C-8.4
    /// step 3; C-14.1 "every bridge key the admin holds").
    pub(crate) fn bridge_key_of(&self, s: &SpaceId, b: u32) -> Option<BridgeKey> {
        let view = self.view(s)?;
        let (_, body) = epoch_body(&view, b)?;
        match body.history.as_ref()? {
            History::Bridge {
                wraps, parent_wrap, ..
            } => self.bridge_key(s, &view, b, wraps, parent_wrap.as_ref()),
            History::Wrap { .. } => None,
        }
    }

    /// The first obtainable epoch (C-8.4): the lowest `e` whose keys are obtainable.
    pub(crate) fn first_obtainable(&self, s: &SpaceId) -> Option<u32> {
        let view = self.view(s)?;
        let current = view.state.current_epoch()?;
        // Obtainability is monotone in practice (history reaches down until a break that
        // does not address us), so search from the top for the lowest reachable.
        let mut lowest = None;
        for e in (0..=current).rev() {
            if self.epoch_keys(s, e).is_some() {
                lowest = Some(e);
            } else if lowest.is_some() {
                break;
            }
        }
        lowest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixtures::{AccountFixture, EpochSpec, SpaceFixture};

    /// client.md C-8.4 step 1 and the `K_meta` unwraps: the owner unwraps `SEK_0` and the
    /// STK/DK/mount seed of a freshly built space.
    #[test]
    fn owner_unwraps_epoch_zero() {
        let acct = AccountFixture::new("dev");
        let sp = SpaceFixture::new(&acct);
        let (inner, _id) = sp.inner_with_view(&acct);
        let d = Deriver::new(&inner);
        let k = d.epoch_keys(&sp.space_id, 0).expect("obtainable");
        assert!(k.sek.ct_eq(&sp.sek0));
        assert!(k.stk.ct_eq(&sp.stk));
        assert!(k.dk.ct_eq(&sp.dk));
        assert_eq!(d.first_obtainable(&sp.space_id), Some(0));
    }

    /// C-8.4: a device without the wrapped account key cannot obtain the key.
    #[test]
    fn stranger_cannot_unwrap() {
        let acct = AccountFixture::new("dev");
        let sp = SpaceFixture::new(&acct);
        let stranger = AccountFixture::new("other");
        let (inner, _) = sp.inner_with_view(&stranger);
        let d = Deriver::new(&inner);
        assert!(d.epoch_keys(&sp.space_id, 0).is_none());
        assert_eq!(d.first_obtainable(&sp.space_id), None);
    }

    /// C-8.4 step 3: `SEK_0` from `SEK_1` through the epoch-1 `HistoryWrap`.
    #[test]
    fn history_wrap_walks_down() {
        let acct = AccountFixture::new("dev");
        let mut sp = SpaceFixture::new(&acct);
        sp.rotate_epoch(&acct, false);
        let (inner, _) = sp.inner_with_view(&acct);
        // Remove the direct wrap path for epoch 0 by deriving from a deriver whose cache
        // is seeded only with epoch 1.
        let d = Deriver::new(&inner);
        let k1 = d.epoch_keys(&sp.space_id, 1).unwrap();
        inner.sek_cache.borrow_mut().clear();
        inner.sek_cache.borrow_mut().insert((sp.space_id, 1), k1);
        let view = d.view(&sp.space_id).unwrap();
        let up = d.cached(&sp.space_id, 1).unwrap();
        let k0 = d.history_step(&sp.space_id, &view, &up).unwrap();
        assert!(k0.sek.ct_eq(&sp.sek0));
    }

    /// `inner` holding `parent` (from `inner_with_view(acct)`) plus `child`'s verified view.
    fn with_child(acct: &AccountFixture, parent: &SpaceFixture, child: &SpaceFixture) -> Rc<Inner> {
        let (inner, _) = parent.inner_with_view(acct);
        let cell = crate::inner::SpaceCell::new(
            child.space_id,
            crate::store::SpaceRecord::new(
                "org.example.app".into(),
                acct.account_id,
                Some(parent.space_id),
            ),
        );
        *cell.view.borrow_mut() = Some(Rc::new(
            child.view(std::slice::from_ref(&child.owner_chain)),
        ));
        inner.spaces.borrow_mut().insert(child.space_id, cell);
        inner
    }

    /// Steps 3 from `k_up` with an otherwise empty cache for `s`.
    fn walk_down(inner: &Inner, s: &SpaceId, up: Rc<EpochKeys>) -> Option<Rc<EpochKeys>> {
        inner.sek_cache.borrow_mut().retain(|(sp, _), _| sp != s);
        inner
            .sek_cache
            .borrow_mut()
            .insert((*s, up.epoch), up.clone());
        let d = Deriver::new(inner);
        let view = d.view(s)?;
        d.history_step(s, &view, &up)
    }

    /// client.md C-8.4 step 4: an inherited member (no member wrap) opens `SEK_0` of a
    /// mounted space through `EpochBody.parent_wrap` with the parent's mount seed.
    #[test]
    fn mount_wrap_step4() {
        let acct = AccountFixture::new("dev");
        let p = SpaceFixture::new(&acct);
        let c = SpaceFixture::child(&acct, &p);
        let inner = with_child(&acct, &p, &c);
        let d = Deriver::new(&inner);
        let cv = d.view(&c.space_id).unwrap();
        let (_, body) = epoch_body(&cv, 0).unwrap();
        assert!(body.wraps.is_empty());
        assert!(d.step_direct(&c.space_id, body).is_none());
        let k = d
            .epoch_keys(&c.space_id, 0)
            .expect("through the parent mount");
        assert!(k.sek.ct_eq(&c.sek0));
        assert!(k.stk.ct_eq(&c.stk));
        // Without the parent's keys, nothing is obtainable.
        let stranger = AccountFixture::new("x");
        let (inner2, _) = p.inner_with_view(&stranger);
        let cell = crate::inner::SpaceCell::new(
            c.space_id,
            crate::store::SpaceRecord::new("org.example.app".into(), acct.account_id, None),
        );
        *cell.view.borrow_mut() = Some(Rc::new(c.view(std::slice::from_ref(&c.owner_chain))));
        inner2.spaces.borrow_mut().insert(c.space_id, cell);
        assert!(Deriver::new(&inner2).epoch_keys(&c.space_id, 0).is_none());
    }

    /// client.md C-8.4 step 3: `SEK_{e-1}` through a `HistoryBridge` whose bridge key is
    /// wrapped to the parent mount key (`BridgeKeyToParentMount`, inherited members).
    #[test]
    fn bridge_parent_wrap_step3() {
        let acct = AccountFixture::new("dev");
        let p = SpaceFixture::new(&acct);
        let mut c = SpaceFixture::child(&acct, &p);
        let pk = p.mount_public();
        c.push_epoch(
            &acct,
            EpochSpec {
                new_mount: true,
                bridge: Some(Vec::new()),
                parent_mount: Some(pk.clone()),
                bridge_parent_mount: Some(pk),
                ..EpochSpec::default()
            },
        );
        let inner = with_child(&acct, &p, &c);
        let k1 = Deriver::new(&inner).epoch_keys(&c.space_id, 1).unwrap();
        assert!(k1.sek.ct_eq(&c.seks[1]));
        let k0 = walk_down(&inner, &c.space_id, k1).expect("through the bridge parent wrap");
        assert!(k0.sek.ct_eq(&c.sek0));
    }

    /// client.md C-8.4 step 3: `SEK_{e-1}` through the bridge key wrapped to this member in
    /// `HistoryBridge.wraps` (`BridgeKeyToMember`).
    #[test]
    fn bridge_member_wrap_step3() {
        let acct = AccountFixture::new("dev");
        let mut r = SpaceFixture::new(&acct);
        r.push_epoch(
            &acct,
            EpochSpec {
                recipients: vec![acct.primary_recipient()],
                new_mount: true,
                bridge: Some(vec![acct.primary_recipient()]),
                ..EpochSpec::default()
            },
        );
        let (inner, _) = r.inner_with_view(&acct);
        let k1 = Deriver::new(&inner).epoch_keys(&r.space_id, 1).unwrap();
        let k0 = walk_down(&inner, &r.space_id, k1).expect("through the member bridge wrap");
        assert!(k0.sek.ct_eq(&r.sek0));
    }

    /// client.md C-8.4 steps 2–3: a member added after a break opens the current epoch from
    /// its member entry and the pre-break epoch through the entry's `bridge` `KeyWrap`;
    /// without that wrap its first obtainable epoch is the break epoch (C-9.7 case 3).
    #[test]
    fn bridge_member_entry_wrap_step3() {
        let acct = AccountFixture::new("dev");
        for with_bridge in [true, false] {
            let mut r = SpaceFixture::new(&acct);
            let bk = r
                .push_epoch(
                    &acct,
                    EpochSpec {
                        recipients: vec![acct.primary_recipient()],
                        new_mount: true,
                        bridge: Some(vec![acct.primary_recipient()]),
                        ..EpochSpec::default()
                    },
                )
                .unwrap();
            let b = AccountFixture::new("b");
            r.add_member(&acct, &b, with_bridge.then_some((1, &bk)));
            let (inner, _) = r.inner_with_view(&b);
            let d = Deriver::new(&inner);
            let k1 = d.epoch_keys(&r.space_id, 1).expect("member entry wrap");
            assert!(k1.sek.ct_eq(&r.seks[1]));
            if with_bridge {
                let k0 = d.epoch_keys(&r.space_id, 0).expect("bridge key wrap");
                assert!(k0.sek.ct_eq(&r.sek0));
                assert_eq!(d.first_obtainable(&r.space_id), Some(0));
            } else {
                assert!(d.epoch_keys(&r.space_id, 0).is_none());
                assert_eq!(d.first_obtainable(&r.space_id), Some(1));
            }
        }
    }
}
