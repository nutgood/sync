//! Composite ML-KEM-768 + ECDH P-384 KEM (crypto.md C-4, C-5.2, C-6).
//!
//! draft-ietf-lamps-pq-composite-kem-24 `id-MLKEM768-ECDH-P384-SHA3-256`, with the leading
//! suite byte of C-4.

use ml_kem::kem::{Decapsulate, KeyExport};
use ml_kem::{DecapsulationKey, EncapsulationKey, MlKem768};
use p384::{PublicKey, SecretKey};
use sha3::{Digest, Sha3_256};
use zeroize::{Zeroize, Zeroizing};

use crate::p384util::{POINT_LEN, encode_point, p384_scalar, parse_point};
use crate::secret::{KemSharedSecret, KeySeed};
use crate::suite::{SUITE_1, check_leading};
use crate::{CryptoError, ctx, hash};

/// ML-KEM-768 encapsulation key length (FIPS 203 ByteEncode).
const MLKEM_EK_LEN: usize = 1184;
/// ML-KEM-768 ciphertext length.
const MLKEM_CT_LEN: usize = 1088;
/// `0x01 ‖ mlkem_ek (1184) ‖ p384_point (97)` (C-4.1).
pub const PUBLIC_KEY_LEN: usize = 1 + MLKEM_EK_LEN + POINT_LEN;
/// `0x01 ‖ mlkem_ct (1088) ‖ p384_ephemeral_point (97)` (C-4.1).
pub const CIPHERTEXT_LEN: usize = 1 + MLKEM_CT_LEN + POINT_LEN;
/// KEM combiner label (draft-24 §3.4).
const COMBINER_LABEL: &[u8] = b"MLKEM768-P384";

/// A parsed, validated composite KEM public key.
#[derive(Clone)]
pub struct KemPublicKey {
    bytes: Box<[u8; PUBLIC_KEY_LEN]>,
    ek: Box<EncapsulationKey<MlKem768>>,
    point: PublicKey,
}

impl KemPublicKey {
    /// Parses with every C-4.2 rule: known suite, exact length, ML-KEM modulus check, strict
    /// uncompressed P-384 point.
    pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError> {
        check_leading("KemPublicKey", b)?;
        let bytes: &[u8; PUBLIC_KEY_LEN] = b.try_into().map_err(|_| CryptoError::BadLength {
            what: "KemPublicKey",
            got: b.len(),
        })?;
        let ek_arr = ml_kem::array::Array::try_from(&bytes[1..1 + MLKEM_EK_LEN])
            .map_err(|_| CryptoError::InvalidPublicKey)?;
        let ek = EncapsulationKey::<MlKem768>::new(&ek_arr)
            .map_err(|_| CryptoError::InvalidPublicKey)?;
        let point = parse_point(&bytes[1 + MLKEM_EK_LEN..]).ok_or(CryptoError::InvalidPublicKey)?;
        Ok(KemPublicKey {
            bytes: Box::new(*bytes),
            ek: Box::new(ek),
            point,
        })
    }

    /// The 1282-byte encoding, suite byte first.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..]
    }

    /// `kem_fingerprint = H(KEM_FINGERPRINT, bytes)` (C-4.3). Used only inside KEM-wrap AD.
    pub fn fingerprint(&self) -> [u8; 32] {
        hash::hash(ctx::KEM_FINGERPRINT, &[self.as_bytes()])
    }

    /// Encapsulates with fresh randomness `(m, e)` (C-6.2).
    pub fn encapsulate(&self) -> Result<(KemCiphertext, KemSharedSecret), CryptoError> {
        let mut m = Zeroizing::new([0u8; 32]);
        let mut e = Zeroizing::new([0u8; 32]);
        crate::rng::fill(m.as_mut())?;
        crate::rng::fill(e.as_mut())?;
        Ok(self.encaps_inner(&m, &e))
    }

    /// Derandomized encapsulation for test vectors (C-6.2).
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn encapsulate_derand(
        &self,
        m: &[u8; 32],
        e: &[u8; 32],
    ) -> (KemCiphertext, KemSharedSecret) {
        self.encaps_inner(m, e)
    }

    pub(crate) fn encaps_inner(
        &self,
        m: &[u8; 32],
        e: &[u8; 32],
    ) -> (KemCiphertext, KemSharedSecret) {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("encapsulate", "");
        let mut m_arr = ml_kem::B32::default();
        m_arr.copy_from_slice(m);
        let (ml_ct, mut ml_ss) = self.ek.encapsulate_deterministic(&m_arr);
        m_arr.as_mut_slice().zeroize();
        let eph = p384_scalar(ctx::KEM_ENCAPS_P384, e);
        let trad_ct = encode_point(&eph.public_key());
        let z = p384::ecdh::diffie_hellman(eph.to_nonzero_scalar(), self.point.as_affine());
        let ss = combiner(
            ml_ss.as_ref(),
            z.raw_secret_bytes().as_ref(),
            &trad_ct,
            &self.bytes[1 + MLKEM_EK_LEN..],
        );
        let ml_ss_bytes: &mut [u8] = ml_ss.as_mut();
        ml_ss_bytes.zeroize();
        let mut ct = Box::new([0u8; CIPHERTEXT_LEN]);
        ct[0] = SUITE_1.id();
        ct[1..1 + MLKEM_CT_LEN].copy_from_slice(ml_ct.as_ref());
        ct[1 + MLKEM_CT_LEN..].copy_from_slice(&trad_ct);
        (KemCiphertext(ct), KemSharedSecret::from_zeroizing(ss))
    }

    pub(crate) fn point_bytes(&self) -> &[u8] {
        &self.bytes[1 + MLKEM_EK_LEN..]
    }
}

