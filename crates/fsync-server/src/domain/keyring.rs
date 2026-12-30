//! Keyring append incl. space creation (server.md S-9.3, S-9.3.1-S-9.3.3, S-10.5.1,
//! S-10.5.5; spec 7.3-7.7, 7.9, 6.1, 6.7).
//!
//! [`append_keyring`] is `POST /v1/keyring` and realtime `KEYRING_APPEND`;
//! [`create_space`] is `POST /v1/spaces`. Both run [`append_tx`] in one transaction under
//! the sequencers of every space they touch, including every mounted descendant
//! (S-2.3), and publish their events before releasing them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use fsync_proto::ErrorCode;
use fsync_proto::api::{
    BatchPosition, KeyringAppend, KeyringAppendResponse, KeyringPosition, SpaceCreate,
};
use fsync_proto::chain::state::AccountState;
use fsync_proto::ids::{self, AccountId, EntryHash, HEAD_0, Head, MemberId, SpaceId};
use fsync_proto::keyring::state::{
    Applied, AppliedEntry, CurrentDevices, KeyringError, KeyringState, SignerError, SignerLookup,
    check_key_ref_for, check_mounted_genesis,
};
use fsync_proto::keyring::{KeyringBody, KeyringEntry, MemberBody, MemberKind, MemberRecord, Role};
use fsync_proto::log::Batch;

use crate::clock::{DAY, Ms};
use crate::config::is_valid_namespace;
use crate::domain::commit::{self, Caller, CommitEffects, Pruning, check_lease, commit_batch_tx};
use crate::domain::manifests::{check_manifest_ref, ref_manifest};
use crate::domain::state::{Need, authorize_space, space_tree};
use crate::domain::usage;
use crate::error::{ApiError, ApiResult};
use crate::hub::{NotifyKind, SpaceEvent};
use crate::state::{AppState, Effect};
use crate::store::tables::{
    self, AccountKind, AccountStatus, CheckpointRow, HeadRow, InviteRow, KeyringRow, MemberRow,
    SpaceRow,
};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, WriteTx, run_read};
use crate::workers::Worker;

/// `max_keyring_append_bytes` (S-9.3 request limits, SI-57).
pub const MAX_KEYRING_APPEND_BYTES: usize = 33_554_432;
/// Most entries in one request.
pub const MAX_ENTRIES: usize = 4096;
/// Most batches in one request.
pub const MAX_BATCHES: usize = 256;
/// Mount depth limit (root = 0, S-9.3.1 genesis).
pub const MAX_MOUNT_DEPTH: u32 = 16;
/// Invite lifetime limit (S-9.3.1 `invite`).
pub const MAX_INVITE_LIFETIME_MS: Ms = 90 * DAY;
/// Attempts when a mount appears between locking and the transaction (S-9.3).
const LOCK_ATTEMPTS: usize = 3;
/// Largest single keyring entry (implementation note server-review-1): one entry always
/// fits a `GET .../keyring` page and a realtime `KEYRING` message.
pub const MAX_ENTRY_BYTES: usize = 16 << 20;
/// Largest `policy` entry, and its `min_engine` map (implementation note server-review-1;
/// `KeyringState` keeps every policy, encoding.md E-21).
pub const MAX_POLICY_ENTRY_BYTES: usize = 64 << 10;
pub const MAX_POLICY_ENGINES: usize = 64;
pub const MAX_ENGINE_NAME_BYTES: usize = 64;
/// Most `MemberWrap`s in an invite's `secret` (one per admin; `KeyringState` keeps every
/// invite body).
pub const MAX_INVITE_SECRET_WRAPS: usize = 4096;
/// Entries (or batches) of a `KeyringAppend` per extra rate-limit token (DOS-2).
const ENTRIES_PER_TOKEN: usize = 32;

/// Per-entry size limits (implementation note server-review-1), checked at decoding.
fn entry_limits(pe: &ParsedEntry) -> ApiResult<()> {
    if pe.bytes.len() > MAX_ENTRY_BYTES {
        return Err(ApiError::invalid("keyring entry larger than 16 MiB"));
    }
    if let KeyringBody::Invite(fsync_proto::keyring::InviteBody::Create(c)) = &pe.entry.body
        && c.secret
            .as_ref()
            .is_some_and(|s| s.len() > MAX_INVITE_SECRET_WRAPS)
    {
        return Err(ApiError::invalid(
            "an invite secret has at most 4,096 wraps",
        ));
    }
    if let KeyringBody::Policy(p) = &pe.entry.body {
        if pe.bytes.len() > MAX_POLICY_ENTRY_BYTES {
            return Err(ApiError::invalid("policy entry larger than 64 KiB"));
        }
        if p.min_engine.len() > MAX_POLICY_ENGINES
            || p.min_engine.keys().any(|k| k.len() > MAX_ENGINE_NAME_BYTES)
        {
            return Err(ApiError::invalid(
                "a policy names at most 64 engines of at most 64 bytes",
            ));
        }
    }
    Ok(())
}

/// One decoded entry with its canonical bytes and the space it extends.
#[derive(Clone, Debug)]
pub struct ParsedEntry {
    pub bytes: Bytes,
    pub entry: KeyringEntry,
    /// The derived id for genesis entries, else `entry.space_id`.
    pub space: [u8; 16],
}

/// A decoded request (S-9.3 step 1).
#[derive(Clone, Debug)]
pub struct Parsed {
    pub entries: Vec<ParsedEntry>,
    pub batches: Vec<(Bytes, [u8; 16])>,
    pub expect: BTreeMap<[u8; 16], [u8; 32]>,
    pub lease_id: Option<String>,
}

fn parse_entry(b: &[u8]) -> ApiResult<ParsedEntry> {
    let entry: KeyringEntry =
        fsync_proto::from_slice(b).map_err(|d| ApiError::invalid(format!("keyring entry: {d}")))?;
    let space = if entry.n == 0 {
        ids::space_id_of_bytes(b).0
    } else {
        entry.space_id.0
    };
    let pe = ParsedEntry {
        bytes: Bytes::copy_from_slice(b),
        entry,
        space,
    };
    entry_limits(&pe)?;
    Ok(pe)
}

impl Parsed {
    /// `KeyringAppend::decode_canonical` plus the three request limits (S-9.3 step 1).
    pub fn keyring_append(body: &[u8]) -> ApiResult<Parsed> {
        if body.len() > MAX_KEYRING_APPEND_BYTES {
            return Err(ApiError::invalid(
                "KeyringAppend larger than 33,554,432 bytes",
            ));
        }
        let raw = KeyringAppend::decode_raw(body)
            .map_err(|d| ApiError::invalid(format!("KeyringAppend: {d}")))?;
        if raw.entries.is_empty() || raw.entries.len() > MAX_ENTRIES {
            return Err(ApiError::invalid("a KeyringAppend has 1..=4096 entries"));
        }
        if raw.batches.len() > MAX_BATCHES {
            return Err(ApiError::invalid("a KeyringAppend has at most 256 batches"));
        }
        let entries = raw
            .entries
            .iter()
            .map(|b| parse_entry(b))
            .collect::<ApiResult<Vec<_>>>()?;
        let mut batches = Vec::with_capacity(raw.batches.len());
        for b in &raw.batches {
            if b.len() > fsync_proto::log::MAX_BATCH_BYTES {
                return Err(ApiError::new(ErrorCode::BatchTooLarge));
            }
            let batch: Batch =
                fsync_proto::from_slice(b).map_err(|d| ApiError::invalid(format!("batch: {d}")))?;
            batches.push((Bytes::copy_from_slice(b), batch.space_id.0));
        }
        Ok(Parsed {
            entries,
            batches,
            expect: raw.expect.iter().map(|(k, v)| (k.0, v.0)).collect(),
            lease_id: raw.lease_id,
        })
    }

    /// `SpaceCreate = [genesis, epoch0]` (S-10.5.1).
    pub fn space_create(body: &[u8]) -> ApiResult<Parsed> {
        let (g, e) = SpaceCreate::split_raw(body)
            .map_err(|d| ApiError::invalid(format!("SpaceCreate: {d}")))?;
        let g = parse_entry(g)?;
        let e = parse_entry(e)?;
        if g.entry.n != 0 {
            return Err(ApiError::invalid(
                "the first entry must be the genesis entry",
            ));
        }
        if e.space != g.space {
            return Err(ApiError::invalid("epoch 0 names another space"));
        }
        Ok(Parsed {
            entries: vec![g, e],
            batches: Vec::new(),
            expect: BTreeMap::new(),
            lease_id: None,
        })
    }

    /// Every space named by an entry, a batch, `expect`, or as a genesis parent.
    pub fn named_spaces(&self) -> BTreeSet<[u8; 16]> {
        let mut s: BTreeSet<[u8; 16]> = self.entries.iter().map(|e| e.space).collect();
        for e in &self.entries {
            if let KeyringBody::Genesis(g) = &e.entry.body
                && let Some(p) = g.parent
            {
                s.insert(p.0);
            }
        }
        s.extend(self.batches.iter().map(|(_, s)| *s));
        s.extend(self.expect.keys().copied());
        s
    }
}

/// Which call runs [`append_tx`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `POST /v1/keyring`, realtime `KEYRING_APPEND`.
    Keyring,
    /// `POST /v1/spaces` (S-10.5.1).
    SpaceCreate,
    /// Atomically bind the first application home with the genesis.
    HomeCreate,
}

/// Error of one attempt: a protocol error, or "a mount appeared, lock again".
#[derive(Debug)]
pub enum AppendError {
    Api(ApiError),
    Relock,
}

impl From<ApiError> for AppendError {
    fn from(e: ApiError) -> Self {
        AppendError::Api(e)
    }
}

impl From<StoreError> for AppendError {
    fn from(e: StoreError) -> Self {
        AppendError::Api(e.into())
    }
}

type AResult<T> = Result<T, AppendError>;

fn map_keyring_error(e: KeyringError) -> ApiError {
    match e {
        KeyringError::NotAdmin => ApiError::new(ErrorCode::NotAdmin),
        KeyringError::Suite => ApiError::new(ErrorCode::SuiteRejected),
        KeyringError::BadSignature => {
            ApiError::unauthorized().detail("bad keyring entry signature")
        }
        KeyringError::Signer(s) => ApiError::unauthorized().detail(format!("keyring signer: {s}")),
        KeyringError::Stale { expected_n } => {
            ApiError::new(ErrorCode::StaleKeyring).keyring_n(expected_n)
        }
        KeyringError::WrongSpace => ApiError::invalid("keyring entry names another space"),
        KeyringError::Malformed(d) => ApiError::invalid(format!("keyring entry: {d}")),
        KeyringError::Rule(r) => ApiError::invalid(format!("keyring rule: {r}")),
    }
}

