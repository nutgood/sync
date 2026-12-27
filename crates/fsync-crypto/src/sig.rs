//! Composite ML-DSA-65 + ECDSA P-384 signatures (crypto.md C-4, C-5.3, C-7; RFC 10073
//! `id-MLDSA65-ECDSA-P384-SHA512`) with the strict profile of C-7.5.

use ml_dsa::signature::{Keypair, Signer, Verifier};
use ml_dsa::{EncodedVerifyingKey, MlDsa65};
use p384::ecdsa::{
    Signature as EcSignature, SigningKey as EcSigningKey, VerifyingKey as EcVerifyingKey,
};
use sha2::{Digest, Sha512};
use zeroize::{Zeroize, Zeroizing};

use crate::p384util::{POINT_LEN, encode_point, p384_scalar, parse_point};
use crate::secret::KeySeed;
use crate::suite::{SUITE_1, check_leading};
use crate::{CryptoError, ctx, hash};

const MLDSA_PK_LEN: usize = 1952;
const MLDSA_SIG_LEN: usize = 3309;
/// Shortest DER `Ecdsa-Sig-Value` (1-byte `r` and `s`).
const DER_MIN: usize = 8;
/// Longest DER `Ecdsa-Sig-Value` for P-384 (49-byte `r` and `s`).
const DER_MAX: usize = 104;

/// `0x01 ‖ mldsa_pk (1952) ‖ p384_point (97)` (C-4.1).
pub const PUBLIC_KEY_LEN: usize = 1 + MLDSA_PK_LEN + POINT_LEN;
/// Shortest valid encoded signature (C-4.2).
pub const SIGNATURE_MIN_LEN: usize = 1 + MLDSA_SIG_LEN + DER_MIN;
/// Longest valid encoded signature (C-4.2).
pub const SIGNATURE_MAX_LEN: usize = 1 + MLDSA_SIG_LEN + DER_MAX;

/// RFC 10073 §3.2 Prefix.
const PREFIX: &[u8] = b"CompositeAlgorithmSignatures2025";
/// RFC 10073 Label of `id-MLDSA65-ECDSA-P384-SHA512`; also the ML-DSA context.
const LABEL: &[u8] = b"COMPSIG-MLDSA65-ECDSA-P384-SHA512";

/// `M' = Prefix ‖ Label ‖ len(ctx_rfc) ‖ ctx_rfc ‖ SHA-512(M)` (RFC 10073 §3.2).
fn m_prime(ctx_rfc: &[u8], ph: &[u8; 64]) -> Vec<u8> {
    let mut v = Vec::with_capacity(PREFIX.len() + LABEL.len() + 1 + ctx_rfc.len() + 64);
    v.extend_from_slice(PREFIX);
    v.extend_from_slice(LABEL);
    v.push(ctx_rfc.len() as u8);
    v.extend_from_slice(ctx_rfc);
    v.extend_from_slice(ph);
    v
}

/// `SHA-512(ctx ‖ parts…)`, streamed (C-7.1, C-7.2).
fn protocol_ph(ctx: &'static str, body: &[&[u8]]) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(ctx.as_bytes());
    for p in body {
        h.update(p);
    }
    h.finalize().into()
}

/// A parsed composite signature public key. Parsing expands ML-DSA's matrix; cache it.
#[derive(Clone)]
pub struct SigPublicKey {
    bytes: Box<[u8; PUBLIC_KEY_LEN]>,
    vk: Box<ml_dsa::VerifyingKey<MlDsa65>>,
    ec: EcVerifyingKey,
}

