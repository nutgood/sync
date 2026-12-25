//! Keyring entry builders and `KeyringAppend` assembly (client.md C-8.5, C-18.5).

use std::collections::BTreeMap;

use fsync_crypto::kem::{KemKeyPair, KemPublicKey};
use fsync_crypto::secret::{BridgeKey, DedupKey, KeySeed, SpaceEpochKey, SpaceTagKey};
use fsync_crypto::sig::SigKeyPair;
use fsync_crypto::wrap::{SymWrapAd, kem_wrap, sym_wrap};
use fsync_proto::api::{KeyringAppend, SpaceCreate};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{self, AccountId, DeviceId, HEAD_0, Hash32, Head, KeyId, MemberId, SpaceId};
use fsync_proto::keyring::{
    EpochBody, GenesisBody, History, KeyWrap, KeyringBody, KeyringEntry, MemberKind, MemberRecord,
    MemberWrap, ParentWrap, Role, WrapType, WrapUse,
};
use fsync_proto::log::Batch;

use crate::config::{
    KEYRING_APPEND_MAX_BATCHES, KEYRING_APPEND_MAX_BYTES, KEYRING_APPEND_MAX_ENTRIES,
};
use crate::error::Error;

/// The signing identity of keyring entries.
pub(crate) struct Signer<'a> {
    pub account_id: AccountId,
    pub device_id: DeviceId,
    pub dsig: &'a SigKeyPair,
}

/// Where an entry goes: index, previous hash and the log anchor (C-8.5: the verified
/// position, which the server requires to be the current head).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Position {
    pub space_id: SpaceId,
    pub n: u32,
    pub prev: Hash32,
    pub log_seq: u64,
    pub log_head: Head,
}

/// C-8.5: fills the common fields and signs with
/// `dsig.sign(KeyringEntry::SIG_CTX, [signed_body])` (proto's `KeyringEntry::sign`).
pub(crate) fn sign_entry(
    pos: Position,
    body: KeyringBody,
    signer: &Signer<'_>,
) -> Result<KeyringEntry, Error> {
    let mut e = KeyringEntry {
        n: pos.n,
        sig: Bytes::default(),
        body,
        prev: pos.prev,
        suite: 1,
        log_seq: pos.log_seq,
        log_head: pos.log_head,
        space_id: pos.space_id,
        device_id: signer.device_id,
        account_id: signer.account_id,
    };
    e.sign(signer.dsig)?;
    Ok(e)
}

/// Who an epoch's `SEK` is wrapped to: a member and the public key of the account key
/// generation its record names (taken from the member's verified chain, C-8.5), or a link's
/// KEM key (`LinkKeys.kem_public`, C-14.6).
#[derive(Clone)]
pub(crate) struct Recipient {
    pub member: MemberId,
    pub key_id: KeyId,
    pub key_gen: u32,
    pub public: KemPublicKey,
    /// A link member (`EpochKeyToLink`/`BridgeKeyToLink` AD).
    pub link: bool,
}

impl Recipient {
    fn wrap(
        &self,
        space: &SpaceId,
        epoch: u32,
        used: WrapUse,
        secret: &[u8; 32],
    ) -> Result<MemberWrap, Error> {
        let mut w = MemberWrap {
            key_id: self.key_id,
            member: self.member,
            key_gen: self.key_gen,
            wrapped: Bytes::default(),
        };
        let kind = if self.link {
            MemberKind::Link
        } else {
            MemberKind::Person
        };
        let ad = w.ad(space, epoch, kind, used);
        w.wrapped = Bytes(kem_wrap(&self.public, secret, &ad)?);
        Ok(w)
    }
}

/// `MemberWrap` of `SEK_e` to a member (`EpochKeyToMember` / `EpochKeyToLink`).
pub(crate) fn member_wrap(
    space: &SpaceId,
    epoch: u32,
    r: &Recipient,
    secret: &[u8; 32],
) -> Result<MemberWrap, Error> {
    r.wrap(space, epoch, WrapUse::Epoch, secret)
}

/// `MemberWrap` of a bridge key `B_e` (`BridgeKeyToMember` / `BridgeKeyToLink`).
pub(crate) fn bridge_wrap(
    space: &SpaceId,
    epoch: u32,
    r: &Recipient,
    secret: &[u8; 32],
) -> Result<MemberWrap, Error> {
    r.wrap(space, epoch, WrapUse::Bridge, secret)
}