/// The state of one space while a request applies (S-9.3 step 6).
struct Work {
    state: KeyringState,
    /// Keyring length before the request (0 for a space created by it).
    start_len: u32,
    /// `(seq, head)` before the request's batches (entry anchors, S-9.3 step 6.2b).
    seq: u64,
    head: [u8; 32],
    created: bool,
    /// Entries of this request: `(request position, applied, bytes, account)`.
    applied: Vec<(usize, AppliedEntry, Bytes)>,
}

/// One `member` entry of the request (S-9.3.2).
#[derive(Clone, Debug)]
struct Change {
    pos: usize,
    space: [u8; 16],
    subject: MemberId,
    action: Action,
    /// Role for add/change; `None` for remove.
    role: Option<Role>,
    /// Directness (`record.inherited`, or `before.inherited` of a removal).
    inherited: bool,
    kind: MemberKind,
    /// A direct `MemberAdd` with `wraps = []` (K9).
    historyless: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Action {
    Add,
    Remove,
    Change,
}

fn member_row(r: &MemberRecord, added_n: u32) -> MemberRow {
    MemberRow {
        kind: r.kind.as_str().to_string(),
        role: r.role.as_str().to_string(),
        checkpointer: r.checkpointer,
        key_id: (r.kind != MemberKind::Link).then_some(r.key_id.0),
        inherited: r.inherited,
        expiry_ms: r.expires.map(secs_to_ms),
        writer_limit: r.byte_limit,
        added_n,
    }
}

fn secs_to_ms(s: u64) -> Ms {
    i64::try_from(s)
        .unwrap_or(i64::MAX / 1000)
        .saturating_mul(1000)
}

/// K10 (S-9.3.1): a person/machine record's account-key reference against the subject's
/// current chain (`chain_len <= len`, generation present at prefix `chain_len`, and for
/// `account-key` the same public key).
fn check_k10(
    profile: fsync_proto::Confidentiality,
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    r: &MemberRecord,
    public: Option<&[u8]>,
) -> ApiResult<()> {
    if r.kind == MemberKind::Link {
        return Ok(());
    }
    let subject = AccountId::from(r.member);
    let chain = state
        .chains
        .load(tx, &subject.0)?
        .ok_or_else(|| ApiError::invalid("member account has no chain"))?;
    check_key_ref_for(
        profile,
        &chain,
        &subject,
        &r.key_id,
        r.key_gen,
        r.chain_len,
        public,
    )
    .map(|_| ())
    .map_err(|e| ApiError::invalid(format!("account-key reference (K10): {e}")))
}

/// Person, machine and link rules of a record being added (S-9.3.1 `member` add and the
/// root genesis member rules). `registered_by`: the chain that must register a machine.
fn check_new_record(
    profile: fsync_proto::Confidentiality,
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    r: &MemberRecord,
    registered_by: &AccountState,
    now: Ms,
) -> ApiResult<()> {
    match r.kind {
        MemberKind::Person => {
            let a = tables::account::T
                .get(tx, &tables::account::key(&r.member.0))?
                .filter(|a| a.status == AccountStatus::Active && a.kind == AccountKind::Person)
                .ok_or_else(|| {
                    ApiError::invalid("a person member must be an active person account")
                })?;
            let _ = a;
            check_k10(profile, state, tx, r, None)
        }
        MemberKind::Machine => {
            let account = tables::account::T
                .get(tx, &tables::account::key(&r.member.0))?
                .filter(|a| a.kind == AccountKind::Machine && a.status == AccountStatus::Active)
                .ok_or_else(|| ApiError::invalid("a machine member must be a machine account"))?;
            if !matches!(r.role, Role::Reader | Role::Writer) {
                return Err(ApiError::invalid(
                    "machines are readers or writers (spec 7.9)",
                ));
            }
            match r.expires {
                Some(e) if secs_to_ms(e) > now => {}
                _ => {
                    return Err(ApiError::invalid(
                        "a machine member needs a future expiry (spec 7.9)",
                    ));
                }
            }
            if account.owner != Some(registered_by.account_id().0)
                || !registered_by.machine_registered(&AccountId::from(r.member))
            {
                return Err(ApiError::invalid(
                    "the machine account is not registered in the signer's chain (spec 7.9)",
                ));
            }
            check_k10(profile, state, tx, r, None)
        }
        MemberKind::Server => Err(ApiError::invalid(
            "a server grant requires an approved native import",
        )),
        MemberKind::Link => {
            if r.inherited {
                return Err(ApiError::invalid("links are never inherited (K11)"));
            }
            if !matches!(r.role, Role::Reader | Role::Writer) {
                return Err(ApiError::invalid("links are readers or writers"));
            }
            let l = r
                .link
                .as_ref()
                .ok_or_else(|| ApiError::invalid("link member without keys"))?;
            if tables::link_token::T.exists(tx, &tables::link_token::key(&l.bearer_hash.0))? {
                return Err(ApiError::invalid("this link bearer is already in use"));
            }
            Ok(())
        }
    }
}

fn put_member(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    r: &MemberRecord,
    added_n: u32,
) -> Result<(), StoreError> {
    tables::member::T.put(
        tx,
        &tables::member::key(space, &r.member.0),
        &member_row(r, added_n),
    )?;
    match r.kind {
        MemberKind::Link => {
            if let Some(l) = &r.link {
                tables::link_token_by_space::T.put(
                    tx,
                    &tables::link_token_by_space::key(space, &l.bearer_hash.0),
                    &tables::Empty {},
                )?;
                tables::link_token::T.put(
                    tx,
                    &tables::link_token::key(&l.bearer_hash.0),
                    &tables::LinkTokenRow {
                        space_id: *space,
                        link_id: r.member.0,
                    },
                )?;
            }
        }
        _ => tables::account_space::T.put(
            tx,
            &tables::account_space::key(&r.member.0, space),
            &tables::Empty {},
        )?,
    }
    Ok(())
}

/// Mount depth of an existing space (root = 0).
fn mount_depth(tx: &mut (impl ReadTx + ?Sized), space: &[u8; 16]) -> Result<u32, StoreError> {
    let mut d = 0;
    let mut cur = *space;
    while let Some(p) = tables::space::T
        .get(tx, &tables::space::key(&cur))?
        .and_then(|r| r.parent)
    {
        d += 1;
        if d > MAX_MOUNT_DEPTH + 1 {
            break;
        }
        cur = p;
    }
    Ok(d)
}

/// `root` and the active spaces mounted beneath it (transitively). `space_child` rows of a
/// deleted space stay until purge (S-9.13); a deleted space and its subtree are not part of
/// desc(T) (note server-spaces-2), so a deleted child never freezes its ancestors'
/// membership.
fn active_tree(
    tx: &mut (impl ReadTx + ?Sized),
    root: [u8; 16],
) -> Result<Vec<[u8; 16]>, StoreError> {
    let mut out = Vec::new();
    let tree = space_tree(tx, root)?;
    for page in tree.chunks(512) {
        tx.prefetch(
            &mut page
                .iter()
                .filter(|&&s| s != root)
                .map(|s| (tables::space::TABLE, tables::space::key(s))),
        )?;
        for &s in page {
            if s == root || is_active(tx, &s)? {
                out.push(s);
            }
        }
    }
    // A deleted space's subtree is deleted with it (S-9.13), so dropping each non-active
    // space individually drops whole subtrees.
    Ok(out)
}

fn is_active(tx: &mut (impl ReadTx + ?Sized), space: &[u8; 16]) -> Result<bool, StoreError> {
    Ok(tables::space::T
        .get(tx, &tables::space::key(space))?
        .is_some_and(|r| r.status == "active"))
}

/// The active spaces mounted beneath `roots` (transitively), from the store.
fn descendants_of(
    tx: &mut (impl ReadTx + ?Sized),
    roots: &BTreeSet<[u8; 16]>,
) -> Result<BTreeSet<[u8; 16]>, StoreError> {
    let mut out = BTreeSet::new();
    for r in roots {
        if is_active(tx, r)? {
            out.extend(active_tree(tx, *r)?);
        }
    }
    Ok(out)
}

/// The invite email as stored for comparison (S-9.9: ASCII-lowercased, otherwise exact).
pub fn email_lc(email: &str) -> String {
    email.to_ascii_lowercase()
}

/// Accounts whose verified email matches (`email_index`, S-11.5 `invite_received`).
pub fn accounts_with_email(
    tx: &mut (impl ReadTx + ?Sized),
    email_lc: &str,
) -> Result<Vec<[u8; 32]>, StoreError> {
    let prefix = crate::store::K::new().str(email_lc).into_vec();
    let mut buf = Vec::new();
    let keys = tables::email_index::T.scan_keys(
        tx,
        KeyRange::prefix(&prefix, &mut buf),
        1000,
        Dir::Asc,
    )?;
    keys.iter()
        .map(|k| Ok(tables::email_index::decode_key(k)?.account_id))
        .collect()
}

/// Keyring entries whose signatures [`precheck`] verified, as `(entry hash, signer key
/// fingerprint)` (DOS-2, implementation note server-review-1): the writer applies the same
/// bytes without repeating the ML-DSA/P-384 check (proto `SignerLookup::sig_preverified`).
/// Device validity, key holding and every rule still run in the writer.
#[derive(Clone, Debug, Default)]
pub struct SigCache(BTreeSet<([u8; 32], [u8; 32])>);

impl SigCache {
    fn contains(&self, entry: &[u8], pk: &fsync_crypto::sig::SigPublicKey) -> bool {
        self.0
            .contains(&(ids::keyring_entry_hash(entry).0, pk.fingerprint()))
    }
}

/// The writer's signer policy: [`CurrentDevices`] plus the pre-check's verified signatures.
struct WriterLookup<'a, F> {
    current: CurrentDevices<F>,
    verified: &'a SigCache,
}

