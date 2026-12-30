//! Optional page-local references. Restore the precise signed records
//! before invoking the ordinary verification and projection code.
use super::*;
use std::collections::BTreeMap;

record! {
    /// Opt into page-local references on follow and compact. An old request
    /// always gets a page containing only the original three frame types.
    FollowWithReferences {
        /// VERSION for page references. On follow, use ADDITIONS for
        /// complete deliveries or PREPARING to accept pending ones too.
        version: u16,
        /// The ordinary byte budget and last durably committed cursor.
        /// Supplying a continuation also acknowledges its previous page.
        request: Follow,
    }
}

impl FollowWithReferences {
    /// Version for readers that also accept [FeedKind::AddedLinks] on follow.
    /// The underlying feed and signed records keep their original version.
    pub const ADDITIONS: u16 = 2;
    /// Also accepts new links whose key material has not yet arrived.
    pub const PREPARING: u16 = 3;
}

record! {
    /// The certificate is already bound by the signed approval and the
    /// envelope. Only a certificate present earlier on this page can be used.
    PriorCertificate {
        /// Same replacement commitment as [Material].
        replacement: Option<Signed>,
        /// References the certificate by its statement digest.
        opening: Opening,
        /// Same optional generation wrap as [Material].
        wrap: Option<Bytes>,
    }
}

record! {
    /// A link may omit its repeated policy. An approval carries the policy
    /// digest. An omitted certificate replaces only the material field.
    RepeatedPath {
        /// The original path with one or both duplicate fields omitted.
        path: FeedPath,
        /// A delivery with a prior certificate, mutually exclusive with material.
        prior: Option<PriorCertificate>,
    }
}

/// One table per response, never shared across cursors, pages or principals.
/// Inserting a record into this table does not establish its authenticity.
#[derive(Default)]
pub struct PageRecords {
    policies: BTreeMap<Hash32, Signed>,
    certificates: BTreeMap<Hash32, Signed>,
}

impl PageRecords {
    fn remember(&mut self, row: &FeedPath) {
        if let Some(p) = &row.policy {
            self.policies
                .entry(p.statement.digest())
                .or_insert_with(|| p.clone());
        }
        if let Some(m) = &row.material {
            self.certificates
                .entry(m.certificate.statement.digest())
                .or_insert_with(|| m.certificate.clone());
        }
    }

    /// Substitute only identical, previously emitted statements and signatures.
    /// All public and protected fields of the path are retained.
    pub fn encode_path(&mut self, mut path: FeedPath) -> Frame {
        let policy = matches!((&path.approval.statement.action,&path.policy),
            (Action::Link(l),Some(p)) if self.policies.get(&l.policy_hash)==Some(p));
        let certificate = path.material.as_ref().is_some_and(|m| {
            self.certificates.get(&m.opening.envelope.certificate) == Some(&m.certificate)
        });
        if policy {
            path.policy = None;
        }
        let prior = if certificate {
            path.material.take().map(|m| PriorCertificate {
                opening: m.opening,
                replacement: m.replacement,
                wrap: m.wrap,
            })
        } else {
            None
        };
        self.remember(&path);
        if policy || certificate {
            Frame::Repeated(Bytes(RepeatedPath { path, prior }.to_cbor()))
        } else {
            Frame::Path(Bytes(path.to_cbor()))
        }
    }

    /// Expand a path, rejecting incomplete or conflicting references. The
    /// output still requires the full set of normal path checks.
    pub fn decode_path(&mut self, frame: &Frame) -> Option<FeedPath> {
        let row = match frame {
            Frame::Path(raw) => crate::from_slice(&raw.0).ok()?,
            Frame::Repeated(raw) => {
                let RepeatedPath { mut path, prior } = crate::from_slice(&raw.0).ok()?;
                let mut reused = false;
                if let Action::Link(l) = &path.approval.statement.action
                    && path.policy.is_none()
                {
                    path.policy = Some(self.policies.get(&l.policy_hash)?.clone());
                    reused = true;
                }
                if let Some(p) = prior {
                    if path.material.is_some() {
                        return None;
                    }
                    let certificate = self
                        .certificates
                        .get(&p.opening.envelope.certificate)?
                        .clone();
                    path.material = Some(Material {
                        certificate,
                        replacement: p.replacement,
                        opening: p.opening,
                        wrap: p.wrap,
                    });
                    reused = true;
                }
                if !reused {
                    return None;
                }
                path
            }
            _ => return None,
        };
        self.remember(&row);
        Some(row)
    }
}