impl SigPublicKey {
    /// Parses with the C-4.2 rules: known suite, exact length, strict P-384 point. Any 1952
    /// bytes decode as an ML-DSA public key.
    pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError> {
        check_leading("SigPublicKey", b)?;
        let bytes: &[u8; PUBLIC_KEY_LEN] = b.try_into().map_err(|_| CryptoError::BadLength {
            what: "SigPublicKey",
            got: b.len(),
        })?;
        let enc = EncodedVerifyingKey::<MlDsa65>::try_from(&bytes[1..1 + MLDSA_PK_LEN])
            .map_err(|_| CryptoError::InvalidPublicKey)?;
        let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&enc);
        let point = parse_point(&bytes[1 + MLDSA_PK_LEN..]).ok_or(CryptoError::InvalidPublicKey)?;
        Ok(SigPublicKey {
            bytes: Box::new(*bytes),
            vk: Box::new(vk),
            ec: EcVerifyingKey::from(point),
        })
    }

    /// The 2050-byte encoding.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..]
    }

    /// `sig_fingerprint = H(SIG_FINGERPRINT, bytes)` (C-4.3). Display and caching only.
    pub fn fingerprint(&self) -> [u8; 32] {
        hash::hash(ctx::SIG_FINGERPRINT, &[self.as_bytes()])
    }

    /// C-7.3 / C-7.5: verifies `sig` over `M = ctx ‖ body…`. Both components must verify.
    pub fn verify(
        &self,
        ctx: &'static str,
        body: &[&[u8]],
        sig: &Signature,
    ) -> Result<(), CryptoError> {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("verify", ctx);
        let (ml, ec) = sig.components()?;
        let mp = m_prime(&[], &protocol_ph(ctx, body));
        let ml_ok = self.vk.verify_with_context(&mp, LABEL, &ml);
        let ec_ok = self.ec.verify(&mp, &ec).is_ok();
        if ml_ok && ec_ok {
            Ok(())
        } else {
            Err(CryptoError::BadSignature)
        }
    }
}

impl PartialEq for SigPublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.bytes[..] == other.bytes[..]
    }
}
impl Eq for SigPublicKey {}

impl core::fmt::Debug for SigPublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let fp = self.fingerprint();
        write!(f, "SigPublicKey(fp ")?;
        for b in &fp[..8] {
            write!(f, "{b:02x}")?;
        }
        write!(f, "…)")
    }
}

/// An encoded composite signature that passed the strict profile (C-4.2, C-7.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature(Vec<u8>);

impl Signature {
    /// Strict parse (C-7.5): known suite; `3318 <= len <= 3414`; the ML-DSA part passes
    /// `sigDecode` and re-encodes to the same bytes; the ECDSA part is canonical DER with no
    /// trailing bytes and low S.
    pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError> {
        check_leading("Signature", b)?;
        if !(SIGNATURE_MIN_LEN..=SIGNATURE_MAX_LEN).contains(&b.len()) {
            return Err(CryptoError::BadLength {
                what: "Signature",
                got: b.len(),
            });
        }
        let s = Signature(b.to_vec());
        s.components()?;
        Ok(s)
    }

    /// The encoding, suite byte first.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    fn components(&self) -> Result<(ml_dsa::Signature<MlDsa65>, EcSignature), CryptoError> {
        let b = &self.0;
        let ml_bytes = &b[1..1 + MLDSA_SIG_LEN];
        let ml = ml_dsa::Signature::<MlDsa65>::try_from(ml_bytes)
            .map_err(|_| CryptoError::MalformedSignature)?;
        if ml.encode().as_slice() != ml_bytes {
            return Err(CryptoError::MalformedSignature);
        }
        let der = &b[1 + MLDSA_SIG_LEN..];
        let ec = EcSignature::from_der(der).map_err(|_| CryptoError::MalformedSignature)?;
        if ec.to_der().as_bytes() != der {
            return Err(CryptoError::MalformedSignature);
        }
        if ec.normalize_s() != ec {
            return Err(CryptoError::MalformedSignature);
        }
        Ok((ml, ec))
    }
}

/// A composite signing key pair derived from its 32-byte seed (C-5.3, C-5.5).
pub struct SigKeyPair {
    seed: KeySeed,
    sk: Box<ml_dsa::SigningKey<MlDsa65>>,
    ec: EcSigningKey,
    public: SigPublicKey,
}

