//! Checks shared by producers and receivers. Authorization and CAS live in the store.
use super::*;

impl Policy {
    /// Reject unknown or duplicate fields, ambiguous order and out-of-bounds integers.
    pub fn accepts(&self, fields: &[Value]) -> bool {
        !self.id.is_zero()
            && self.fields.len() <= MAX_FIELDS
            && self.fields.windows(2).all(|p| p[0].id < p[1].id)
            && self
                .fields
                .iter()
                .all(|f| !f.id.is_zero() && f.low <= f.high)
            && fields.len() <= self.fields.len()
            && fields.windows(2).all(|p| p[0].field < p[1].field)
            && fields.iter().all(|v| {
                self.fields
                    .iter()
                    .any(|f| f.id == v.field && (f.low..=f.high).contains(&v.value))
            })
    }
}

impl Epoch {
    /// Canonical access head at a verified prefix. Invitations do not admit
    /// a member until a signed admission. A content checkpoint never changes
    /// membership, key material or the minimum accepted engine.
    pub fn at(view: &crate::keyring::state::KeyringState, length: u32) -> Option<Self> {
        use crate::keyring::KeyringKind::*;
        if length > view.len() {
            return None;
        }
        for n in (0..length).rev() {
            match view.kind_at(n)? {
                Checkpoint | Invite => continue,
                Genesis | Member | Epoch | AccountKey | Policy => {
                    return Some(Self {
                        space: view.space_id(),
                        length: n + 1,
                        hash: Hash32(view.hash_at(n).0),
                        epoch: view.epoch_at(n + 1)?.0,
                    });
                }
            }
        }
        None
    }

    fn valid(&self) -> bool {
        !self.space.is_zero() && self.length > 0 && !self.hash.is_zero()
    }
}
impl Endpoint {
    fn valid(&self) -> bool {
        !self.id.is_zero() && self.incarnation > 0
    }
}
impl LinkKey {
    fn valid(&self) -> bool {
        !self.policy.is_zero()
            && !self.id.is_zero()
            && self.object.valid()
            && self.collection.valid()
    }
}
impl Attributes {
    fn valid(&self) -> bool {
        self.body.0.len() <= MAX_ATTRIBUTES && self.public.len() <= MAX_FIELDS
    }
}
impl Revision {
    fn valid(&self) -> bool {
        self.object.valid()
            && self.descriptor.0.len() <= MAX_DESCRIPTOR
            && self
                .media
                .as_ref()
                .is_none_or(|m| !m.manifest.is_zero() && !m.edges.is_zero())
            && self
                .distribution
                .as_ref()
                .is_none_or(|g| !g.generation.is_zero() && !g.wrap.is_zero())
    }

    /// Prevent accidental publication to the opposite confidentiality profile.
    pub fn matches_profile(&self, readable: bool) -> bool {
        if readable {
            self.recovery.0.is_empty() && self.distribution.is_none()
        } else {
            self.descriptor.0.len() >= 40
                && self.recovery.0.len() == fsync_crypto::wrap::KEM_WRAP_LEN
                && self
                    .distribution
                    .as_ref()
                    .is_none_or(|d| d.recovery.0.len() == fsync_crypto::wrap::KEM_WRAP_LEN)
        }
    }
}

impl Action {
    /// Content changes do not advance the authority log.
    pub fn controls_access(&self) -> bool {
        !matches!(
            self,
            // New objects always start private. Adding one cannot alter
            // a path or authorize reuse across a membership change.
            Self::Create(_)
                | Self::Update(_)
                | Self::Annotate(_)
                | Self::Refresh(_)
                | Self::Checkpoint(_)
                | Self::Collect(Collection {
                    previous: Some(_),
                    ..
                })
        )
    }

    /// Whether the additional reader-grant feature needs to be enabled.
    pub fn needs_grants(&self) -> bool {
        matches!(
            self,
            Self::Declare(Policy {
                access: Access::ReadCurrent,
                ..
            }) | Self::Grant(_)
                | Self::Certify(_)
                | Self::Refresh(_)
        )
    }
}