impl PartialEq for KemPublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.bytes[..] == other.bytes[..]
    }
}
impl Eq for KemPublicKey {}

impl core::fmt::Debug for KemPublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let fp = self.fingerprint();
        write!(f, "KemPublicKey(fp ")?;
        for b in &fp[..8] {
            write!(f, "{b:02x}")?;
        }
        write!(f, "…)")
    }
}

/// A composite KEM ciphertext (1186 bytes, suite byte first).
#[derive(Clone, PartialEq, Eq)]
pub struct KemCiphertext(Box<[u8; CIPHERTEXT_LEN]>);

impl KemCiphertext {
    /// Parses: known suite, exact length, strict ephemeral P-384 point (C-4.2). An invalid
    /// point is [`CryptoError::InvalidCiphertext`] (C-6.3).
    pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError> {
        check_leading("KemCiphertext", b)?;
        let bytes: &[u8; CIPHERTEXT_LEN] = b.try_into().map_err(|_| CryptoError::BadLength {
            what: "KemCiphertext",
            got: b.len(),
        })?;
        parse_point(&bytes[1 + MLKEM_CT_LEN..]).ok_or(CryptoError::InvalidCiphertext)?;
        Ok(KemCiphertext(Box::new(*bytes)))
    }

    /// The 1186-byte encoding.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0[..]
    }
}

impl core::fmt::Debug for KemCiphertext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "KemCiphertext({} bytes)", CIPHERTEXT_LEN)
    }
}

/// A composite KEM key pair derived from its 32-byte seed (C-5.2, C-5.5).
pub struct KemKeyPair {
    seed: KeySeed,
    dk: Box<DecapsulationKey<MlKem768>>,
    ec: SecretKey,
    public: KemPublicKey,
}

impl KemKeyPair {
    /// A key pair from a fresh random seed.
    pub fn generate() -> Result<Self, CryptoError> {
        Ok(Self::from_seed(&KeySeed::generate()?))
    }

    /// C-5.2: `mlkem_seed = KDF_64(s, KEM_KEYGEN_MLKEM, "")`,
    /// `x = p384_scalar(KEM_KEYGEN_P384, s)`.
    pub fn from_seed(seed: &KeySeed) -> Self {
        let s = seed.expose_secret();
        // The ML-KEM seed is derived in place and wiped after use (C-24). `from_seed` takes it
        // by value, so the moved copy is the library's responsibility.
        let mut d_z = ml_kem::Seed::default();
        hash::kdf_xof(s, ctx::KEM_KEYGEN_MLKEM, &[], d_z.as_mut_slice());
        let dk = DecapsulationKey::<MlKem768>::from_seed(d_z);
        d_z.as_mut_slice().zeroize();
        let ec = p384_scalar(ctx::KEM_KEYGEN_P384, s);
        Self::assemble(seed.clone(), dk, ec)
    }

    /// Builds the key pair (and its public key) from the expanded components.
    fn assemble(seed: KeySeed, dk: DecapsulationKey<MlKem768>, ec: SecretKey) -> Self {
        let mut bytes = Box::new([0u8; PUBLIC_KEY_LEN]);
        bytes[0] = SUITE_1.id();
        bytes[1..1 + MLKEM_EK_LEN].copy_from_slice(dk.encapsulation_key().to_bytes().as_ref());
        let point = ec.public_key();
        bytes[1 + MLKEM_EK_LEN..].copy_from_slice(&encode_point(&point));
        let public = KemPublicKey {
            bytes,
            ek: Box::new(dk.encapsulation_key().clone()),
            point,
        };
        KemKeyPair {
            seed,
            dk: Box::new(dk),
            ec,
            public,
        }
    }

    /// The seed, which is the private key (C-5.5).
    pub fn seed(&self) -> &KeySeed {
        &self.seed
    }

    /// The public key.
    pub fn public_key(&self) -> &KemPublicKey {
        &self.public
    }