impl SigKeyPair {
    /// A key pair from a fresh random seed.
    pub fn generate() -> Result<Self, CryptoError> {
        Ok(Self::from_seed(&KeySeed::generate()?))
    }

    /// C-5.3: `ξ = KDF(s, SIG_KEYGEN_MLDSA, "")`, `y = p384_scalar(SIG_KEYGEN_P384, s)`.
    pub fn from_seed(seed: &KeySeed) -> Self {
        let s = seed.expose_secret();
        // ξ is derived into a Zeroizing buffer, copied in place, and both are wiped (C-24).
        let xi = hash::kdf(s, ctx::SIG_KEYGEN_MLDSA, &[]);
        let mut xi_arr = ml_dsa::B32::default();
        xi_arr.copy_from_slice(xi.as_ref());
        drop(xi);
        let sk = ml_dsa::SigningKey::<MlDsa65>::from_seed(&xi_arr);
        xi_arr.as_mut_slice().zeroize();
        let ec_secret = p384_scalar(ctx::SIG_KEYGEN_P384, s);
        let point = ec_secret.public_key();
        let ec = EcSigningKey::from(ec_secret);
        let mut bytes = Box::new([0u8; PUBLIC_KEY_LEN]);
        bytes[0] = SUITE_1.id();
        let vk = sk.verifying_key();
        bytes[1..1 + MLDSA_PK_LEN].copy_from_slice(vk.encode().as_slice());
        bytes[1 + MLDSA_PK_LEN..].copy_from_slice(&encode_point(&point));
        let public = SigPublicKey {
            bytes,
            vk: Box::new(vk),
            ec: EcVerifyingKey::from(point),
        };
        SigKeyPair {
            seed: seed.clone(),
            sk: Box::new(sk),
            ec,
            public,
        }
    }

    /// The seed, which is the private key (C-5.5).
    pub fn seed(&self) -> &KeySeed {
        &self.seed
    }

    /// The public key.
    pub fn public_key(&self) -> &SigPublicKey {
        &self.public
    }

    /// Signs `M = ctx ‖ body…`; hedged ML-DSA with 32 random bytes (C-7.2, C-7.4).
    pub fn sign(&self, ctx: &'static str, body: &[&[u8]]) -> Result<Signature, CryptoError> {
        let mut rnd = Zeroizing::new([0u8; 32]);
        crate::rng::fill(rnd.as_mut())?;
        Ok(self.sign_with_rnd(ctx, body, &rnd))
    }

    /// Deterministic signing (`rnd = 0^32`) for test vectors (C-7.4).
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn sign_deterministic(&self, ctx: &'static str, body: &[&[u8]]) -> Signature {
        self.sign_with_rnd(ctx, body, &[0u8; 32])
    }

    fn sign_with_rnd(&self, ctx: &'static str, body: &[&[u8]], rnd: &[u8; 32]) -> Signature {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("sign", ctx);
        let mp = m_prime(&[], &protocol_ph(ctx, body));
        let mut rnd_arr = ml_dsa::B32::default();
        rnd_arr.copy_from_slice(rnd);
        // FIPS 204 Algorithm 2: M'' = 0 ‖ len(ctx) ‖ ctx ‖ M', ctx = Label (C-7.4).
        let ml = self
            .sk
            .expanded_key()
            .sign_internal(&[&[0u8], &[LABEL.len() as u8], LABEL, &mp], &rnd_arr);
        rnd_arr.as_mut_slice().zeroize();
        // RFC 6979 deterministic ECDSA over SHA-384(M'), then low-S (C-7.5).
        let ec: EcSignature = self.ec.sign(&mp);
        let ec = ec.normalize_s();
        let mut out = Vec::with_capacity(SIGNATURE_MAX_LEN);
        out.push(SUITE_1.id());
        out.extend_from_slice(ml.encode().as_slice());
        out.extend_from_slice(ec.to_der().as_bytes());
        Signature(out)
    }
}

