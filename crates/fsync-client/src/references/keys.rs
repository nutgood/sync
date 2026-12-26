//! Suite-1 envelopes with typed, domain-separated bindings. An object key
//! never unwraps an audience epoch key or an owner credential.
use super::*;
use fsync_crypto::{
    aead,
    wrap::{KemWrapAd, SymWrapAd, kem_unwrap, kem_wrap, sym_unwrap, sym_wrap},
};
use zeroize::Zeroizing;

pub(super) fn seal(key: &AeadKey, ad: &[u8; 32], data: &[u8]) -> Result<Bytes, Error> {
    let mut nonce = [0; 24];
    rng::fill(&mut nonce)?;
    let mut bytes = nonce.to_vec();
    bytes.extend(aead::seal(key, &nonce, ad, data));
    Ok(Bytes(bytes))
}

pub(super) fn open(
    key: &AeadKey,
    ad: &[u8; 32],
    bytes: &Bytes,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    let Some((nonce, ct)) = bytes.0.split_first_chunk::<24>() else {
        return Err(invalid());
    };
    Ok(Zeroizing::new(
        aead::open(key, nonce, ad, ct).map_err(|_| invalid())?,
    ))
}

impl Library {
    fn binding(&self, domain: &'static str, parts: &[&[u8]]) -> [u8; 32] {
        let mut input = Vec::with_capacity(parts.len() + 3);
        input.push(self.scope.library.as_ref());
        input.push(self.scope.owner.as_ref());
        input.push(self.scope.enrollment.as_ref());
        input.extend_from_slice(parts);
        hash::hash(domain, &input)
    }

    pub(super) fn descriptor_ad(&self, r: &Revision, policy: &Head) -> [u8; 32] {
        self.binding(
            ctx::REF_DESCRIPTOR,
            &[
                &r.object.to_cbor(),
                &policy.to_cbor(),
                r.previous.as_ref(),
                &r.media.to_cbor(),
            ],
        )
    }

    pub(super) fn attribute_ad(&self, key: &LinkKey, e: &Epoch) -> [u8; 32] {
        self.binding(ctx::REF_ATTRIBUTE, &[b"link", &key.to_cbor(), &e.to_cbor()])
    }

    pub(super) fn album_ad(&self, album: &Endpoint, e: &Epoch) -> [u8; 32] {
        self.binding(
            ctx::REF_ATTRIBUTE,
            &[b"collection", &album.to_cbor(), &e.to_cbor()],
        )
    }

    pub(super) fn audience_secret(&self, e: &Epoch) -> Result<AeadKey, Error> {
        self.check_epoch(e)?;
        let k = Deriver::new(&self.inner)
            .epoch_keys(&e.space, e.epoch)
            .ok_or(Error::KeyUnavailable)?;
        let secret = hash::kdf(
            k.sek.expose_secret(),
            ctx::REF_AUDIENCE,
            &[
                self.scope.library.as_ref(),
                self.scope.enrollment.as_ref(),
                &e.to_cbor(),
            ],
        );
        Ok(AeadKey::from_bytes(*secret))
    }

    fn certificate_ad(&self, e: &Epoch, public: &[u8]) -> SymWrapAd {
        SymWrapAd::ReferenceAudience {
            binding: self.binding(ctx::REF_AUDIENCE, &[&e.to_cbor(), public]),
        }
    }

    pub(super) fn issue(&self, audience: Epoch) -> Result<Certificate, Error> {
        let seed = KeySeed::generate()?;
        let pair = KemKeyPair::from_seed(&seed);
        let public = pair.public_key().as_bytes();
        let private = sym_wrap(
            &self.audience_secret(&audience)?,
            seed.expose_secret(),
            &self.certificate_ad(&audience, public),
        )?;
        Ok(Certificate {
            audience,
            public: Bytes(public.to_vec()),
            private: Bytes(private.to_vec()),
        })
    }

    pub(super) fn certified_key(&self, c: &Certificate) -> Result<KemKeyPair, Error> {
        let seed = sym_unwrap(
            &self.audience_secret(&c.audience)?,
            &c.private.0,
            &self.certificate_ad(&c.audience, &c.public.0),
        )?;
        let pair = KemKeyPair::from_seed(&KeySeed::from_bytes(*seed));
        if pair.public_key().as_bytes() != c.public.0 {
            return Err(invalid());
        }
        Ok(pair)
    }