impl<F: Fn(&AccountId) -> Option<Arc<AccountState>>> SignerLookup for WriterLookup<'_, F> {
    fn signer_key(
        &self,
        account: &AccountId,
        device: &fsync_proto::ids::DeviceId,
        min_chain_len: u32,
    ) -> Result<fsync_crypto::sig::SigPublicKey, SignerError> {
        self.current.signer_key(account, device, min_chain_len)
    }

    fn check_key_held(
        &self,
        account: &AccountId,
        device: &fsync_proto::ids::DeviceId,
        key_id: &fsync_proto::ids::KeyId,
        key_gen: u32,
        min_chain_len: u32,
    ) -> Result<(), SignerError> {
        self.current
            .check_key_held(account, device, key_id, key_gen, min_chain_len)
    }

    fn sig_preverified(&self, entry: &[u8], pk: &fsync_crypto::sig::SigPublicKey) -> bool {
        self.verified.contains(entry, pk)
    }
}

/// Everything one request does inside its transaction (S-9.3 steps 2-11). Returns the
/// response and the effects, or `Relock` when a mounted descendant appeared that is not
/// in `locked`. `verified` names the entries whose signatures [`precheck`] verified.
#[allow(clippy::too_many_arguments)]
pub fn append_tx(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    caller: &Caller,
    req: &Parsed,
    mode: Mode,
    locked: &BTreeSet<[u8; 16]>,
    verified: &SigCache,
    now: Ms,
) -> AResult<(KeyringAppendResponse, Vec<Effect>)> {
    let session = caller.ctx()?.clone();
    let named = req.named_spaces();
    // Lock completeness: every existing mounted descendant must be locked (S-9.3).
    let desc = descendants_of(tx, &named)?;
    if desc.iter().any(|s| !locked.contains(s)) {
        return Err(AppendError::Relock);
    }

    let mut active = match pre_steps(state, tx, caller, req, mode, now)? {
        Pre::Replay(r) => return Ok((r, Vec::new())),
        Pre::Go(active) => active,
    };

    // Step 6: entries in array order.
    let chain = state
        .chains
        .load(tx, &session.account_id)?
        .ok_or_else(ApiError::unauthorized)?;
    let me = AccountId(session.account_id);
    let chain_for_lookup = chain.clone();
    let lookup = WriterLookup {
        current: CurrentDevices(move |a: &AccountId| (*a == me).then(|| chain_for_lookup.clone())),
        verified,
    };
    let mut parent_checks: Vec<ParentKeyCheck> = Vec::new();
    let mut works: BTreeMap<[u8; 16], Work> = BTreeMap::new();
    let mut order: Vec<[u8; 16]> = Vec::new();
    let mut changes: Vec<Change> = Vec::new();
    let mut notifies: Vec<Effect> = Vec::new();
    let mut removed: BTreeMap<[u8; 16], Vec<[u8; 32]>> = BTreeMap::new();
    let mut kick_ns = false;

    for (pos, pe) in req.entries.iter().enumerate() {
        let e = &pe.entry;
        let space = pe.space;
        // 6.1
        if e.account_id.0 != session.account_id {
            return Err(ApiError::unauthorized()
                .detail("keyring entries must be signed by the session's account")
                .into());
        }
        if !order.contains(&space) {
            order.push(space);
        }
        if e.n == 0 {
            if works.contains_key(&space) {
                return Err(ApiError::new(ErrorCode::StaleKeyring)
                    .keyring_n(works[&space].state.len())
                    .into());
            }
            let created: BTreeSet<[u8; 16]> = works
                .iter()
                .filter(|(_, w)| w.created)
                .map(|(s, _)| *s)
                .collect();
            authorize_genesis(state, tx, caller, &chain, pe, &created, now)?;
            let (st, applied) =
                KeyringState::genesis(&pe.bytes, &lookup).map_err(map_keyring_error)?;
            let Applied::Genesis {
                space_id,
                owner,
                namespace,
                min_suite,
                parent,
                members,
            } = &applied.applied
            else {
                return Err(ApiError::internal("genesis did not apply as genesis").into());
            };
            debug_assert_eq!(space_id.0, space);
            if parent.is_none() && !state.cfg.spaces.allows(st.confidentiality()) {
                return Err(ApiError::invalid(
                    "Creation of this space profile is disabled by the operator",
                )
                .into());
            }
            genesis_rules(
                st.confidentiality(),
                state,
                tx,
                &works,
                caller,
                &chain,
                owner,
                namespace,
                *parent,
                members,
                mode,
                e,
                now,
            )?;
            if mode == Mode::HomeCreate {
                super::home::reserve(tx, &session, namespace, *space_id)?;
            }
            state.pools.bind_new(
                tx,
                space,
                owner.0,
                parent.map(|p| p.0),
                st.confidentiality(),
            )?;
            // Rows (S-9.3.1 genesis effects).
            tables::space::T.put(
                tx,
                &tables::space::key(&space),
                &SpaceRow {
                    confidentiality: st.confidentiality(),
                    namespace: namespace.clone(),
                    owner: owner.0,
                    parent: parent.map(|p| p.0),
                    region: "default".into(),
                    status: "active".into(),
                    created_ms: now,
                    deleted_ms: None,
                    min_suite: *min_suite,
                },
            )?;
            tables::space_by_owner::T.put(
                tx,
                &tables::space_by_owner::key(&owner.0, &space),
                &tables::Empty {},
            )?;
            if let Some(p) = parent {
                tables::space_child::T.put(
                    tx,
                    &tables::space_child::key(&p.0, &space),
                    &tables::Empty {},
                )?;
            }
            tables::ns_spaces::T.add(tx, &tables::ns_spaces::key(namespace), 1)?;
            for m in members {
                put_member(tx, &space, m, 0)?;
                if m.kind.is_account() {
                    notifies.push(Effect::notify(
                        m.member.0,
                        NotifyKind::SpaceAdded,
                        hex::encode(space),
                    ));
                }
            }
            kick_ns = true;
            active.insert(
                space,
                SpaceRow {
                    confidentiality: st.confidentiality(),
                    namespace: namespace.clone(),
                    owner: owner.0,
                    parent: parent.map(|p| p.0),
                    region: "default".into(),
                    status: "active".into(),
                    created_ms: now,
                    deleted_ms: None,
                    min_suite: *min_suite,
                },
            );
            store_entry(tx, &active[&space], &space, &applied, &pe.bytes, now)?;
            works.insert(
                space,
                Work {
                    state: st,
                    start_len: 0,
                    seq: 0,
                    head: HEAD_0.0,
                    created: true,
                    applied: vec![(pos, applied, pe.bytes.clone())],
                },
            );
            continue;
        }
        // Load the space's state on first use.
        let w = match works.entry(space) {
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                // Spec 14.2 / server.md S-8: the caller's device must reach the space
                // (member, machine unexpired, membership key held) before it may extend
                // its keyring.
                authorize_entry_space(state, tx, caller, &chain, space, e, now)?;
                let st = state
                    .keyrings
                    .load(tx, &space)?
                    .ok_or_else(ApiError::not_found)?;
                let head = tables::space_head::T
                    .get(tx, &tables::space_head::key(&space))?
                    .ok_or_else(|| ApiError::internal("space without head"))?;
                v.insert(Work {
                    state: Arc::unwrap_or_clone(st),
                    start_len: head.keyring_len,
                    seq: head.seq,
                    head: head.head,
                    created: false,
                    applied: Vec::new(),
                })
            }
        };
        // 6.2
        if e.n != w.state.len() || e.prev.0 != w.state.head_hash().0 {
            return Err(ApiError::new(ErrorCode::StaleKeyring)
                .keyring_n(w.state.len())
                .detail("the entry's prev is not the current keyring head")
                .into());
        }
        // 6.2b
        if e.log_seq != w.seq || e.log_head.0 != w.head {
            return Err(ApiError::new(ErrorCode::HeadConflict)
                .seq(w.seq)
                .detail("keyring entries are anchored at the current log head (SI-46)")
                .into());
        }
        // 6.3
        let applied = w
            .state
            .apply(&pe.bytes, &lookup)
            .map_err(map_keyring_error)?;
        // 6.4
        let row = active
            .get(&space)
            .cloned()
            .ok_or_else(|| ApiError::internal("space row missing"))?;
        let w_seq = w.seq;
        let w_head = w.head;
        let w_state = w.state.clone();
        kind_rules(
            state,
            tx,
            &session.account_id,
            &chain,
            &row,
            &space,
            &w_state,
            (w_seq, w_head),
            pe,
            &applied,
            pos,
            &mut changes,
            &mut notifies,
            &mut removed,
            now,
        )?;
        if let Some(c) = ParentKeyCheck::of(&w_state, pe) {
            parent_checks.push(c);
        }
        // 6.5
        store_entry(tx, &row, &space, &applied, &pe.bytes, now)?;
        if let Some(w) = works.get_mut(&space) {
            w.applied.push((pos, applied, pe.bytes.clone()));
        }
    }
    // Parent key genuineness of every epoch of a mounted space, against the parent's
    // keyring as left by the whole request (SEC-2, implementation note server-review-1).
    for c in &parent_checks {
        let ps = works.get(&c.parent).map(|w| w.state.clone());
        let ps = match ps {
            Some(p) => Some(Arc::new(p)),
            None => state.keyrings.load(tx, &c.parent)?,
        };
        if let Some(ps) = ps {
            c.check(&ps)?;
        }
    }

    // Persist the keyring states and heads.
    for (space, w) in &works {
        state.keyrings.store(tx, space, &w.state)?;
        let k = tables::space_head::key(space);
        let mut head = match tables::space_head::T.get(tx, &k)? {
            Some(h) => h,
            None => HeadRow {
                seq: 0,
                head: [0; 32],
                oldest_seq: 1,
                keyring_len: 0,
                keyring_hash: [0; 32],
                epoch: 0,
            },
        };
        head.keyring_len = w.state.len();
        head.keyring_hash = w.state.head_hash().0;
        head.epoch = w.state.current_epoch().unwrap_or(0);
        tables::space_head::T.put(tx, &k, &head)?;
        super::references::keyring_changed(tx, *space, Some((&head, &w.state)))?;
    }

    // Step 7: membership propagation (S-9.3.2).
    propagation_rules(state, tx, &works, &changes, &genesis_positions(req))?;

    // Step 8: removal epochs and history-less adds end with their epoch; a new space has
    // its epoch 0 in the same request.
    for (s, w) in &works {
        if w.state.pending_epoch() {
            return Err(ApiError::invalid(format!(
                "space {}: a removal run or history-less add is not followed by its epoch entry",
                hex::encode(s)
            ))
            .into());
        }
        if w.created && w.state.len() < 2 {
            return Err(ApiError::invalid(
                "a new space's genesis must be followed by epoch 0 in the same request",
            )
            .into());
        }
    }

    // Step 9: batches.
    let mut fx = CommitEffects::default();
    let mut deferred: BTreeMap<[u8; 16], BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut batch_positions = Vec::with_capacity(req.batches.len());
    for (bytes, space) in &req.batches {
        let k: Arc<KeyringState> = match works.get(space) {
            Some(w) => Arc::new(w.state.clone()),
            None => commit::load_keyring(state, tx, space)?,
        };
        let c = commit_batch_tx(
            state,
            tx,
            caller,
            *space,
            bytes,
            &k,
            k.len(),
            Pruning::Deferred(&mut deferred),
            &mut fx,
            now,
        )?;
        batch_positions.push(BatchPosition {
            space_id: SpaceId(c.space),
            seq: c.seq,
            head: Head(c.head),
        });
    }
    for (space, nodes) in &deferred {
        let owner = active
            .get(space)
            .map(|r| r.owner)
            .ok_or_else(|| ApiError::internal("space row missing"))?;
        fx.kick_drops |= commit::prune_versions_none(tx, &owner, space, nodes, now)? > 0;
    }

    // Step 10: response.
    let spaces: Vec<KeyringPosition> = order
        .iter()
        .filter_map(|s| works.get(s).map(|w| (s, w)))
        .map(|(s, w)| KeyringPosition {
            space_id: SpaceId(*s),
            keyring_n: w.state.len() - 1,
            keyring_hash: w.state.head_hash(),
        })
        .collect();

    // Step 11: effects, per space in ascending space_id: Keyring, Removed, then Batches.
    let mut effects = Vec::new();
    let mut all: BTreeSet<[u8; 16]> = works.keys().copied().collect();
    all.extend(fx.batches.keys().copied());
    let server_changes: BTreeSet<_> = changes
        .iter()
        .filter(|c| c.kind == MemberKind::Server)
        .map(|c| c.space)
        .collect();
    for s in all {
        if let Some(w) = works.get(&s)
            && !w.applied.is_empty()
        {
            effects.push(Effect::Space(
                s,
                SpaceEvent::Keyring {
                    first_n: w.start_len,
                    entries: w.applied.iter().map(|(_, _, b)| b.clone()).collect(),
                },
            ));
        }
        // Removed before Batches: a removed member's subscription stops right after the
        // KEYRING push and never sees this request's batches (S-11.5).
        for subject in removed.remove(&s).unwrap_or_default() {
            effects.push(Effect::Space(s, SpaceEvent::Removed { subject }));
        }
        if server_changes.contains(&s) {
            effects.push(Effect::Space(s, SpaceEvent::ServerAccessChanged));
        }
        if let Some(records) = fx.batches.remove(&s) {
            effects.push(Effect::Space(s, SpaceEvent::Batches { records }));
        }
    }
    effects.extend(notifies);
    effects.extend(fx.notifies);
    if kick_ns {
        effects.push(Effect::Kick(Worker::NamespaceRefresh));
    }
    if fx.kick_drops {
        effects.push(Effect::Kick(Worker::ManifestDrops));
    }
    Ok((
        KeyringAppendResponse {
            spaces,
            batches: batch_positions,
        },
        effects,
    ))
}