/// A `KeyWrap` of a `member` add (C-14.1): `sek` of `epoch` or the `bridge` key of break
/// `epoch`, to the added member's record key.
pub(crate) fn key_wrap(
    space: &SpaceId,
    r: &Recipient,
    t: WrapType,
    epoch: u32,
    secret: &[u8; 32],
) -> Result<KeyWrap, Error> {
    let used = match t {
        WrapType::Sek => WrapUse::Epoch,
        WrapType::Bridge => WrapUse::Bridge,
    };
    Ok(KeyWrap {
        r#type: t,
        epoch,
        wrapped: r.wrap(space, epoch, used, secret)?.wrapped,
    })
}

/// A `ParentWrap` of `secret` to the parent mount key `mount_public` (E-6.3): `SEK_e`
/// (`EpochKeyToParentMount`) or a bridge key (`BridgeKeyToParentMount`).
pub(crate) fn parent_wrap(
    space: &SpaceId,
    epoch: u32,
    parent: &SpaceId,
    mount_public: &[u8],
    secret: &[u8; 32],
    used: WrapUse,
) -> Result<ParentWrap, Error> {
    let mut w = ParentWrap {
        wrapped: Bytes::default(),
        mount_key_id: ids::mount_key_id(mount_public),
        mount_public: Bytes(mount_public.to_vec()),
    };
    let ad = w.ad(space, epoch, parent, used);
    let pk = KemPublicKey::from_bytes(mount_public)?;
    w.wrapped = Bytes(kem_wrap(&pk, secret, &ad)?);
    Ok(w)
}

/// A new epoch (C-8.5 `epoch` row; C-14.1, C-14.3, C-14.4).
pub(crate) struct EpochPlan<'a> {
    pub epoch: u32,
    /// `SEK_{e-1}`, boxed in the `HistoryWrap` or under the bridge key.
    pub prev_sek: &'a SpaceEpochKey,
    pub stk: SpaceTagKey,
    pub dk: DedupKey,
    pub mount_seed: KeySeed,
    /// Publish `mount_public` (a new mount pair).
    pub new_mount: bool,
    /// `SEK_e` to every non-inherited member and link.
    pub recipients: Vec<Recipient>,
    /// `Some(r)`: a `HistoryBridge` whose key goes to `r` (non-inherited members with
    /// `first_epoch < e`); `None`: a `HistoryWrap`.
    pub bridge: Option<Vec<Recipient>>,
    /// Mounted spaces: the parent and the mount key `parent_wrap` names (C-8.5 target).
    pub parent: Option<(SpaceId, Vec<u8>)>,
    /// Mounted bridges: the parent mount key of epoch `e-1`'s `parent_wrap`.
    pub bridge_parent_mount: Option<Vec<u8>>,
}

/// Builds the body of an [`EpochPlan`] with a fresh `SEK_e`; returns the body and the
/// epoch's secrets.
pub(crate) fn plan_epoch(
    space: &SpaceId,
    p: EpochPlan<'_>,
) -> Result<(EpochBody, EpochSecrets), Error> {
    let secrets = EpochSecrets {
        sek: SpaceEpochKey::generate()?,
        stk: p.stk,
        dk: p.dk,
        mount_seed: p.mount_seed,
    };
    let mount_public = p.new_mount.then(|| {
        KemKeyPair::from_seed(&secrets.mount_seed)
            .public_key()
            .as_bytes()
            .to_vec()
    });
    let wrap_prev = if p.bridge.is_some() {
        None
    } else {
        Some(p.prev_sek)
    };
    let mut body = epoch_body(
        space,
        p.epoch,
        &secrets,
        &p.recipients,
        wrap_prev,
        mount_public.as_deref(),
    )?;
    if let Some(to) = &p.bridge {
        let b = BridgeKey::generate()?;
        let r#box = sym_wrap(
            &b.as_aead_key(),
            p.prev_sek.expose_secret(),
            &SymWrapAd::Bridge {
                space_id: space.0,
                epoch: p.epoch,
            },
        )?;
        let mut wraps = Vec::with_capacity(to.len());
        for r in to {
            wraps.push(bridge_wrap(space, p.epoch, r, b.expose_secret())?);
        }
        wraps.sort_by_key(|w| w.member);
        let parent_wrap = match (&p.parent, &p.bridge_parent_mount) {
            (Some((ps, _)), Some(pk)) => Some(parent_wrap(
                space,
                p.epoch,
                ps,
                pk,
                b.expose_secret(),
                WrapUse::Bridge,
            )?),
            _ => None,
        };
        body.history = Some(History::Bridge {
            r#box,
            wraps,
            parent_wrap,
        });
    }
    if let Some((ps, pk)) = &p.parent {
        body.parent_wrap = Some(parent_wrap(
            space,
            p.epoch,
            ps,
            pk,
            secrets.sek.expose_secret(),
            WrapUse::Epoch,
        )?);
    }
    Ok((body, secrets))
}