impl Statement {
    /// Canonical semantic checks independent of the current graph.
    pub fn valid(&self) -> bool {
        if self.minimum != VERSION
            || self.library.is_zero()
            || self.operation.is_zero()
            || self.author.account.is_zero()
            || self.author.device.is_zero()
            || (self.policy.sequence == 0) != self.policy.digest.is_zero()
            || self.expires_ms == 0
        {
            return false;
        }
        use Action::*;
        match &self.action {
            Enroll(v) => {
                v.source.valid()
                    && self.policy == Head::ZERO
                    && !v.instance.is_empty()
                    && v.instance.len() <= 2048
                    && !v.namespace.is_empty()
                    && v.namespace.len() <= 256
                    && !v.migration.is_zero()
            }
            Declare(p) => p.accepts(&[]),
            Withdraw(p) => !p.is_zero(),
            Collect(c) => {
                c.endpoint.valid()
                    && c.endpoint.incarnation == 1
                    && c.audience.valid()
                    && c.previous.is_none_or(|h| !h.is_zero())
                    && c.metadata.0.len() <= MAX_ATTRIBUTES
            }
            DeleteCollection(c) => c.valid(),
            Create(v) => {
                v.valid()
                    && v.previous.is_zero()
                    && v.object.incarnation == 1
                    && v.distribution.is_none()
            }
            Update(v) => v.valid() && !v.previous.is_zero(),
            Trash(t) | Purge(t) => t.object.valid() && !t.revision.is_zero(),
            Restore(r) => {
                !r.tombstone.is_zero()
                    && r.revision.valid()
                    && r.revision.previous.is_zero()
                    && r.revision.object.incarnation > 1
                    && r.revision.distribution.is_none()
            }
            Link(l) => {
                l.key.valid()
                    && l.audience.valid()
                    && l.attributes.valid()
                    && !l.policy_hash.is_zero()
                    && !l.revision.is_zero()
            }
            Unlink(k) => k.valid(),
            Annotate(a) => {
                a.key.valid() && a.audience.valid() && !a.previous.is_zero() && a.attributes.valid()
            }
            Certify(c) => {
                c.audience.valid()
                    && c.private.0.len() == fsync_crypto::wrap::SYM_WRAP_LEN
                    && fsync_crypto::kem::KemPublicKey::from_bytes(&c.public.0).is_ok()
            }
            Grant(g) => {
                g.object.valid() && !g.id.is_zero() && !g.revision.is_zero() && g.audience.valid()
            }
            Revoke(r) => !r.id.is_zero() && r.object.valid(),
            Refresh(r) => {
                r.object.valid()
                    && !r.path.id.is_zero()
                    && !r.revision.is_zero()
                    && r.audience.valid()
                    && !r.delivery.is_zero()
            }
            Checkpoint(c) => c.cut > 0 && !c.collections.is_zero() && !c.objects.is_zero(),
        }
    }
}

/// The first expiring grant in this authenticated audience at the specified
/// point, converted from keyring seconds to protocol milliseconds. Publishers
/// and servers both enforce it, independent of background membership cleanup.
pub fn audience_deadline(view: &crate::keyring::state::KeyringState, length: u32) -> Option<u64> {
    view.members_at(length)
        .filter_map(|m| m.expires)
        .min()
        .map(|s| s.saturating_mul(1000))
}

impl Action {
    /// A single audience affected by the operation. Object updates need a
    /// union over active grants. Checkpoints attest the entire library.
    pub fn audience(&self) -> Option<&Epoch> {
        match self {
            Self::Collect(c) => Some(&c.audience),
            Self::Link(l) => Some(&l.audience),
            Self::Annotate(a) => Some(&a.audience),
            Self::Grant(g) => Some(&g.audience),
            Self::Refresh(r) => Some(&r.audience),
            Self::Certify(c) => Some(&c.audience),
            _ => None,
        }
    }
    /// Expiration must not block an owner from withdrawing access or cleaning up.
    pub fn releases_content(&self) -> bool {
        self.audience().is_some() || matches!(self, Self::Update(_) | Self::Checkpoint(_))
    }
}