/// Outcome of S-9.3 steps 2-5.
enum Pre {
    /// Step 2: the whole request is already committed.
    Replay(KeyringAppendResponse),
    /// The active existing spaces the request names.
    Go(BTreeMap<[u8; 16], SpaceRow>),
}

/// S-9.3 steps 2-5 (replay, existence, leases, `expect`); read-only, shared by
/// [`append_tx`] and the pre-check that runs outside the writer ([`precheck`]).
fn pre_steps(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    caller: &Caller,
    req: &Parsed,
    mode: Mode,
    now: Ms,
) -> ApiResult<Pre> {
    let session = caller.ctx()?;
    let named = req.named_spaces();
    let genesis_spaces: BTreeSet<[u8; 16]> = req
        .entries
        .iter()
        .filter(|e| e.entry.n == 0)
        .map(|e| e.space)
        .collect();

    // Step 2: replay.
    if let Some(r) = replay(state, tx, caller, req, now)? {
        return Ok(Pre::Replay(r));
    }

    // Step 3: existence.
    let mut active: BTreeMap<[u8; 16], SpaceRow> = BTreeMap::new();
    for s in &named {
        let row = tables::space::T.get(tx, &tables::space::key(s))?;
        if genesis_spaces.contains(s) {
            if row.is_some() {
                return Err(ApiError::invalid("a genesis entry names an existing space"));
            }
            continue;
        }
        match row {
            Some(r) if r.status == "active" => {
                active.insert(*s, r);
            }
            _ => return Err(ApiError::not_found()),
        }
    }

    if mode != Mode::Keyring {
        let g = &req.entries[0];
        let KeyringBody::Genesis(body) = &g.entry.body else {
            return Err(ApiError::invalid(
                "the first entry must be the genesis entry",
            ));
        };
        if body.parent.is_some() {
            return Err(ApiError::invalid(
                "mounted spaces are created with POST /v1/keyring",
            ));
        }
        let owner = body
            .owner()
            .map(|o| o.member.0)
            .ok_or_else(|| ApiError::invalid("genesis without an owner"))?;
        if owner != session.account_id {
            return Err(ApiError::new(ErrorCode::NotAdmin));
        }
    }

    // Step 4: leases.
    for s in active.keys() {
        if let Some(l) = check_lease(tx, s, session, now)?
            && let Some(id) = &req.lease_id
            && *id != l.lease_id
        {
            return Err(ApiError::invalid(
                "lease_id does not name the caller's lease",
            ));
        }
    }

    // Step 5: expect.
    for (s, want) in &req.expect {
        let auth = authorize_space(&state.chains, tx, &caller.principal, *s, Need::Read, now)?;
        let head = auth
            .head
            .ok_or_else(|| ApiError::internal("space without head"))?;
        if head.head != *want {
            return Err(ApiError::new(ErrorCode::HeadConflict).seq(head.seq));
        }
    }
    Ok(Pre::Go(active))
}

/// Spec 14.2 / server.md S-8 for a keyring entry of an existing space (AUTHZ-1): the
/// session device reaches the space (`authorize_space(Member)`: member, machine expiry,
/// membership key held). An `account-key` entry moves the membership to another key, so
/// a device holding that new key is accepted too.
fn authorize_entry_space(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    caller: &Caller,
    chain: &AccountState,
    space: [u8; 16],
    e: &KeyringEntry,
    now: Ms,
) -> ApiResult<()> {
    match authorize_space(
        &state.chains,
        tx,
        &caller.principal,
        space,
        Need::Member,
        now,
    ) {
        Ok(_) => Ok(()),
        Err(err) if *err.code() == ErrorCode::KeyNotHeld => match &e.body {
            KeyringBody::AccountKey(b)
                if chain.holds_key(
                    &fsync_proto::ids::DeviceId(caller.ctx()?.device_id),
                    &b.key_id,
                ) =>
            {
                Ok(())
            }
            _ => Err(err),
        },
        Err(err) => Err(err),
    }
}

/// Spec 14.2 / S-8 for a genesis entry (AUTHZ-1), before its signature is verified: a
/// mounted space is created by a device that reaches the parent as an admin (unless the
/// parent is created by the same request, checked in [`genesis_rules`]); a root space by
/// a device holding the key its owner record names.
fn authorize_genesis(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    caller: &Caller,
    chain: &AccountState,
    pe: &ParsedEntry,
    created: &BTreeSet<[u8; 16]>,
    now: Ms,
) -> ApiResult<()> {
    let KeyringBody::Genesis(g) = &pe.entry.body else {
        return Ok(());
    };
    let session = caller.ctx()?;
    match g.parent {
        Some(p) if !created.contains(&p.0) => {
            authorize_space(&state.chains, tx, &caller.principal, p.0, Need::Admin, now)?;
        }
        Some(_) => {}
        None => {
            let held = g
                .members
                .iter()
                .find(|m| m.member.0 == session.account_id)
                .is_some_and(|m| {
                    chain.holds_key(&fsync_proto::ids::DeviceId(session.device_id), &m.key_id)
                });
            if !held && pe.entry.account_id.0 == session.account_id {
                return Err(ApiError::new(ErrorCode::KeyNotHeld));
            }
        }
    }
    Ok(())
}

/// Parent key genuineness of one epoch entry of a mounted space (encoding.md E-6.4 L2,
/// client.md C-8.2; enforced by the server since SEC-2, implementation note
/// server-review-1): `EpochBody.parent_wrap.mount_public` (and a bridge's) is a mount key
/// of the parent (genesis `mount_public` or some `EpochBody.mount_public`), not older in
/// the parent's keyring order than the key named by the space's previous `ParentWrap`.
struct ParentKeyCheck {
    parent: [u8; 16],
    space: [u8; 16],
    n: u32,
    named: Vec<Vec<u8>>,
    prev: Option<Vec<u8>>,
}

impl ParentKeyCheck {
    /// `after`: the space's state after the entry.
    fn of(after: &KeyringState, pe: &ParsedEntry) -> Option<ParentKeyCheck> {
        let parent = after.parent()?;
        let KeyringBody::Epoch(b) = &pe.entry.body else {
            return None;
        };
        let mut named = Vec::new();
        if let Some(pw) = &b.parent_wrap {
            named.push(pw.mount_public.0.clone());
        }
        if let Some(fsync_proto::keyring::History::Bridge {
            parent_wrap: Some(bpw),
            ..
        }) = &b.history
        {
            named.push(bpw.mount_public.0.clone());
        }
        let n = pe.entry.n;
        Some(ParentKeyCheck {
            parent: parent.0,
            space: pe.space,
            n,
            named,
            prev: after.parent_mount_at(n).map(|p| p.mount_public.0.clone()),
        })
    }

    fn check(&self, parent: &KeyringState) -> ApiResult<()> {
        let index_of = |k: &[u8]| {
            parent
                .mount_keys()
                .position(|(_, pk, _)| pk.as_bytes() == k)
        };
        let fail = |what: &str| {
            Err(ApiError::invalid(format!(
                "space {} entry {}: {what} (encoding.md E-6.4 parent key genuineness)",
                hex::encode(self.space),
                self.n
            )))
        };
        for (i, k) in self.named.iter().enumerate() {
            let Some(at) = index_of(k) else {
                return fail("a parent wrap names no mount key of the parent");
            };
            // Only the epoch's own wrap moves forward; the bridge names epoch e-1's key.
            if i == 0
                && let Some(p) = &self.prev
                && let Some(j) = index_of(p)
                && at < j
            {
                return fail("the parent wrap names an older parent mount key");
            }
        }
        Ok(())
    }
}

