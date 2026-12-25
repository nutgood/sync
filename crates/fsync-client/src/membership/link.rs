//! Share links (client.md C-14.6; read-only in M1, C-22 SI-16): the link URL, and opening a
//! link without an account. The link client verifies the keyring and log like a member
//! (signers' chains fetched with link auth, C-23.5 item 9), unwraps `SEK` with the link KEM
//! key (C-8.4 step 5) and reads; it does not follow mounts.

use std::rc::Rc;

use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::LinkSecret;
use fsync_proto::ids::{self, MemberId, SpaceId};
use fsync_proto::json::{b64_decode, b64_encode};
use zeroize::Zeroizing;

use crate::error::Error;
use crate::host::{Host, WriteBatch};
use crate::inner::{Inner, SpaceCell};
use crate::store::{SpaceRecord, put_rec, table};
use crate::{DirEntry, LinkSpace, ReadStream, Space, SyncConfig};

/// The link a client was opened with (C-14.6 step 5).
pub(crate) struct LinkIdentity {
    /// `link_id = ids::link_id(kem_public)` (encoding.md E-4).
    pub link_id: MemberId,
    /// The link KEM key (`LinkSecret::kem_key_pair`).
    pub kem: KemKeyPair,
}

/// `<instance origin>/link/<hex(space_id)>#<B64(secret)>` (C-14.6 step 4).
pub(crate) fn link_url(origin: &str, s: &SpaceId, secret: &LinkSecret) -> String {
    format!(
        "{}/link/{}#{}",
        origin.trim_end_matches('/'),
        s.to_hex(),
        b64_encode(secret.expose_secret())
    )
}

/// Parses a link produced by [`link_url`].
pub(crate) fn parse_link(link: &str) -> Result<(SpaceId, LinkSecret), Error> {
    let bad = || Error::InvalidArgument("not a share link".into());
    let (main, frag) = link.trim().split_once('#').ok_or_else(bad)?;
    let (_, id) = main.rsplit_once("/link/").ok_or_else(bad)?;
    let s = SpaceId::from_hex(id).ok_or_else(bad)?;
    let raw = Zeroizing::new(b64_decode(frag).ok_or_else(bad)?);
    let secret = LinkSecret::from_slice(&raw).map_err(|_| bad())?;
    Ok((s, secret))
}

/// `Sync::open_link` (C-14.6 step 5): no account and no session; requests carry
/// `authorization: FSync-Link <B64(bearer)>`.
pub(crate) async fn open_link(
    config: SyncConfig,
    host: Host,
    link: &str,
) -> Result<LinkSpace, Error> {
    config.validate()?;
    let (s, secret) = parse_link(link)?;
    let inner = Inner::new(host, config);
    inner.db.check_schema().await?;
    crate::account::onboard::ensure_discovery(&inner).await?;
    let kem = secret.kem_key_pair();
    let link_id = ids::link_id(kem.public_key().as_bytes());
    *inner.api.link_bearer.borrow_mut() = Some(b64_encode(secret.bearer().expose_secret()));
    *inner.link.borrow_mut() = Some(Rc::new(LinkIdentity { link_id, kem }));
    crate::sync_loop::load_spaces(&inner).await?;
    if inner.space_cell(&s).is_none() {
        let rec = SpaceRecord::new(String::new(), Default::default(), None);
        let mut b = WriteBatch::default();
        put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
        inner.db.commit(b).await?;
        inner.spaces.borrow_mut().insert(s, SpaceCell::new(s, rec));
    }
    let ls = LinkSpace {
        space: Space { inner, id: s },
    };
    ls.sync().await?;
    Ok(ls)
}

impl LinkSpace {
    /// Verified confidentiality of this shared space.
    pub fn confidentiality(&self) -> Result<fsync_proto::Confidentiality, Error> {
        self.space.confidentiality()
    }

    /// The space.
    pub fn space_id(&self) -> SpaceId {
        self.space.id
    }

    /// Catches up with the server (keyring and log verified, C-15.3).
    pub async fn sync(&self) -> Result<(), Error> {
        let cell = self.space.cell()?;
        crate::sync_loop::catch_up(&self.space.inner, &cell).await
    }

    /// Lists a folder (C-11.3). A mount node is listed but not opened.
    pub async fn list(&self, path: &str) -> Result<Vec<DirEntry>, Error> {
        self.space.list(path).await
    }

    /// The node at `path`, if any.
    pub async fn node(&self, path: &str) -> Result<Option<crate::NodeId>, Error> {
        Ok(self.space.node(path).await?.map(|n| n.id()))
    }

    /// Streams `[start, end)` of the file at `path` (C-10.4); a mount reads as `NotFound`.
    pub async fn read(&self, path: &str, range: Option<(u64, u64)>) -> Result<ReadStream, Error> {
        let n = self.space.node(path).await?.ok_or(Error::NotFound)?;
        Ok(n.read(range))
    }

    /// Reads all of the file at `path`.
    pub async fn read_all(&self, path: &str) -> Result<Vec<u8>, Error> {
        self.read(path, None).await?.read_to_end().await
    }
}