impl core::fmt::Debug for SigKeyPair {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SigKeyPair({:?}, <redacted>)", self.public)
    }
}

/// Plain RFC 10073 verification without the suite byte and without the C-7.5 extra checks,
/// for the RFC's own vectors (C-7.5, C-27).
#[cfg(test)]
pub(crate) fn verify_rfc10073(pk_raw: &[u8], m: &[u8], ctx_rfc: &[u8], sig_raw: &[u8]) -> bool {
    let Ok(enc) = EncodedVerifyingKey::<MlDsa65>::try_from(&pk_raw[..MLDSA_PK_LEN]) else {
        return false;
    };
    let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&enc);
    let Some(point) = parse_point(&pk_raw[MLDSA_PK_LEN..]) else {
        return false;
    };
    let ec_vk = EcVerifyingKey::from(point);
    if sig_raw.len() < MLDSA_SIG_LEN {
        return false;
    }
    let Ok(ml) = ml_dsa::Signature::<MlDsa65>::try_from(&sig_raw[..MLDSA_SIG_LEN]) else {
        return false;
    };
    let Ok(ec) = EcSignature::from_der(&sig_raw[MLDSA_SIG_LEN..]) else {
        return false;
    };
    let ph: [u8; 64] = Sha512::digest(m).into();
    let mp = m_prime(ctx_rfc, &ph);
    vk.verify_with_context(&mp, LABEL, &ml) && ec_vk.verify(&mp, &ec).is_ok()
}