/// `(next n, prev hash, log anchor (seq, head) of an existing space)`.
type ChainPos = (u32, [u8; 32], Option<(u64, [u8; 32])>);

/// The cheap, request-wide part of S-9.3 step 6.2 before any signature work (DOS-2):
/// per space, consecutive `n` and `prev` chaining from the stored head (or the request's
/// genesis), and the log anchor of step 6.2b.
fn check_chaining(tx: &mut (impl ReadTx + ?Sized), req: &Parsed) -> ApiResult<()> {
    let mut cur: BTreeMap<[u8; 16], ChainPos> = BTreeMap::new();
    for pe in &req.entries {
        let e = &pe.entry;
        let h = ids::keyring_entry_hash(&pe.bytes).0;
        if e.n == 0 {
            if let Some((n, _, _)) = cur.get(&pe.space) {
                return Err(ApiError::new(ErrorCode::StaleKeyring).keyring_n(*n));
            }
            cur.insert(pe.space, (1, h, None));
            continue;
        }
        let c = match cur.entry(pe.space) {
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                let Some(head) =
                    tables::space_head::T.get(tx, &tables::space_head::key(&pe.space))?
                else {
                    return Err(ApiError::not_found());
                };
                v.insert((
                    head.keyring_len,
                    head.keyring_hash,
                    Some((head.seq, head.head)),
                ))
            }
        };
        if e.n != c.0 || e.prev.0 != c.1 {
            return Err(ApiError::new(ErrorCode::StaleKeyring)
                .keyring_n(c.0)
                .detail("the entry's prev is not the current keyring head"));
        }
        let (seq, head) = c.2.unwrap_or((0, HEAD_0.0));
        if e.log_seq != seq || e.log_head.0 != head {
            return Err(ApiError::new(ErrorCode::HeadConflict)
                .seq(seq)
                .detail("keyring entries are anchored at the current log head (SI-46)"));
        }
        c.0 += 1;
        c.1 = h;
    }
    Ok(())
}

/// The read-only pre-check of a request, run outside the single writer (DOS-2,
/// implementation note server-review-1): S-9.3 steps 2-5, the cheap chaining checks,
/// authorization, then `KeyringState::apply` of every entry (signatures, K1-K9) on
/// snapshots, so a request that fails on any of these never holds the writer. The
/// transaction repeats every check except the signatures it returns as verified.
fn precheck(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    caller: &Caller,
    req: &Parsed,
    mode: Mode,
    now: Ms,
) -> ApiResult<SigCache> {
    let session = caller.ctx()?;
    if let Pre::Replay(_) = pre_steps(state, tx, caller, req, mode, now)? {
        return Ok(SigCache::default());
    }
    if req
        .entries
        .iter()
        .any(|e| e.entry.account_id.0 != session.account_id)
    {
        return Err(ApiError::unauthorized()
            .detail("keyring entries must be signed by the session's account"));
    }
    let chain = state
        .chains
        .load(tx, &session.account_id)?
        .ok_or_else(ApiError::unauthorized)?;
    let mut seen: BTreeSet<[u8; 16]> = BTreeSet::new();
    let mut created: BTreeSet<[u8; 16]> = BTreeSet::new();
    for pe in &req.entries {
        if pe.entry.n == 0 {
            authorize_genesis(state, tx, caller, &chain, pe, &created, now)?;
            created.insert(pe.space);
        }
        if seen.insert(pe.space) && pe.entry.n != 0 {
            authorize_entry_space(state, tx, caller, &chain, pe.space, &pe.entry, now)?;
        }
    }
    check_chaining(tx, req)?;
    let me = AccountId(session.account_id);
    let c2 = chain.clone();
    let lookup = CurrentDevices(move |a: &AccountId| (*a == me).then(|| c2.clone()));
    let mut states: BTreeMap<[u8; 16], KeyringState> = BTreeMap::new();
    let mut parent_checks = Vec::new();
    for pe in &req.entries {
        if pe.entry.n == 0 {
            let (st, _) = KeyringState::genesis(&pe.bytes, &lookup).map_err(map_keyring_error)?;
            states.insert(pe.space, st);
            continue;
        }
        let st = match states.entry(pe.space) {
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                let Some(st) = state.keyrings.load(tx, &pe.space)? else {
                    return Err(ApiError::not_found());
                };
                v.insert(Arc::unwrap_or_clone(st))
            }
        };
        // Version 2 checkpoint pages cannot be read by a version 1 client.
        // The policy replaces the whole map, so omitting the minimum here
        // would also be a downgrade. Historical policies remain replayable.
        if let KeyringBody::Policy(p) = &pe.entry.body {
            let engine = fsync_proto::op::TREE_ENGINE;
            if st.min_engine_at(st.len(), engine) >= 2
                && p.min_engine.get(engine).copied().unwrap_or(1) < 2
            {
                return Err(ApiError::invalid("cannot downgrade a version 2 tree"));
            }
        }
        let applied = st.apply(&pe.bytes, &lookup).map_err(map_keyring_error)?;
        static_kind_rules(tx, &applied, now)?;
        if let Some(c) = ParentKeyCheck::of(st, pe) {
            parent_checks.push(c);
        }
    }
    for c in &parent_checks {
        let ps = match states.get(&c.parent) {
            Some(p) => Some(Arc::new(p.clone())),
            None => state.keyrings.load(tx, &c.parent)?,
        };
        if let Some(ps) = ps {
            c.check(&ps)?;
        }
    }
    // Every entry passed `genesis`/`apply`, so its signature verified under the key
    // `CurrentDevices` returned from `chain`.
    let mut verified = SigCache::default();
    for pe in &req.entries {
        if let Some(d) = chain.device(&pe.entry.device_id) {
            verified.0.insert((
                ids::keyring_entry_hash(&pe.bytes).0,
                d.dsig_public.fingerprint(),
            ));
        }
    }
    Ok(verified)
}

/// The server rules of S-9.3.1 that depend only on the entry and existing rows, checked
/// again in [`kind_rules`]; here so a crafted last entry fails before the writer.
fn static_kind_rules(
    tx: &mut (impl ReadTx + ?Sized),
    applied: &AppliedEntry,
    now: Ms,
) -> ApiResult<()> {
    if let Applied::InviteCreate {
        invite_id,
        email,
        role,
        expires,
        ..
    } = &applied.applied
    {
        check_invite_create(tx, invite_id, email, *role, *expires, now)?;
    }
    Ok(())
}

/// S-9.3.1 `invite` create rules that read no request state.
fn check_invite_create(
    tx: &mut (impl ReadTx + ?Sized),
    invite_id: &fsync_proto::ids::InviteId,
    email: &str,
    role: Role,
    expires: u64,
    now: Ms,
) -> ApiResult<()> {
    if tables::invite::T.exists(tx, &tables::invite::key(&invite_id.0))? {
        return Err(ApiError::invalid(
            "invite_id already used on this instance (SI-29)",
        ));
    }
    if email.len() < 3 || email.len() > 254 || email.bytes().filter(|b| *b == b'@').count() != 1 {
        return Err(ApiError::invalid(
            "invite email must be 3..=254 bytes with one @",
        ));
    }
    if !matches!(role, Role::Reader | Role::Writer | Role::Admin) {
        return Err(ApiError::invalid(
            "an invite's role is reader, writer or admin",
        ));
    }
    let exp = secs_to_ms(expires);
    if exp <= now || exp > now + MAX_INVITE_LIFETIME_MS {
        return Err(ApiError::invalid(
            "invite expiry must be in (now, now + 90 days]",
        ));
    }
    Ok(())
}

fn genesis_positions(req: &Parsed) -> BTreeMap<[u8; 16], usize> {
    req.entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.entry.n == 0)
        .map(|(i, e)| (e.space, i))
        .collect()
}

/// S-9.3 step 2: every entry stored byte-identically and every batch an idempotent
/// replay → the stored response; some but not all entries stored → `stale_keyring`.
fn replay(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    caller: &Caller,
    req: &Parsed,
    now: Ms,
) -> ApiResult<Option<KeyringAppendResponse>> {
    let mut identical = 0usize;
    let mut first_missing: Option<[u8; 16]> = None;
    let mut last: BTreeMap<[u8; 16], (u32, [u8; 32])> = BTreeMap::new();
    let mut order: Vec<[u8; 16]> = Vec::new();
    for e in &req.entries {
        let row = tables::keyring::T.get(tx, &tables::keyring::key(&e.space, e.entry.n))?;
        match row {
            Some(r) if r.entry == e.bytes.as_ref() => {
                identical += 1;
                if !order.contains(&e.space) {
                    order.push(e.space);
                }
                let cur = last.entry(e.space).or_insert((e.entry.n, r.hash));
                if e.entry.n >= cur.0 {
                    *cur = (e.entry.n, r.hash);
                }
            }
            _ => {
                first_missing.get_or_insert(e.space);
            }
        }
    }
    if identical == 0 {
        return Ok(None);
    }
    if identical < req.entries.len() {
        let s = first_missing.unwrap_or(req.entries[0].space);
        let len = tables::space_head::T
            .get(tx, &tables::space_head::key(&s))?
            .map_or(0, |h| h.keyring_len);
        return Err(ApiError::new(ErrorCode::StaleKeyring)
            .keyring_n(len)
            .detail("part of this request is already committed"));
    }
    // Every named space must still be visible.
    for s in &order {
        authorize_space(&state.chains, tx, &caller.principal, *s, Need::Read, now)?;
    }
    let mut batches = Vec::with_capacity(req.batches.len());
    for (bytes, space) in &req.batches {
        let b: Batch =
            fsync_proto::from_slice(bytes).map_err(|d| ApiError::invalid(format!("batch: {d}")))?;
        let h = *blake3::hash(bytes).as_bytes();
        match tables::devbatch::T.get(
            tx,
            &tables::devbatch::key(space, &b.device_id.0, b.device_seq),
        )? {
            Some(r) if r.batch_hash == h => batches.push(BatchPosition {
                space_id: SpaceId(*space),
                seq: r.seq,
                head: Head(r.head),
            }),
            _ => {
                return Err(ApiError::new(ErrorCode::StaleKeyring)
                    .detail("the entries are committed but a batch is not"));
            }
        }
    }
    Ok(Some(KeyringAppendResponse {
        spaces: order
            .iter()
            .map(|s| {
                let (n, h) = last[s];
                KeyringPosition {
                    space_id: SpaceId(*s),
                    keyring_n: n,
                    keyring_hash: EntryHash(h),
                }
            })
            .collect(),
        batches,
    }))
}