    /// C-6.3: ML-KEM decaps (implicit rejection), ECDH with the ephemeral point, combiner with
    /// the own P-384 point. Every failure is [`CryptoError::InvalidCiphertext`].
    pub fn decapsulate(&self, ct: &KemCiphertext) -> Result<KemSharedSecret, CryptoError> {
        #[cfg(feature = "playground-meter")]
        crate::meter::count("decapsulate", "");
        let b = ct.as_bytes();
        if b[0] != self.public.bytes[0] {
            return Err(CryptoError::InvalidCiphertext);
        }
        let ml_ct = ml_kem::array::Array::try_from(&b[1..1 + MLKEM_CT_LEN])
            .map_err(|_| CryptoError::InvalidCiphertext)?;
        let trad_ct = &b[1 + MLKEM_CT_LEN..];
        let eph = parse_point(trad_ct).ok_or(CryptoError::InvalidCiphertext)?;
        let mut ml_ss = self.dk.decapsulate(&ml_ct);
        let z = p384::ecdh::diffie_hellman(self.ec.to_nonzero_scalar(), eph.as_affine());
        let ss = combiner(
            ml_ss.as_ref(),
            z.raw_secret_bytes().as_ref(),
            trad_ct,
            self.public.point_bytes(),
        );
        let ml_ss_bytes: &mut [u8] = ml_ss.as_mut();
        ml_ss_bytes.zeroize();
        Ok(KemSharedSecret::from_zeroizing(ss))
    }
}

impl core::fmt::Debug for KemKeyPair {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "KemKeyPair({:?}, <redacted>)", self.public)
    }
}

/// draft-24 §3.4: `SHA3-256(mlkemSS ‖ tradSS ‖ tradCT ‖ tradPK ‖ "MLKEM768-P384")` (C-6.1).
fn combiner(ml_ss: &[u8], trad_ss: &[u8], trad_ct: &[u8], trad_pk: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut h = Sha3_256::new();
    h.update(ml_ss);
    h.update(trad_ss);
    h.update(trad_ct);
    h.update(trad_pk);
    h.update(COMBINER_LABEL);
    let mut out = Zeroizing::new([0u8; 32]);
    let mut digest = sha3::digest::Output::<Sha3_256>::default();
    h.finalize_into(&mut digest);
    out.copy_from_slice(digest.as_slice());
    digest.as_mut_slice().zeroize();
    out
}