    pub(super) fn owner_wrap(&self, key: &AeadKey, ad: KemWrapAd) -> Result<Bytes, Error> {
        let chain = self
            .inner
            .chain(&self.scope.owner)
            .ok_or(Error::KeyUnavailable)?;
        let public = &chain
            .current_generation(&chain.primary_key_id())
            .ok_or(Error::KeyUnavailable)?
            .public;
        Ok(Bytes(kem_wrap(public, key.expose_secret(), &ad)?))
    }

    pub(super) fn recover(&self, s: &Statement, generation: bool) -> Result<AeadKey, Error> {
        let owner = self.inner.ready_identity()?;
        if s.author.account != self.scope.owner || owner.account_id() != self.scope.owner {
            return Err(Error::KeyUnavailable);
        }
        let chain = self
            .inner
            .chain(&self.scope.owner)
            .ok_or(Error::KeyUnavailable)?;
        let primary = chain.primary_key_id();
        let key = chain
            .generation_at(&primary, s.author.chain_length)
            .ok_or(Error::KeyUnavailable)?;
        let secret = owner
            .akey(&primary, key.generation)
            .ok_or(Error::KeyUnavailable)?;
        let r = s.action.revision().ok_or_else(invalid)?;
        let binding = self.descriptor_ad(r, &s.policy);
        let (wrap, ad) = if generation {
            let d = r.distribution.as_ref().ok_or(Error::KeyUnavailable)?;
            (
                &d.recovery.0,
                KemWrapAd::ReferenceGenerationRecovery {
                    binding: self.generation_ad(&r.object, &s.policy, d.generation),
                },
            )
        } else {
            (&r.recovery.0, KemWrapAd::ReferenceRecovery { binding })
        };
        Ok(AeadKey::from_bytes(*kem_unwrap(&secret, wrap, &ad)?))
    }

    pub(super) fn generation_ad(&self, ep: &Endpoint, head: &Head, generation: RefId) -> [u8; 32] {
        self.binding(
            ctx::REF_DELIVERY,
            &[
                b"generation",
                &ep.to_cbor(),
                &head.to_cbor(),
                generation.as_ref(),
            ],
        )
    }

    pub(super) fn revision_ad(&self, r: &Revision, head: &Head, generation: RefId) -> SymWrapAd {
        SymWrapAd::ReferenceRevision {
            binding: self.binding(
                ctx::REF_DELIVERY,
                &[
                    b"revision",
                    &self.descriptor_ad(r, head),
                    generation.as_ref(),
                ],
            ),
        }
    }

    pub(super) fn recipient_ad(
        &self,
        e: &Envelope,
        object: &Endpoint,
        head: &Head,
        kind: Kind,
    ) -> KemWrapAd {
        let digest = self.binding(
            ctx::REF_DELIVERY,
            &[
                b"path",
                &object.to_cbor(),
                &head.to_cbor(),
                &e.path.to_cbor(),
                &e.audience.to_cbor(),
                e.certificate.as_ref(),
            ],
        );
        match kind {
            Kind::Current(revision) => KemWrapAd::ReferenceCurrent {
                binding: self.binding(ctx::REF_DELIVERY, &[&digest, revision.as_ref()]),
            },
            Kind::Generation(generation) => KemWrapAd::ReferenceGeneration {
                binding: self.binding(ctx::REF_DELIVERY, &[&digest, generation.as_ref()]),
            },
        }
    }

    pub(super) fn envelope(
        &self,
        object: &Endpoint,
        path: Path,
        audience: Epoch,
        key: &AeadKey,
        kind: Kind,
        policy: &Head,
    ) -> Result<Envelope, Error> {
        let (digest, c) = self
            .graph
            .certificates
            .get(&audience.space)
            .filter(|(_, c)| c.audience == audience)
            .ok_or(Error::KeyUnavailable)?;
        let public = KemPublicKey::from_bytes(&c.public.0)?;
        let mut e = Envelope {
            path,
            audience,
            certificate: *digest,
            sealed: Bytes::default(),
        };
        let ad = self.recipient_ad(&e, object, policy, kind);
        e.sealed = Bytes(kem_wrap(&public, key.expose_secret(), &ad)?);
        Ok(e)
    }
}

pub(super) enum Kind {
    Current(Hash32),
    Generation(RefId),
}