/// S-9.3 step 6.5: `keyring[space, n]` and usage (spec 11.1, SI-20).
fn store_entry(
    tx: &mut (impl WriteTx + ?Sized),
    row: &SpaceRow,
    space: &[u8; 16],
    applied: &AppliedEntry,
    bytes: &Bytes,
    now: Ms,
) -> Result<(), StoreError> {
    tables::keyring::T.put(
        tx,
        &tables::keyring::key(space, applied.n),
        &KeyringRow {
            hash: applied.hash.0,
            committed_ms: now,
            account_id: applied.account_id.0,
            entry: bytes.to_vec(),
        },
    )?;
    let len = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    tables::ns_used::T.add(tx, &tables::ns_used::key(&row.owner, &row.namespace), len)?;
    tables::writer_used::T.add(
        tx,
        &tables::writer_used::key(space, &applied.account_id.0),
        len,
    )?;
    Ok(())
}

/// S-9.3.1 `genesis` server rules.
#[allow(clippy::too_many_arguments)]
fn genesis_rules(
    profile: fsync_proto::Confidentiality,
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    works: &BTreeMap<[u8; 16], Work>,
    caller: &Caller,
    signer_chain: &AccountState,
    owner: &AccountId,
    namespace: &str,
    parent: Option<SpaceId>,
    members: &[MemberRecord],
    mode: Mode,
    e: &KeyringEntry,
    now: Ms,
) -> ApiResult<()> {
    let session = caller.ctx()?;
    let signer = &session.account_id;
    if !is_valid_namespace(namespace) {
        return Err(ApiError::invalid("invalid namespace (S-9.12.1)"));
    }
    tables::account::T
        .get(tx, &tables::account::key(&owner.0))?
        .filter(|a| a.status == AccountStatus::Active && a.kind == AccountKind::Person)
        .ok_or_else(|| ApiError::invalid("the owner must be an active person account"))?;
    match parent {
        None => {
            if owner.0 != *signer {
                return Err(ApiError::new(ErrorCode::NotAdmin)
                    .detail("a root space's genesis is signed by its owner"));
            }
            // Spec 14.2: the creating device must hold the key its owner record names
            // (it could not reach the space otherwise; AUTHZ-1).
            let held = members
                .iter()
                .find(|m| m.member.0 == *signer)
                .is_some_and(|m| {
                    signer_chain
                        .holds_key(&fsync_proto::ids::DeviceId(session.device_id), &m.key_id)
                });
            if !held {
                return Err(ApiError::new(ErrorCode::KeyNotHeld));
            }
            // SI-33: creating a space is refused over quota, through POST /v1/spaces and
            // identically inside a KeyringAppend (QUOTA-1).
            if usage::over_quota(state, tx, &owner.0, namespace, None, &owner.0, now)? {
                return Err(ApiError::new(ErrorCode::QuotaExceeded));
            }
            for m in members {
                if m.inherited {
                    return Err(ApiError::invalid("a root space has no inherited members"));
                }
                check_new_record(profile, state, tx, m, signer_chain, now)?;
            }
        }
        Some(p) => {
            if mode != Mode::Keyring {
                return Err(ApiError::invalid(
                    "mounted spaces are created with POST /v1/keyring",
                ));
            }
            // Spec 14.2 / S-8: the creating device must reach the parent as an admin
            // (member, key held; AUTHZ-1).
            authorize_space(&state.chains, tx, &caller.principal, p.0, Need::Admin, now)?;
            let prow = tables::space::T
                .get(tx, &tables::space::key(&p.0))?
                .filter(|r| r.status == "active")
                .ok_or_else(|| ApiError::invalid("the parent space does not exist"))?;
            if prow.namespace != namespace {
                return Err(ApiError::invalid(
                    "a mounted space has its parent's namespace (spec 6.1)",
                ));
            }
            if prow.owner != owner.0 {
                return Err(ApiError::invalid(
                    "a mounted space has its parent's owner (SI-10)",
                ));
            }
            let pstate: Arc<KeyringState> = match works.get(&p.0) {
                Some(w) => Arc::new(w.state.clone()),
                None => state
                    .keyrings
                    .load(tx, &p.0)?
                    .ok_or_else(|| ApiError::invalid("the parent space has no keyring"))?,
            };
            let is_admin = pstate
                .role_at(pstate.len(), &MemberId::from(AccountId(*signer)))
                .is_some_and(Role::is_admin);
            if !is_admin {
                return Err(ApiError::new(ErrorCode::NotAdmin)
                    .detail("a mounted space is created by an admin of its parent"));
            }
            if mount_depth(tx, &p.0)? + 1 > MAX_MOUNT_DEPTH {
                return Err(ApiError::invalid("mount depth above 16"));
            }
            let KeyringBody::Genesis(g) = &e.body else {
                return Err(ApiError::invalid("expected signed genesis"));
            };
            check_mounted_genesis(g, &pstate, pstate.len())
                .map_err(|m| ApiError::invalid(format!("mounted genesis (spec 7.5): {m}")))?;
            for m in members {
                // Exact copies of records the parent already holds, so nothing is
                // granted here. An account reset or a service expiry since then ends
                // access on its own and must not stop the parent's admins from sharing
                // (note server-spaces-3). The key reference still has to be genuine.
                check_k10(profile, state, tx, m, None)?;
            }
        }
    }
    Ok(())
}

/// S-9.3.1 per-kind server rules and materialized rows for a non-genesis entry.
#[allow(clippy::too_many_arguments)]
fn kind_rules(
    state: &AppState,
    tx: &mut (impl WriteTx + ?Sized),
    signer: &[u8; 32],
    signer_chain: &AccountState,
    row: &SpaceRow,
    space: &[u8; 16],
    after: &KeyringState,
    anchor: (u64, [u8; 32]),
    pe: &ParsedEntry,
    applied: &AppliedEntry,
    pos: usize,
    changes: &mut Vec<Change>,
    notifies: &mut Vec<Effect>,
    removed: &mut BTreeMap<[u8; 16], Vec<[u8; 32]>>,
    now: Ms,
) -> ApiResult<()> {
    let n = applied.n;
    match &applied.applied {
        Applied::Genesis { .. } => Err(ApiError::invalid("genesis only at n = 0")),
        Applied::InviteCreate {
            invite_id,
            email,
            role,
            with_history,
            expires,
            has_secret,
        } => {
            check_invite_create(tx, invite_id, email, *role, *expires, now)?;
            let exp = secs_to_ms(*expires);
            let lc = email_lc(email);
            tables::invite::T.put(
                tx,
                &tables::invite::key(&invite_id.0),
                &InviteRow {
                    space_id: *space,
                    email: email.clone(),
                    email_lc: lc.clone(),
                    role: role.as_str().into(),
                    with_history: *with_history,
                    expires_ms: exp,
                    self_delivered: *has_secret,
                    status: "pending".into(),
                    inviter: *signer,
                    keyring_n: n,
                    acceptance: None,
                    sent_count: 0,
                    last_sent_ms: None,
                },
            )?;
            tables::invite_by_space::T.put(
                tx,
                &tables::invite_by_space::key(space, &invite_id.0),
                &tables::Empty {},
            )?;
            tables::invite_by_email::T.put(
                tx,
                &tables::invite_by_email::key(&lc, &invite_id.0),
                &tables::Empty {},
            )?;
            for a in accounts_with_email(tx, &lc)? {
                notifies.push(Effect::notify(
                    a,
                    NotifyKind::InviteReceived,
                    hex::encode(invite_id.0),
                ));
            }
            Ok(())
        }
        Applied::InviteCancel { invite_id } => {
            let k = tables::invite::key(&invite_id.0);
            let mut inv = tables::invite::T
                .get(tx, &k)?
                .filter(|i| i.space_id == *space)
                .ok_or_else(|| ApiError::invalid("cancel of an unknown invite"))?;
            if inv.status != "pending" && inv.status != "accepted" {
                return Err(ApiError::invalid(
                    "only a pending or accepted invite can be cancelled",
                ));
            }
            inv.status = "cancelled".into();
            tables::invite::T.put(tx, &k, &inv)?;
            Ok(())
        }
        Applied::MemberAdd { record, invite_id } => {
            let KeyringBody::Member(MemberBody::Add(add)) = &pe.entry.body else {
                return Err(ApiError::internal("member add without an add body"));
            };
            if record.kind == MemberKind::Server {
                #[cfg(target_arch = "wasm32")]
                return Err(ApiError::invalid("native imports are unavailable"));
                #[cfg(not(target_arch = "wasm32"))]
                crate::pools::native::sharing::check(
                    state,
                    tx,
                    space,
                    record,
                    signer_chain,
                    &pe.entry.device_id,
                )?;
            } else {
                check_new_record(
                    after.confidentiality(),
                    state,
                    tx,
                    record,
                    signer_chain,
                    now,
                )?;
            }
            if record.kind == MemberKind::Person {
                complete_invite(tx, space, record, invite_id.as_ref().map(|i| i.0), now)?;
            }
            put_member(tx, space, record, n)?;
            if record.kind.is_account() {
                notifies.push(Effect::notify(
                    record.member.0,
                    NotifyKind::SpaceAdded,
                    hex::encode(space),
                ));
            }
            changes.push(Change {
                pos,
                space: *space,
                subject: record.member,
                action: Action::Add,
                role: Some(record.role),
                inherited: record.inherited,
                kind: record.kind,
                historyless: !record.inherited && add.wraps.is_empty(),
            });
            Ok(())
        }
        Applied::MemberRemove { before } => {
            tables::member::T.delete(tx, &tables::member::key(space, &before.member.0))?;
            // Positions of a removed account no longer hold back the log.
            crate::domain::truncation::hasten(tx, space, now)?;
            match &before.link {
                Some(l) => {
                    tables::link_token_by_space::T.delete(
                        tx,
                        &tables::link_token_by_space::key(space, &l.bearer_hash.0),
                    )?;
                    tables::link_token::T.delete(tx, &tables::link_token::key(&l.bearer_hash.0))?
                }
                None => tables::account_space::T
                    .delete(tx, &tables::account_space::key(&before.member.0, space))?,
            }
            #[cfg(not(target_arch = "wasm32"))]
            if before.kind == MemberKind::Server {
                crate::pools::native::sharing::forget(tx, space)?;
            }
            removed.entry(*space).or_default().push(before.member.0);
            changes.push(Change {
                pos,
                space: *space,
                subject: before.member,
                action: Action::Remove,
                role: None,
                inherited: before.inherited,
                kind: before.kind,
                historyless: false,
            });
            Ok(())
        }
        Applied::MemberChange { before, after: rec } => {
            #[cfg(not(target_arch = "wasm32"))]
            if rec.kind == MemberKind::Server {
                crate::pools::native::sharing::check(
                    state,
                    tx,
                    space,
                    rec,
                    signer_chain,
                    &pe.entry.device_id,
                )?;
            }
            if before.kind.is_account() {
                check_k10(after.confidentiality(), state, tx, rec, None)?;
            }
            if rec.role == Role::Owner || before.role == Role::Owner {
                return Err(ApiError::invalid("the owner's record cannot be changed"));
            }
            if rec.kind == MemberKind::Machine && !matches!(rec.role, Role::Reader | Role::Writer) {
                return Err(ApiError::invalid("machines are readers or writers"));
            }
            if rec.kind == MemberKind::Link && !matches!(rec.role, Role::Reader | Role::Writer) {
                return Err(ApiError::invalid("links are readers or writers"));
            }
            if rec.kind == MemberKind::Machine && rec.expires.is_none_or(|e| secs_to_ms(e) <= now) {
                return Err(ApiError::invalid("a machine member needs a future expiry"));
            }
            let mk = tables::member::key(space, &rec.member.0);
            let added = tables::member::T.get(tx, &mk)?.map_or(n, |m| m.added_n);
            tables::member::T.put(tx, &mk, &member_row(rec, added))?;
            changes.push(Change {
                pos,
                space: *space,
                subject: rec.member,
                action: Action::Change,
                role: Some(rec.role),
                inherited: before.inherited,
                kind: rec.kind,
                historyless: false,
            });
            Ok(())
        }
        Applied::Epoch { .. } | Applied::Policy { .. } => Ok(()),
        Applied::AccountKey {
            account_id,
            key_id,
            key_gen,
            chain_len,
        } => {
            let KeyringBody::AccountKey(body) = &pe.entry.body else {
                return Err(ApiError::internal("account-key without its body"));
            };
            let rec = after
                .member_at(after.len(), &MemberId::from(*account_id))
                .cloned()
                .ok_or_else(|| ApiError::invalid("account-key by a non-member"))?;
            let probe = MemberRecord {
                key_id: *key_id,
                key_gen: *key_gen,
                chain_len: *chain_len,
                ..rec
            };
            check_k10(
                after.confidentiality(),
                state,
                tx,
                &probe,
                Some(&body.public),
            )?;
            let mk = tables::member::key(space, &account_id.0);
            if let Some(mut m) = tables::member::T.get(tx, &mk)? {
                m.key_id = Some(key_id.0);
                tables::member::T.put(tx, &mk, &m)?;
            }
            Ok(())
        }
        Applied::Checkpoint(c) => {
            let (head_seq, _head) = anchor;
            let ok = if c.seq == 0 {
                c.head == HEAD_0
            } else if c.seq <= head_seq {
                tables::log::T
                    .get(tx, &tables::log::key(space, c.seq))?
                    .is_some_and(|l| l.head == c.head.0)
            } else {
                false
            };
            if !ok {
                return Err(ApiError::invalid(
                    "checkpoint (seq, head) is not a retained log position (spec 6.7)",
                ));
            }
            check_manifest_ref(
                tx,
                &row.owner,
                space,
                &c.manifest_id.0,
                Some(&c.edges_hash.0),
                signer,
                now,
            )?;
            tables::checkpoint::T.put(
                tx,
                &tables::checkpoint::key(space, n),
                &CheckpointRow {
                    seq: c.seq,
                    head: c.head.0,
                    manifest_id: c.manifest_id.0,
                    state_hash: c.state_hash.0,
                    signed_ms: now,
                    released: false,
                },
            )?;
            ref_manifest(tx, &row.owner, space, &c.manifest_id.0)?;
            crate::domain::truncation::touch(tx, space, now)?;
            Ok(())
        }
    }
}