/// The keys of a new epoch.
pub(crate) struct EpochSecrets {
    pub sek: SpaceEpochKey,
    pub stk: SpaceTagKey,
    pub dk: DedupKey,
    pub mount_seed: KeySeed,
}

/// An `epoch` body (C-8.5 table): wraps to every recipient (sorted by member), the three
/// `K_meta` wraps, and a `HistoryWrap` of the previous SEK when given. History bridges and
/// parent wraps are built by the membership code (C-14.1, C-14.3).
pub(crate) fn epoch_body(
    space: &SpaceId,
    epoch: u32,
    keys: &EpochSecrets,
    recipients: &[Recipient],
    prev_sek: Option<&SpaceEpochKey>,
    mount_public: Option<&[u8]>,
) -> Result<EpochBody, Error> {
    let mut wraps = Vec::with_capacity(recipients.len());
    for r in recipients {
        wraps.push(member_wrap(space, epoch, r, keys.sek.expose_secret())?);
    }
    wraps.sort_by_key(|w| w.member);
    let km = keys.sek.meta_key();
    let history = match prev_sek {
        None => None,
        Some(p) => Some(History::Wrap {
            r#box: sym_wrap(
                &keys.sek.history_key(),
                p.expose_secret(),
                &SymWrapAd::History {
                    space_id: space.0,
                    epoch,
                },
            )?,
        }),
    };
    Ok(EpochBody {
        epoch,
        wraps,
        dk_wrap: sym_wrap(
            &km,
            keys.dk.expose_secret(),
            &SymWrapAd::MetaDk {
                space_id: space.0,
                epoch,
            },
        )?,
        history,
        stk_wrap: sym_wrap(
            &km,
            keys.stk.expose_secret(),
            &SymWrapAd::MetaStk {
                space_id: space.0,
                epoch,
            },
        )?,
        mount_wrap: sym_wrap(
            &km,
            keys.mount_seed.expose_secret(),
            &SymWrapAd::MetaMountSeed {
                space_id: space.0,
                epoch,
            },
        )?,
        parent_wrap: None,
        mount_public: mount_public.map(|m| Bytes(m.to_vec())),
    })
}

/// A new root space (C-18.5 steps 1–3).
pub(crate) struct NewSpace {
    pub space_id: SpaceId,
    pub genesis: KeyringEntry,
    pub epoch0: KeyringEntry,
    pub secrets: EpochSecrets,
}

/// C-18.5: genesis (with `space_id = 0^16`, C-22 SI-3) and epoch 0.
pub(crate) fn new_space(
    confidentiality: fsync_proto::Confidentiality,
    namespace: &str,
    signer: &Signer<'_>,
    owner_key: &Recipient,
    chain_len: u32,
) -> Result<NewSpace, Error> {
    let secrets = EpochSecrets {
        sek: SpaceEpochKey::generate()?,
        stk: SpaceTagKey::generate()?,
        dk: DedupKey::generate()?,
        mount_seed: KeySeed::generate()?,
    };
    let mount = KemKeyPair::from_seed(&secrets.mount_seed);
    let owner = MemberRecord {
        kind: MemberKind::Person,
        link: None,
        role: Role::Owner,
        key_id: owner_key.key_id,
        member: owner_key.member,
        expires: None,
        key_gen: owner_key.key_gen,
        chain_len,
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: true,
    };
    let genesis = sign_entry(
        Position {
            space_id: SpaceId::default(),
            n: 0,
            prev: Hash32::default(),
            log_seq: 0,
            log_head: HEAD_0,
        },
        KeyringBody::Genesis(GenesisBody {
            confidentiality,
            parent: None,
            members: vec![owner],
            min_suite: 1,
            namespace: namespace.to_string(),
            mount_public: Bytes(mount.public_key().as_bytes().to_vec()),
        }),
        signer,
    )?;
    let space_id = ids::space_id(&genesis);
    let body = epoch_body(
        &space_id,
        0,
        &secrets,
        std::slice::from_ref(owner_key),
        None,
        None,
    )?;
    let epoch0 = sign_entry(
        Position {
            space_id,
            n: 1,
            prev: Hash32(genesis.hash().0),
            log_seq: 0,
            log_head: HEAD_0,
        },
        KeyringBody::Epoch(body),
        signer,
    )?;
    Ok(NewSpace {
        space_id,
        genesis,
        epoch0,
        secrets,
    })
}

