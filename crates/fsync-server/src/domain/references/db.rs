//! One transactional graph over ordered keys. Large signed bytes live once in the
//! event log. Index rows carry only tiny pointers and endpoint preconditions.
use super::*;
use crate::store::{
    K, Table,
    tables::{decode_row, encode_row},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) const T: Table = Table::Reference;
pub(super) type DbResult<T> = Result<T, StoreError>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Library {
    pub owner: AccountId,
    pub source: SpaceId,
    pub namespace: String,
    pub readable: bool,
    pub retention: u64,
    pub sequence: u64,
    pub digest: Hash32,
    pub cut: u64,
    pub checkpoint: Option<u64>,
    pub published: u64,
}

impl Library {
    pub fn head(&self) -> Head {
        Head {
            sequence: self.sequence,
            digest: self.digest,
        }
    }
    pub fn append(
        &mut self,
        tx: &mut (impl WriteTx + ?Sized),
        id: LibraryId,
        event: Change,
        control: Option<Hash32>,
    ) -> DbResult<()> {
        self.cut = self.cut.checked_add(1).ok_or(StoreError::TooLarge)?;
        if let Some(record) = control {
            let next = self.head().advance(record).ok_or(StoreError::TooLarge)?;
            self.sequence = next.sequence;
            self.digest = next.digest;
        }
        put_cbor(tx, event_key(id, self.cut), &event)?;
        put(tx, key(LIBRARY, id), self)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Object {
    pub generation: u64,
    pub revision: Hash32,
    pub event: u64,
    pub trashed: Option<(Ms, Hash32)>,
    pub purged: bool,
    // Distribution lineage for the current revision, independent of cleanup.
    pub distribution: Option<RefId>,
    pub distributed_at: u64,
    pub distributed_by: u64,
    pub generation_root: Option<Hash32>,
    #[serde(default)]
    pub individual: bool,
}

impl Object {
    pub fn live(&self, endpoint: &Endpoint) -> bool {
        !self.purged && self.trashed.is_none() && self.generation == endpoint.incarnation
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Album {
    pub generation: u64,
    pub event: u64,
    pub audience: SpaceId,
    pub closed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Relation {
    pub event: u64,
    pub grants: bool,
    pub closed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Association {
    pub event: u64,
    pub attributes: u64,
    pub attribute_hash: Hash32,
    pub refresh: Option<u64>,
    pub closed: bool,
}

// A discriminator precedes each fixed width tuple. Never concatenate variable
// length user input into a key. The library id is the first component except
// in the single-space enrollment index and the global maintenance queue.
pub(super) const LIBRARY: u8 = 1;
pub(super) const EVENT: u8 = 2;
pub(super) const RECEIPT: u8 = 3;
pub(super) const ORIGIN: u8 = 4;
pub(super) const OBJECT: u8 = 5;
pub(super) const ALBUM: u8 = 6;
pub(super) const RELATION: u8 = 7;
pub(super) const LINK: u8 = 8;
pub(super) const BY_OBJECT: u8 = 9;
pub(super) const BY_ALBUM: u8 = 10;
pub(super) const BY_POLICY: u8 = 11;
pub(super) const BY_AUDIENCE: u8 = 12;
pub(super) const MEDIA: u8 = 13;
pub(super) const CLEANUP: u8 = 14;
pub(super) const CERTIFICATE: u8 = 15;
pub(super) const DIRECT: u8 = 16;
pub(super) const DIRECT_OBJECT: u8 = 17;
pub(super) const DIRECT_AUDIENCE: u8 = 18;
pub(super) const GENERATION: u8 = 19;
pub(super) const DELIVERY: u8 = 20;
pub(super) const WRAP: u8 = 21;
pub(super) const AUDIENCES: u8 = 22;
pub(super) const PATHS: u8 = 23;
pub(super) const PROOF: u8 = 24;
pub(super) const PUBLICATION: u8 = 25;
const DEADLINE: u8 = 26;
const DEADLINE_BY_SPACE: u8 = 27;
pub(super) const CLOSED: u8 = 28;
pub(super) const ARCHIVE: u8 = 29;
pub(super) const GENERATION_DELIVERY: u8 = 30;
// Keep the last discriminator in the bounded source purge.
pub(super) const LAST: u8 = GENERATION_DELIVERY;

pub(super) fn set_deadline(
    tx: &mut (impl WriteTx + ?Sized),
    id: LibraryId,
    space: SpaceId,
    expires: Option<u64>,
) -> DbResult<()> {
    let at = key(DEADLINE_BY_SPACE, id).id(&space.0);
    let by_time = |n| key(DEADLINE, id).u64(n).id(&space.0);
    let old = cbor::<u64>(tx, at.clone())?;
    if old == expires {
        return Ok(());
    }
    if let Some(n) = old {
        tx.delete(T, by_time(n).as_slice())?;
    }
    if let Some(n) = expires {
        put_cbor(tx, at, &n)?;
        put_cbor(tx, by_time(n), &n)?;
    } else {
        tx.delete(T, at.as_slice())?;
    }
    Ok(())
}

pub(super) fn check_deadline(tx: &mut dyn WriteTx, id: LibraryId, now: Ms) -> ApiResult<()> {
    let mut end = Vec::new();
    let prefix = key(DEADLINE, id);
    if let Some((_, v)) = tx
        .scan(
            T,
            KeyRange::prefix(prefix.as_slice(), &mut end),
            1,
            Dir::Asc,
        )?
        .pop()
        && decode::<u64>(&v)? <= now.max(0) as u64
    {
        return Err(changed());
    }
    Ok(())
}

// Neighbouring paths for the same object let a subscriber resume without
// materializing an unbounded set of all revisions already sent.
pub(super) fn path_key(id: LibraryId, object: RefId, kind: Recipient, token: RefId) -> K {
    alias(PATHS, id, object).id(&[kind as u8]).id(&token.0)
}
pub(super) fn audience_key(id: LibraryId, space: SpaceId) -> K {
    key(AUDIENCES, id).id(&space.0)
}

pub(super) fn key(kind: u8, id: LibraryId) -> K {
    K::new().id(&[kind]).id(&id.0)
}
pub(super) fn origin(space: SpaceId) -> K {
    K::new().id(&[ORIGIN]).id(&space.0)
}
pub(super) fn alias(kind: u8, id: LibraryId, entity: RefId) -> K {
    key(kind, id).id(&entity.0)
}
pub(super) fn event_key(id: LibraryId, cut: u64) -> K {
    key(EVENT, id).u64(cut)
}
pub(super) fn endpoint(kind: u8, id: LibraryId, ep: &Endpoint) -> K {
    alias(kind, id, ep.id).u64(ep.incarnation)
}
pub(super) fn by_object(id: LibraryId, k: &LinkKey) -> K {
    endpoint(BY_OBJECT, id, &k.object)
        .id(&k.policy.0)
        .id(&k.collection.id.0)
        .u64(k.collection.incarnation)
}
pub(super) fn by_album(id: LibraryId, k: &LinkKey) -> K {
    endpoint(BY_ALBUM, id, &k.collection)
        .id(&k.policy.0)
        .id(&k.object.id.0)
        .u64(k.object.incarnation)
}
pub(super) fn by_policy(id: LibraryId, k: &LinkKey) -> K {
    alias(BY_POLICY, id, k.policy).id(&k.id.0)
}

pub(super) fn load<V: DeserializeOwned>(
    tx: &mut (impl ReadTx + ?Sized),
    k: K,
) -> DbResult<Option<V>> {
    tx.get(T, k.as_slice())?
        .map(|b| decode_row(T, &b))
        .transpose()
}
pub(super) fn put<V: Serialize>(tx: &mut (impl WriteTx + ?Sized), k: K, v: &V) -> DbResult<()> {
    tx.put(T, k.as_slice(), &encode_row(T, v)?)
}
pub(super) fn decode<V: Decode>(bytes: &[u8]) -> DbResult<V> {
    fsync_proto::from_slice(bytes).map_err(|e| StoreError::corrupt(T, e.to_string()))
}
pub(super) fn cbor<V: Decode>(tx: &mut (impl ReadTx + ?Sized), k: K) -> DbResult<Option<V>> {
    tx.get(T, k.as_slice())?.map(|b| decode(&b)).transpose()
}
pub(super) fn put_cbor<V: Encode>(tx: &mut (impl WriteTx + ?Sized), k: K, v: &V) -> DbResult<()> {
    tx.put(T, k.as_slice(), &v.to_cbor())
}
pub(super) fn bad() -> StoreError {
    StoreError::corrupt(T, "inconsistent shared reference index")
}
pub(super) fn signed(tx: &mut (impl ReadTx + ?Sized), id: LibraryId, cut: u64) -> DbResult<Signed> {
    match cbor(tx, event_key(id, cut))? {
        Some(Change::Operation(bytes)) => decode(&bytes.0),
        _ => Err(bad()),
    }
}
pub(super) fn link(tx: &mut (impl ReadTx + ?Sized), id: LibraryId, cut: u64) -> DbResult<Link> {
    match signed(tx, id, cut)?.statement.action {
        Action::Link(l) => Ok(l),
        _ => Err(bad()),
    }
}
pub(super) fn grant(tx: &mut (impl ReadTx + ?Sized), id: LibraryId, cut: u64) -> DbResult<Direct> {
    match signed(tx, id, cut)?.statement.action {
        Action::Grant(g) => Ok(g),
        _ => Err(bad()),
    }
}