/// S-9.3.1 member add with `invite_id`: the invite must be an accepted, unexpired invite
/// of this space accepted by the subject with the added role; it becomes `completed`.
/// Without `invite_id` (SI-40), any accepted invite of this space by the subject is
/// completed.
fn complete_invite(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    record: &MemberRecord,
    invite_id: Option<[u8; 16]>,
    now: Ms,
) -> ApiResult<()> {
    let subject = record.member.0;
    if let Some(id) = invite_id {
        let k = tables::invite::key(&id);
        let mut inv = tables::invite::T
            .get(tx, &k)?
            .ok_or_else(|| ApiError::invalid("member add names an unknown invite"))?;
        let ok = inv.space_id == *space
            && inv.status == "accepted"
            && inv.expires_ms > now
            && inv
                .acceptance
                .as_ref()
                .is_some_and(|a| a.account_id == subject)
            && inv.role == record.role.as_str();
        if !ok {
            return Err(ApiError::invalid(
                "member add names an invite that is not accepted by this account with this role",
            ));
        }
        inv.status = "completed".into();
        tables::invite::T.put(tx, &k, &inv)?;
        return Ok(());
    }
    let prefix = tables::invite_by_space::prefix1(space);
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let keys = tables::invite_by_space::T.scan_keys(tx, r, 1000, Dir::Asc)?;
        for key in &keys {
            let id = tables::invite_by_space::decode_key(key)?.invite_id;
            let k = tables::invite::key(&id);
            if let Some(mut inv) = tables::invite::T.get(tx, &k)?
                && inv.status == "accepted"
                && inv
                    .acceptance
                    .as_ref()
                    .is_some_and(|a| a.account_id == subject)
            {
                inv.status = "completed".into();
                tables::invite::T.put(tx, &k, &inv)?;
            }
        }
        if keys.len() < 1000 {
            break;
        }
        after = keys.last().cloned();
    }
    Ok(())
}

/// Ancestors of `space` (parent first), from the store (rows of new spaces are in `tx`).
fn ancestors(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
) -> Result<Vec<[u8; 16]>, StoreError> {
    let mut out = Vec::new();
    let mut cur = *space;
    while let Some(p) = tables::space::T
        .get(tx, &tables::space::key(&cur))?
        .and_then(|r| r.parent)
    {
        if out.contains(&p) || out.len() > MAX_MOUNT_DEPTH as usize + 1 {
            break;
        }
        out.push(p);
        cur = p;
    }
    Ok(out)
}

/// The current record of `subject` in `space`, as left by the whole request.
fn record_in(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    works: &BTreeMap<[u8; 16], Work>,
    space: &[u8; 16],
    subject: &MemberId,
) -> ApiResult<Option<MemberRecord>> {
    Ok(match works.get(space) {
        Some(w) => w.state.member_at(w.state.len(), subject).cloned(),
        None => state
            .keyrings
            .load(tx, space)?
            .and_then(|k| k.member_at(k.len(), subject).cloned()),
    })
}