/// The `POST /v1/spaces` body (C-18.5 step 5).
pub(crate) fn space_create_body(ns: &NewSpace) -> Vec<u8> {
    SpaceCreate {
        genesis: ns.genesis.clone(),
        epoch0: ns.epoch0.clone(),
    }
    .to_cbor()
}

/// C-8.5 size limits: 1..=4096 entries, 0..=256 batches, at most 33,554,432 encoded
/// bytes. Encodes the request or fails with `TxTooLarge` (nothing sent).
pub(crate) fn encode_append(
    entries: Vec<KeyringEntry>,
    batches: Vec<Batch>,
    expect: BTreeMap<SpaceId, Head>,
    lease_id: Option<String>,
) -> Result<Vec<u8>, Error> {
    if entries.is_empty() {
        return Err(Error::InvalidArgument(
            "a keyring append needs an entry".into(),
        ));
    }
    if entries.len() > KEYRING_APPEND_MAX_ENTRIES || batches.len() > KEYRING_APPEND_MAX_BATCHES {
        return Err(Error::TxTooLarge);
    }
    let b = KeyringAppend {
        expect,
        batches,
        entries,
        lease_id,
    }
    .to_cbor();
    if b.len() > KEYRING_APPEND_MAX_BYTES {
        return Err(Error::TxTooLarge);
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixtures::AccountFixture;
    use fsync_proto::keyring::state::{AtMinChainLen, KeyringState};
    use std::sync::Arc;

    /// client.md C-18.5 / C-22 SI-3: genesis carries `space_id = 0^16`, the ID is the hash
    /// of that encoding, and proto's `KeyringState` verifies both entries.
    #[test]
    fn new_space_verifies() {
        let f = AccountFixture::new("dev");
        let chain = Arc::new(f.chain());
        let ns = new_space(
            fsync_proto::Confidentiality::E2ee,
            "org.example.app",
            &f.keyring_signer(),
            &f.primary_recipient(),
            chain.len(),
        )
        .unwrap();
        assert!(ns.genesis.space_id.is_zero());
        assert_eq!(ns.space_id, ids::space_id_of_bytes(&ns.genesis.to_cbor()));
        let c = chain.clone();
        let look = AtMinChainLen(move |a: &AccountId| (*a == c.account_id()).then(|| c.clone()));
        let (mut st, _) = KeyringState::genesis(&ns.genesis.to_cbor(), &look).unwrap();
        st.apply(&ns.epoch0.to_cbor(), &look).unwrap();
        assert_eq!(st.space_id(), ns.space_id);
        assert_eq!(st.current_epoch(), Some(0));
        // The body round-trips through SpaceCreate::split_raw.
        let body = space_create_body(&ns);
        let (g, e) = SpaceCreate::split_raw(&body).unwrap();
        assert_eq!(g, ns.genesis.to_cbor().as_slice());
        assert_eq!(e, ns.epoch0.to_cbor().as_slice());
    }

    /// client.md C-8.5: size limits fail with `TxTooLarge` before sending.
    #[test]
    fn append_limits() {
        let f = AccountFixture::new("dev");
        let chain = f.chain();
        let ns = new_space(
            fsync_proto::Confidentiality::E2ee,
            "org.example.app",
            &f.keyring_signer(),
            &f.primary_recipient(),
            chain.len(),
        )
        .unwrap();
        assert!(encode_append(vec![], vec![], BTreeMap::new(), None).is_err());
        let ok = encode_append(vec![ns.epoch0.clone()], vec![], BTreeMap::new(), None);
        assert!(ok.is_ok());
        let many = vec![ns.epoch0.clone(); KEYRING_APPEND_MAX_ENTRIES + 1];
        assert!(matches!(
            encode_append(many, vec![], BTreeMap::new(), None),
            Err(Error::TxTooLarge)
        ));
        // 33,554,432 bytes: ~ 6 KiB per epoch entry with a 1.2 KiB wrap.
        let per = ns.epoch0.to_cbor().len();
        let n = KEYRING_APPEND_MAX_BYTES / per + 1;
        if n <= KEYRING_APPEND_MAX_ENTRIES {
            assert!(matches!(
                encode_append(vec![ns.epoch0.clone(); n], vec![], BTreeMap::new(), None),
                Err(Error::TxTooLarge)
            ));
        }
    }
}