impl KemKeyPair {
    /// A key pair from raw draft-24 private components (64-B ML-KEM seed, P-384 scalar), for
    /// the external vector (C-27). The `seed` field is a dummy: these keys have no C-5.2 seed.
    #[cfg(test)]
    pub(crate) fn from_components(mlkem_seed: &[u8; 64], ec_scalar: &[u8; 48]) -> Self {
        let mut d_z = ml_kem::Seed::default();
        d_z.copy_from_slice(mlkem_seed);
        let dk = DecapsulationKey::<MlKem768>::from_seed(d_z);
        let mut fb = p384::FieldBytes::default();
        fb.copy_from_slice(ec_scalar);
        let ec = SecretKey::from_bytes(&fb).expect("valid P-384 scalar");
        Self::assemble(KeySeed::from_bytes([0; 32]), dk, ec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(b: u8) -> KeySeed {
        KeySeed::from_bytes([b; 32])
    }

    fn seed_00_1f() -> KeySeed {
        KeySeed::from_bytes(core::array::from_fn(|i| i as u8))
    }

    /// crypto.md C-27 known answers for KemKeyPair::from_seed(00..1f) (C-5.2, C-4.3).
    #[test]
    fn keygen_known_answer() {
        let kp = KemKeyPair::from_seed(&seed_00_1f());
        let pk = kp.public_key().as_bytes();
        assert_eq!(pk.len(), PUBLIC_KEY_LEN);
        assert_eq!(pk[0], 0x01);
        assert_eq!(hex::encode(&pk[1..9]), "57060b9b47cc02e1");
        assert_eq!(hex::encode(&pk[1185..1194]), "047aa80747dc48beec");
        assert_eq!(
            hex::encode(kp.public_key().fingerprint()),
            "b5cb96b9f4cdfd18064bbf286685abdba84427085fa4e47415de72af20ef1d25"
        );
    }

    /// crypto.md C-4.1 sizes (spec 4.1: ~1281 B public key, ~1185 B ciphertext, plus suite).
    #[test]
    fn sizes() {
        assert_eq!(PUBLIC_KEY_LEN, 1282);
        assert_eq!(CIPHERTEXT_LEN, 1186);
    }

    /// crypto.md C-6.2/C-6.3: encaps/decaps round trip; deterministic with fixed (m, e).
    #[test]
    fn round_trip() {
        let kp = KemKeyPair::from_seed(&seed(7));
        let (ct, ss) = kp.public_key().encapsulate().unwrap();
        assert_eq!(ct.as_bytes().len(), CIPHERTEXT_LEN);
        assert!(kp.decapsulate(&ct).unwrap().ct_eq(&ss));
        let (ct1, ss1) = kp.public_key().encapsulate_derand(&[1; 32], &[2; 32]);
        let (ct2, ss2) = kp.public_key().encapsulate_derand(&[1; 32], &[2; 32]);
        assert_eq!(ct1, ct2);
        assert!(ss1.ct_eq(&ss2));
        let (ct3, ss3) = kp.public_key().encapsulate_derand(&[1; 32], &[3; 32]);
        assert_ne!(ct1, ct3);
        assert!(!ss1.ct_eq(&ss3));
        // re-parse round trip
        let pk2 = KemPublicKey::from_bytes(kp.public_key().as_bytes()).unwrap();
        assert_eq!(&pk2, kp.public_key());
        let ct4 = KemCiphertext::from_bytes(ct1.as_bytes()).unwrap();
        assert!(kp.decapsulate(&ct4).unwrap().ct_eq(&ss1));
    }

    /// crypto.md C-6.3: a tampered ML-KEM part rejects implicitly (different secret, no
    /// error); another key pair gets a different secret.
    #[test]
    fn tampered_ciphertext_gives_other_secret() {
        let kp = KemKeyPair::from_seed(&seed(7));
        let (ct, ss) = kp.public_key().encapsulate_derand(&[1; 32], &[2; 32]);
        let mut b = ct.as_bytes().to_vec();
        b[10] ^= 1;
        let bad = KemCiphertext::from_bytes(&b).unwrap();
        assert!(!kp.decapsulate(&bad).unwrap().ct_eq(&ss));
        let other = KemKeyPair::from_seed(&seed(8));
        assert!(!other.decapsulate(&ct).unwrap().ct_eq(&ss));
    }

    /// crypto.md C-4.2: strict public-key parsing.
    #[test]
    fn public_key_parse_rejects() {
        let kp = KemKeyPair::from_seed(&seed(9));
        let good = kp.public_key().as_bytes().to_vec();
        // wrong suite
        let mut b = good.clone();
        b[0] = 0x02;
        assert_eq!(
            KemPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::UnsupportedSuite(2)
        );
        b[0] = 0x00;
        assert_eq!(
            KemPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::UnsupportedSuite(0)
        );
        // lengths
        assert!(matches!(
            KemPublicKey::from_bytes(&good[..1281]),
            Err(CryptoError::BadLength { got: 1281, .. })
        ));
        let mut long = good.clone();
        long.push(0);
        assert!(matches!(
            KemPublicKey::from_bytes(&long),
            Err(CryptoError::BadLength { got: 1283, .. })
        ));
        assert!(matches!(
            KemPublicKey::from_bytes(&[]),
            Err(CryptoError::BadLength { got: 0, .. })
        ));
        // ML-KEM modulus check (FIPS 203): a coefficient >= q
        let mut b = good.clone();
        b[1] = 0xff;
        b[2] = 0xff;
        assert_eq!(
            KemPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidPublicKey
        );
        // P-384 point off curve / compressed tag
        let mut b = good.clone();
        b[1281] ^= 1;
        assert_eq!(
            KemPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidPublicKey
        );
        let mut b = good.clone();
        b[1185] = 0x02;
        assert_eq!(
            KemPublicKey::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidPublicKey
        );
    }

    /// crypto.md C-4.2 / C-6.3: strict ciphertext parsing.
    #[test]
    fn ciphertext_parse_rejects() {
        let kp = KemKeyPair::from_seed(&seed(9));
        let (ct, _) = kp.public_key().encapsulate_derand(&[4; 32], &[5; 32]);
        let good = ct.as_bytes().to_vec();
        let mut b = good.clone();
        b[0] = 3;
        assert_eq!(
            KemCiphertext::from_bytes(&b).unwrap_err(),
            CryptoError::UnsupportedSuite(3)
        );
        assert!(matches!(
            KemCiphertext::from_bytes(&good[..1185]),
            Err(CryptoError::BadLength { .. })
        ));
        let mut b = good.clone();
        b[1185] ^= 1;
        assert_eq!(
            KemCiphertext::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidCiphertext
        );
        let mut b = good.clone();
        b[1089] = 0x03;
        assert_eq!(
            KemCiphertext::from_bytes(&b).unwrap_err(),
            CryptoError::InvalidCiphertext
        );
    }

    /// crypto.md C-24: Debug never prints secrets.
    #[test]
    fn debug_redacted() {
        let kp = KemKeyPair::from_seed(&seed(1));
        let s = format!("{kp:?}");
        assert!(s.contains("<redacted>"));
        assert!(!s.contains(&hex::encode(kp.seed().expose_secret())));
    }
}