/// The direct record of `subject` nearest to `space` in `chain` (its ancestors, parent
/// first), as left by the whole request. Inherited records in between only copy it.
fn nearest_grant(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    works: &BTreeMap<[u8; 16], Work>,
    chain: &[[u8; 16]],
    subject: &MemberId,
) -> ApiResult<Option<MemberRecord>> {
    for s in chain {
        let record = record_in(state, tx, works, s, subject)?;
        if let Some(r) = record.filter(|r| !r.inherited) {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

/// Whether an inherited add replaces a record that this request removes from the same
/// space with an exact copy of `grant`, the subject's nearest direct grant above it. The
/// parent has to hold that access too, so a removal in between is never bypassed.
fn falls_back(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    works: &BTreeMap<[u8; 16], Work>,
    changes: &[Change],
    c: &Change,
    anc: &[[u8; 16]],
    grant: &MemberRecord,
) -> ApiResult<bool> {
    let replaces = c.action == Action::Add
        && changes.iter().any(|a| {
            a.pos < c.pos
                && a.space == c.space
                && a.subject == c.subject
                && a.action == Action::Remove
        });
    let Some(parent) = anc.first().filter(|_| replaces) else {
        return Ok(false);
    };
    let rights = |r: &MemberRecord| (r.role, r.expires, r.byte_limit, r.checkpointer);
    for s in [parent, &c.space] {
        let held = record_in(state, tx, works, s, &c.subject)?;
        if held.is_none_or(|r| rights(&r) != rights(grant)) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reader below writer below admin below owner.
fn rank(r: Role) -> u8 {
    match r {
        Role::Reader => 0,
        Role::Writer => 1,
        Role::Admin => 2,
        Role::Owner => 3,
    }
}

/// S-9.3.2 membership propagation (spec 7.4 step 5, 7.5). Inherited access follows the
/// nearest direct grant above it (note server-spaces-3).
fn propagation_rules(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    works: &BTreeMap<[u8; 16], Work>,
    changes: &[Change],
    genesis_pos: &BTreeMap<[u8; 16], usize>,
) -> ApiResult<()> {
    let same =
        |a: &Change, b: &Change| a.subject == b.subject && a.action == b.action && a.role == b.role;
    // Every inherited change matches a change in some ancestor (and is never a link), or
    // sets the role of the nearest grant when an ancestor's change concerns the subject, or
    // falls back to that grant from a record removed here.
    for c in changes.iter().filter(|c| c.inherited) {
        if c.kind == MemberKind::Link {
            return Err(ApiError::invalid("links are never inherited (K11)"));
        }
        let anc = ancestors(tx, &c.space)?;
        let grant = nearest_grant(state, tx, works, &anc, &c.subject)?;
        let follows_grant = c.action != Action::Remove
            && grant.as_ref().is_some_and(|g| Some(g.role) == c.role)
            && changes.iter().any(|a| {
                !a.inherited
                    && a.subject == c.subject
                    && anc.contains(&a.space)
                    && (c.action != Action::Add || a.action == Action::Add)
            });
        if follows_grant {
            continue;
        }
        if let Some(g) = &grant
            && falls_back(state, tx, works, changes, c, &anc, g)?
        {
            continue;
        }
        // An inherited change above is itself a copy, so it does not justify this one.
        if !changes
            .iter()
            .any(|a| !a.inherited && anc.contains(&a.space) && same(a, c))
        {
            return Err(ApiError::invalid(
                "an inherited membership change has no matching change in an ancestor (S-9.3.2)",
            ));
        }
        // Clients from before note server-spaces-3 copy a change past a nearer grant.
        // Losing access that way is safe to accept. Gaining it is not.
        if let (Some(role), Some(g)) = (c.role, &grant)
            && rank(role) > rank(g.role)
        {
            return Err(ApiError::invalid(
                "an inherited role exceeds the member's nearest direct grant (S-9.3.2)",
            ));
        }
    }
    // Every direct person/machine change reaches every descendant that follows it.
    for c in changes
        .iter()
        .filter(|c| !c.inherited && c.kind.is_account())
    {
        let mut desc = active_tree(tx, c.space)?;
        desc.retain(|d| *d != c.space);
        for d in desc {
            if genesis_pos.get(&d).is_some_and(|gp| *gp > c.pos) {
                continue;
            }
            // The subject's record in D at the start of the request.
            let start_record: Option<MemberRecord> = match works.get(&d) {
                Some(w) => {
                    let k = if w.created { 1 } else { w.start_len };
                    w.state.member_at(k, &c.subject).cloned()
                }
                None => state
                    .keyrings
                    .load(tx, &d)?
                    .and_then(|k| k.member_at(k.len(), &c.subject).cloned()),
            };
            let applies = match c.action {
                Action::Add => start_record.is_none(),
                Action::Remove | Action::Change => start_record.is_some_and(|r| r.inherited),
            };
            if !applies {
                continue;
            }
            // A direct grant between T and D keeps its own subtree.
            let mut between = ancestors(tx, &d)?;
            if let Some(i) = between.iter().position(|a| *a == c.space) {
                between.truncate(i);
            }
            let nearer = nearest_grant(state, tx, works, &between, &c.subject)?.is_some();
            if nearer && c.action != Action::Add {
                continue;
            }
            let found = changes
                .iter()
                .find(|x| {
                    x.space == d
                        && x.inherited
                        && x.subject == c.subject
                        && x.action == c.action
                        && (nearer || x.role == c.role)
                })
                .cloned();
            let Some(found) = found else {
                return Err(ApiError::invalid(format!(
                    "a membership change omits the mounted space {} (spec 7.4 step 5)",
                    hex::encode(d)
                )));
            };
            if c.action == Action::Add && c.historyless {
                // The inherited add in D is immediately followed by a break epoch of D.
                let ok = works.get(&d).is_some_and(|w| {
                    let idx = w.applied.iter().position(|(p, _, _)| *p == found.pos);
                    idx.and_then(|i| w.applied.get(i + 1))
                        .is_some_and(|(_, a, _)| {
                            matches!(
                                a.applied,
                                Applied::Epoch {
                                    history_break: true,
                                    ..
                                }
                            )
                        })
                });
                if !ok {
                    return Err(ApiError::invalid(format!(
                        "the inherited history-less add in {} is not followed by a history-break epoch (S-9.3.2)",
                        hex::encode(d)
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Runs one request under the sequencers of every space it touches (S-2.3, S-9.3).
async fn run_locked(
    state: &AppState,
    caller: Caller,
    req: Parsed,
    mode: Mode,
) -> ApiResult<KeyringAppendResponse> {
    let session = caller.ctx()?.clone();
    // DOS-2: a large request is charged by size (one token was charged at
    // authentication; one more per 32 entries or batches, capped at the burst).
    let extra = (req.entries.len() + req.batches.len()) / ENTRIES_PER_TOKEN;
    if extra > 0 {
        state
            .limits()
            .request_cost(
                &format!("a:{}", hex::encode(session.account_id)),
                state.rate.account_rate(),
                extra as f64,
            )
            .await?;
    }
    let req = Arc::new(req);
    // DOS-2: every check that needs no write (chaining, authorization, signatures, K1-K9)
    // runs on a read snapshot first, outside the single writer; the writer does not verify
    // the same signatures again.
    let verified = {
        let st = state.clone();
        let c = caller.clone();
        let r = req.clone();
        Arc::new(
            run_read(state.meta.clone(), move |tx| {
                precheck(&st, tx, &c, &r, mode, st.now_ms())
            })
            .await?,
        )
    };
    for _ in 0..LOCK_ATTEMPTS {
        let named = req.named_spaces();
        let n2 = named.clone();
        let desc = run_read(state.meta.clone(), move |tx| {
            Ok::<_, ApiError>(descendants_of(tx, &n2)?)
        })
        .await?;
        let mut set: Vec<[u8; 16]> = named.into_iter().collect();
        set.extend(desc);
        let guard = state.hub.lock_spaces(&set).await;
        let locked: BTreeSet<[u8; 16]> = guard.spaces().iter().copied().collect();
        let st = state.clone();
        let c = caller.clone();
        let r = req.clone();
        let v = verified.clone();
        let receipt = crate::idempotency::receipt();
        let res = state
            .write_effects_locked(guard, move |tx| {
                let now = st.now_ms();
                c.ctx()?.require_current(&st, tx, now)?;
                let (response, effects) = append_tx(&st, tx, &c, &r, mode, &locked, &v, now)?;
                match mode {
                    Mode::HomeCreate | Mode::SpaceCreate => receipt.json(
                        tx,
                        &fsync_proto::api::SpaceCreateResponse {
                            space_id: SpaceId(r.entries[0].space),
                        },
                    )?,
                    Mode::Keyring => receipt.json(tx, &response)?,
                }
                Ok((response, effects))
            })
            .await;
        match res {
            Ok(resp) => return Ok(resp),
            Err(AppendError::Relock) => continue,
            Err(AppendError::Api(e)) => return Err(e),
        }
    }
    Err(ApiError::unavailable())
}

/// `POST /v1/keyring` and realtime `KEYRING_APPEND` (S-10.5.5, S-11.4).
pub async fn append_keyring(
    state: &AppState,
    caller: Caller,
    body: &[u8],
) -> ApiResult<KeyringAppendResponse> {
    let req = Parsed::keyring_append(body)?;
    run_locked(state, caller, req, Mode::Keyring).await
}

/// `POST /v1/spaces` (S-10.5.1): returns the new space's id.
pub async fn create_space(state: &AppState, caller: Caller, body: &[u8]) -> ApiResult<[u8; 16]> {
    create_root(state, caller, body, Mode::SpaceCreate).await
}

pub async fn create_home(state: &AppState, caller: Caller, body: &[u8]) -> ApiResult<[u8; 16]> {
    create_root(state, caller, body, Mode::HomeCreate).await
}

async fn create_root(
    state: &AppState,
    caller: Caller,
    body: &[u8],
    mode: Mode,
) -> ApiResult<[u8; 16]> {
    if body.len() > 8_388_608 {
        return Err(ApiError::invalid("SpaceCreate larger than 8 MiB"));
    }
    let req = Parsed::space_create(body)?;
    let space = req.entries[0].space;
    run_locked(state, caller, req, mode).await?;
    Ok(space)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DOS-2 (implementation note server-review-1): the writer skips a signature check only
    /// for the exact entry bytes and signer key the pre-check verified.
    #[test]
    fn sig_cache_names_exact_bytes_and_key() {
        let k1 = fsync_crypto::sig::SigKeyPair::generate().unwrap();
        let k2 = fsync_crypto::sig::SigKeyPair::generate().unwrap();
        let entry = b"entry bytes".to_vec();
        let mut c = SigCache::default();
        c.0.insert((
            ids::keyring_entry_hash(&entry).0,
            k1.public_key().fingerprint(),
        ));
        assert!(c.contains(&entry, k1.public_key()));
        assert!(!c.contains(&entry, k2.public_key()));
        assert!(!c.contains(b"entry bytez", k1.public_key()));
        assert!(!SigCache::default().contains(&entry, k1.public_key()));
    }

    /// server.md S-9.3 request limits: entries 1..=4096, batches <= 256, 32 MiB.
    #[test]
    fn request_limits() {
        assert!(Parsed::keyring_append(&vec![0u8; MAX_KEYRING_APPEND_BYTES + 1]).is_err());
        // Truncated / malformed CBOR.
        for bad in [&b""[..], &[0xa0][..], &[0xa1, 0x67][..], &[0xff][..]] {
            let e = Parsed::keyring_append(bad).unwrap_err();
            assert_eq!(e.code(), &ErrorCode::InvalidRequest);
        }
    }

    fn parsed(body: KeyringBody, len: usize) -> ParsedEntry {
        ParsedEntry {
            bytes: Bytes::from(vec![0u8; len]),
            entry: KeyringEntry {
                n: 1,
                sig: Default::default(),
                body,
                prev: Default::default(),
                suite: 1,
                log_seq: 0,
                log_head: HEAD_0,
                space_id: Default::default(),
                device_id: Default::default(),
                account_id: Default::default(),
            },
            space: [0; 16],
        }
    }

    /// Implementation note server-review-1 (DOS-1): entries are at most 16 MiB; a policy
    /// at most 64 KiB, 64 engines of at most 64 bytes (`KeyringState` keeps every policy).
    #[test]
    fn entry_size_limits() {
        use fsync_proto::keyring::PolicyBody;
        let policy = |n: usize, name: usize| {
            KeyringBody::Policy(PolicyBody {
                min_engine: (0..n).map(|i| (format!("{i:0name$}"), 1)).collect(),
            })
        };
        assert!(entry_limits(&parsed(policy(64, 64), 10_000)).is_ok());
        assert!(entry_limits(&parsed(policy(65, 8), 10_000)).is_err());
        assert!(entry_limits(&parsed(policy(1, 65), 10_000)).is_err());
        assert!(entry_limits(&parsed(policy(1, 8), MAX_POLICY_ENTRY_BYTES + 1)).is_err());
        let epoch_like = KeyringBody::Invite(fsync_proto::keyring::InviteBody::Cancel {
            invite_id: Default::default(),
        });
        assert!(entry_limits(&parsed(epoch_like.clone(), MAX_ENTRY_BYTES)).is_ok());
        assert!(entry_limits(&parsed(epoch_like, MAX_ENTRY_BYTES + 1)).is_err());
    }

    #[test]
    fn secs_conversion_saturates() {
        assert_eq!(secs_to_ms(2), 2000);
        assert!(secs_to_ms(u64::MAX) > 0);
    }

    #[test]
    fn email_lowercase_is_ascii_only() {
        assert_eq!(email_lc("Ä@B.c"), "Ä@b.c");
    }
}