/// Regenerates the raw RFC public key from the RFC private key (`sk` = ML-DSA seed ‖
/// P-384 scalar), for the C-27 external vector.
#[cfg(test)]
pub(crate) fn rfc10073_pk_from_sk(mldsa_seed: &[u8; 32], ec_scalar: &[u8; 48]) -> Vec<u8> {
    let sk = ml_dsa::SigningKey::<MlDsa65>::from_seed(&ml_dsa::B32::from(*mldsa_seed));
    let ec = p384::SecretKey::from_bytes(&(*ec_scalar).into()).unwrap();
    let mut pk = sk.verifying_key().encode().to_vec();
    pk.extend_from_slice(&encode_point(&ec.public_key()));
    pk
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn kp(b: u8) -> SigKeyPair {
        SigKeyPair::from_seed(&KeySeed::from_bytes([b; 32]))
    }

    /// crypto.md C-27 known answers for SigKeyPair::from_seed(00..1f) (C-5.3).
    #[test]
    fn keygen_known_answer() {
        let kp = SigKeyPair::from_seed(&KeySeed::from_bytes(core::array::from_fn(|i| i as u8)));
        let pk = kp.public_key().as_bytes();
        assert_eq!(pk.len(), 2050);
        assert_eq!(pk[0], 1);
        assert_eq!(hex::encode(&pk[1..9]), "1cc0c11eb0dbb603");
        assert_eq!(hex::encode(&pk[1953..1962]), "040faf2ef988f87d3c");
    }

    /// crypto.md C-7.2/C-7.3: sign and verify; tampering with message, context or key fails
    /// with BadSignature (spec 4.1 composite signature).
    #[test]
    fn sign_verify() {
        let k = kp(1);
        let sig = k.sign(ctx::BATCH_SIG, &[b"hello", b" world"]).unwrap();
        let len = sig.as_bytes().len();
        assert!((SIGNATURE_MIN_LEN..=SIGNATURE_MAX_LEN).contains(&len));
        k.public_key()
            .verify(ctx::BATCH_SIG, &[b"hello world"], &sig)
            .unwrap();
        assert_eq!(
            k.public_key()
                .verify(ctx::BATCH_SIG, &[b"hello worle"], &sig),
            Err(CryptoError::BadSignature)
        );
        assert_eq!(
            k.public_key()
                .verify(ctx::CHAIN_SIG, &[b"hello world"], &sig),
            Err(CryptoError::BadSignature)
        );
        assert_eq!(
            kp(2)
                .public_key()
                .verify(ctx::BATCH_SIG, &[b"hello world"], &sig),
            Err(CryptoError::BadSignature)
        );
        // re-parse
        let s2 = Signature::from_bytes(sig.as_bytes()).unwrap();
        assert_eq!(s2, sig);
        let pk2 = SigPublicKey::from_bytes(k.public_key().as_bytes()).unwrap();
        pk2.verify(ctx::BATCH_SIG, &[b"hello world"], &s2).unwrap();
    }

    /// crypto.md C-7.4: hedged signing differs per call; the deterministic mode is stable
    /// and equals FIPS 204 sign_deterministic with ctx = Label.
    #[test]
    fn hedged_and_deterministic() {
        let k = kp(3);
        let a = k.sign(ctx::KEYRING_SIG, &[b"x"]).unwrap();
        let b = k.sign(ctx::KEYRING_SIG, &[b"x"]).unwrap();
        assert_ne!(a, b);
        let d1 = k.sign_deterministic(ctx::KEYRING_SIG, &[b"x"]);
        let d2 = k.sign_deterministic(ctx::KEYRING_SIG, &[b"x"]);
        assert_eq!(d1, d2);
        let mp = m_prime(&[], &protocol_ph(ctx::KEYRING_SIG, &[b"x"]));
        let fips = k.sk.expanded_key().sign_deterministic(&mp, LABEL).unwrap();
        assert_eq!(
            fips.encode().as_slice(),
            &d1.as_bytes()[1..1 + MLDSA_SIG_LEN]
        );
        // Signers always emit low-S (C-7.5).
        let (_, ec) = d1.components().unwrap();
        assert_eq!(ec.normalize_s(), ec);
    }

    /// Builds a signature with an arbitrary ECDSA DER tail for negative tests.
    pub(crate) fn with_der(sig: &Signature, der: &[u8]) -> Vec<u8> {
        let mut v = sig.as_bytes()[..1 + MLDSA_SIG_LEN].to_vec();
        v.extend_from_slice(der);
        v
    }

    /// The high-S twin of a valid signature (s' = n - s), valid under plain RFC 10073.
    pub(crate) fn high_s(sig: &Signature) -> Vec<u8> {
        let (_, ec) = sig.components().unwrap();
        let s: p384::Scalar = *ec.s();
        let s_neg = -s;
        let hi = EcSignature::from_scalars(ec.r().to_bytes(), s_neg.to_bytes()).unwrap();
        assert_ne!(hi.normalize_s(), hi);
        with_der(sig, hi.to_der().as_bytes())
    }

    /// Non-canonical DER for the same (r, s): long-form length octet.
    pub(crate) fn non_canonical_der(sig: &Signature) -> Vec<u8> {
        let der = &sig.as_bytes()[1 + MLDSA_SIG_LEN..];
        assert!(der[1] < 0x80);
        let mut v = vec![0x30, 0x81, der[1]];
        v.extend_from_slice(&der[2..]);
        with_der(sig, &v)
    }

    /// crypto.md C-7.5 / S-3: high-S, non-canonical DER, trailing bytes, wrong suite, bad
    /// ML-DSA encoding and bad lengths are rejected even though the math may verify.
    #[test]
    fn strict_profile_rejects() {
        let k = kp(4);
        let sig = k.sign_deterministic(ctx::CHAIN_SIG, &[b"entry"]);
        // high-S
        let hs = high_s(&sig);
        assert_eq!(
            Signature::from_bytes(&hs).unwrap_err(),
            CryptoError::MalformedSignature
        );
        // ...which plain RFC 10073 accepts.
        let raw_pk = &k.public_key().as_bytes()[1..];
        let ph_msg = [ctx::CHAIN_SIG.as_bytes(), b"entry"].concat();
        assert!(verify_rfc10073(raw_pk, &ph_msg, &[], &hs[1..]));
        assert!(verify_rfc10073(raw_pk, &ph_msg, &[], &sig.as_bytes()[1..]));
        // non-canonical DER
        let nc = non_canonical_der(&sig);
        assert_eq!(
            Signature::from_bytes(&nc).unwrap_err(),
            CryptoError::MalformedSignature
        );
        // trailing byte
        let mut tr = sig.as_bytes().to_vec();
        tr.push(0);
        let e = Signature::from_bytes(&tr).unwrap_err();
        assert!(e == CryptoError::MalformedSignature || matches!(e, CryptoError::BadLength { .. }));
        // wrong suite
        let mut ws = sig.as_bytes().to_vec();
        ws[0] = 2;
        assert_eq!(
            Signature::from_bytes(&ws).unwrap_err(),
            CryptoError::UnsupportedSuite(2)
        );
        // lengths
        assert!(matches!(
            Signature::from_bytes(&sig.as_bytes()[..SIGNATURE_MIN_LEN - 1]),
            Err(CryptoError::BadLength { .. })
        ));
        assert!(matches!(
            Signature::from_bytes(&vec![1u8; SIGNATURE_MAX_LEN + 1]),
            Err(CryptoError::BadLength { .. })
        ));
        assert!(matches!(
            Signature::from_bytes(&[]),
            Err(CryptoError::BadLength { .. })
        ));
        // ML-DSA hint not canonical: set the last hint-count byte to an impossible value.
        let mut mh = sig.as_bytes().to_vec();
        mh[MLDSA_SIG_LEN] = 0xff;
        assert_eq!(
            Signature::from_bytes(&mh).unwrap_err(),
            CryptoError::MalformedSignature
        );
        // garbage DER
        let g = with_der(&sig, &[0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01]);
        assert_eq!(
            Signature::from_bytes(&g).unwrap_err(),
            CryptoError::MalformedSignature
        );
    }

    /// crypto.md C-7.3: a valid ML-DSA part with someone else's ECDSA part fails (both
    /// components must verify).
    #[test]
    fn mixed_components_fail() {
        let a = kp(5).sign_deterministic(ctx::BATCH_SIG, &[b"m"]);
        let b = kp(6).sign_deterministic(ctx::BATCH_SIG, &[b"m"]);
        let mixed = with_der(&a, &b.as_bytes()[1 + MLDSA_SIG_LEN..]);
        let mixed = Signature::from_bytes(&mixed).unwrap();
        assert_eq!(
            kp(5).public_key().verify(ctx::BATCH_SIG, &[b"m"], &mixed),
            Err(CryptoError::BadSignature)
        );
        let mixed2 = [
            &b.as_bytes()[..1 + MLDSA_SIG_LEN],
            &a.as_bytes()[1 + MLDSA_SIG_LEN..],
        ]
        .concat();
        let mixed2 = Signature::from_bytes(&mixed2).unwrap();
        assert_eq!(
            kp(5).public_key().verify(ctx::BATCH_SIG, &[b"m"], &mixed2),
            Err(CryptoError::BadSignature)
        );
    }

    /// crypto.md C-4.2: strict signature public key parsing.
    #[test]
    fn public_key_parse_rejects() {
        let good = kp(7).public_key().as_bytes().to_vec();
        let mut b = good.clone();
        b[0] = 0;
        assert_eq!(
            SigPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::UnsupportedSuite(0)
        );
        assert!(matches!(
            SigPublicKey::from_bytes(&good[..2049]),
            Err(CryptoError::BadLength { .. })
        ));
        let mut b = good.clone();
        b[2049] ^= 1;
        assert_eq!(
            SigPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidPublicKey
        );
        let mut b = good.clone();
        b[1953] = 0x02;
        assert_eq!(
            SigPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidPublicKey
        );
    }
}
