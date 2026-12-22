//! Master key: FSMK1 format, derivations and the master blob (crypto.md C-18; spec 4.6).
//!
//! Symbol encoding and decoding are branch-free on secret symbols (C-24); only the final
//! validity result is branched on.

use subtle::{ConditionallySelectable, ConstantTimeEq, ConstantTimeGreater};
use zeroize::Zeroizing;

use crate::kem::{KemKeyPair, KemPublicKey};
use crate::secret::{KeySeed, MasterKey};
use crate::sig::SigKeyPair;
use crate::suite::{SUITE_1, Suite};
use crate::wrap::{KEM_WRAP_LEN, KemWrapAd, kem_unwrap};
use crate::{CryptoError, ctx, hash};

/// Display prefix.
pub const PREFIX: &str = "FSMK1";
/// Payload symbols (300 bits).
pub const SYMBOLS: usize = 60;
/// Length of the display string: `FSMK1-` + 15 groups of 4 joined by `-`.
pub const DISPLAY_LEN: usize = 80;
/// Payload bytes: `M (32) ‖ checksum (5)`.
pub const PAYLOAD_LEN: usize = 37;

/// `c = H(MASTER_CHECKSUM, M)[0..5]` (C-18.1).
fn checksum(m: &[u8; 32]) -> [u8; 5] {
    let h = hash::hash(ctx::MASTER_CHECKSUM, &[m]);
    let mut c = [0u8; 5];
    c.copy_from_slice(&h[..5]);
    c
}

/// `1` if `a > b` (as u8 values), branch-free.
fn gt(a: u8, b: u8) -> u8 {
    a.ct_gt(&b).unwrap_u8()
}

/// Crockford value 0..=31 to its upper-case symbol, branch-free (C-18.1 alphabet
/// `0123456789ABCDEFGHJKMNPQRSTVWXYZ`).
fn encode_symbol(v: u8) -> u8 {
    // '0' + v, +7 to jump to 'A', +1 for each skipped I, L, O, U.
    b'0' + v + 7 * gt(v, 9) + gt(v, 17) + gt(v, 19) + gt(v, 21) + gt(v, 26)
}

/// Upper-case ASCII symbol to `(value, valid)`, branch-free. Maps `O`→0 and `I`, `L`→1
/// (C-18.2 step 3); `U` and anything else are invalid.
fn decode_symbol(c: u8) -> (u8, u8) {
    let in_range = |lo: u8, hi: u8| -> u8 { (gt(c, lo.wrapping_sub(1)) & (1 - gt(c, hi))) & 1 };
    let mut val = 0u8;
    let mut ok = 0u8;
    // (lo, hi, value of lo)
    let ranges: [(u8, u8, u8); 6] = [
        (b'0', b'9', 0),
        (b'A', b'H', 10),
        (b'J', b'K', 18),
        (b'M', b'N', 20),
        (b'P', b'T', 22),
        (b'V', b'Z', 27),
    ];
    for (lo, hi, base) in ranges {
        let m = in_range(lo, hi);
        val.conditional_assign(&(c.wrapping_sub(lo).wrapping_add(base)), m.into());
        ok |= m;
    }
    let is_o = c.ct_eq(&b'O');
    let is_i = c.ct_eq(&b'I') | c.ct_eq(&b'L');
    val.conditional_assign(&0, is_o);
    val.conditional_assign(&1, is_i);
    ok |= (is_o | is_i).unwrap_u8();
    (val, ok)
}

impl MasterKey {
    /// The 37-byte payload `M ‖ checksum` (QR and printable forms).
    pub fn payload(&self) -> Zeroizing<[u8; PAYLOAD_LEN]> {
        let m = self.expose_secret();
        let mut p = Zeroizing::new([0u8; PAYLOAD_LEN]);
        p[..32].copy_from_slice(m);
        p[32..].copy_from_slice(&checksum(m));
        p
    }

    /// The FSMK1 display string (C-18.1), 80 characters.
    pub fn to_display_string(&self) -> Zeroizing<String> {
        let p = self.payload();
        // 296 bits + 4 zero bits = 60 symbols, MSB first.
        let mut syms = Zeroizing::new([0u8; SYMBOLS]);
        for (i, s) in syms.iter_mut().enumerate() {
            let bit = i * 5;
            let byte = bit / 8;
            let hi = u16::from(p[byte]) << 8;
            let lo = if byte + 1 < PAYLOAD_LEN {
                u16::from(p[byte + 1])
            } else {
                0
            };
            let w = hi | lo;
            let shift = 16 - 5 - (bit % 8);
            *s = encode_symbol(((w >> shift) & 0x1f) as u8);
        }
        let mut out = Zeroizing::new(String::with_capacity(DISPLAY_LEN));
        out.push_str(PREFIX);
        for g in syms.chunks(4) {
            out.push('-');
            for &c in g {
                out.push(char::from(c));
            }
        }
        out
    }

    /// Parses FSMK1 (C-18.2): strips ASCII whitespace and `-`, upper-cases, accepts 65
    /// characters starting with `FSMK1` or a bare 60-symbol payload, maps `O/I/L`, rejects
    /// `U`, requires zero pad bits ([`CryptoError::BadMasterKeyFormat`]) and the checksum
    /// (constant time, [`CryptoError::BadMasterKeyChecksum`]).
    pub fn parse(s: &str) -> Result<MasterKey, CryptoError> {
        let mut buf: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::with_capacity(s.len()));
        for &b in s.as_bytes() {
            if b.is_ascii_whitespace() || b == b'-' {
                continue;
            }
            // Branch-free ASCII upper-casing.
            let lower = gt(b, b'a' - 1) & (1 - gt(b, b'z'));
            buf.push(b - 32 * lower);
        }
        let payload: &[u8] = match buf.len() {
            65 if buf.starts_with(PREFIX.as_bytes()) => &buf[5..],
            60 => &buf[..],
            _ => return Err(CryptoError::BadMasterKeyFormat),
        };
        let mut vals = Zeroizing::new([0u8; SYMBOLS]);
        let mut ok = 1u8;
        for (v, &c) in vals.iter_mut().zip(payload) {
            let (val, valid) = decode_symbol(c);
            *v = val;
            ok &= valid;
        }
        // 300 bits -> 37 bytes + 4 pad bits.
        let mut bytes = Zeroizing::new([0u8; 38]);
        for (i, &v) in vals.iter().enumerate() {
            let bit = i * 5;
            let byte = bit / 8;
            let shift = 16 - 5 - (bit % 8);
            let w = u16::from(v) << shift;
            bytes[byte] |= (w >> 8) as u8;
            bytes[byte + 1] |= (w & 0xff) as u8;
        }
        // The 4 pad bits are the high nibble of byte 37.
        let pad_zero = bytes[37].ct_eq(&0).unwrap_u8();
        if ok & pad_zero != 1 {
            return Err(CryptoError::BadMasterKeyFormat);
        }
        let mut m = Zeroizing::new([0u8; 32]);
        m.copy_from_slice(&bytes[..32]);
        let c = checksum(&m);
        if !bool::from(c.ct_eq(&bytes[32..37])) {
            return Err(CryptoError::BadMasterKeyChecksum);
        }
        Ok(MasterKey::from_zeroizing(m))
    }

    /// `master_sig_seed = KDF(M, MASTER_SIG_SEED, "")` (C-18.3).
    pub fn signing_seed(&self) -> KeySeed {
        KeySeed::from_zeroizing(hash::kdf(self.expose_secret(), ctx::MASTER_SIG_SEED, &[]))
    }

    /// `master_kem_seed = KDF(M, MASTER_KEM_SEED, "")` (C-18.3).
    pub fn kem_seed(&self) -> KeySeed {
        KeySeed::from_zeroizing(hash::kdf(self.expose_secret(), ctx::MASTER_KEM_SEED, &[]))
    }

    /// The master signing key pair (`master_public`, C-18.3).
    pub fn signing_key_pair(&self) -> SigKeyPair {
        SigKeyPair::from_seed(&self.signing_seed())
    }

    /// The master KEM key pair (`master_kem_public`, C-18.3).
    pub fn kem_key_pair(&self) -> KemKeyPair {
        KemKeyPair::from_seed(&self.kem_seed())
    }
}

/// Clear-text header of the master blob (C-18.4), authenticated through the wrap AD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MasterBlobHeader {
    /// Account.
    pub account_id: [u8; 32],
    /// Stable account key ID of the primary key.
    pub key_id: [u8; 32],
    /// Generation of the wrapped primary key.
    pub generation: u32,
}

impl MasterBlobHeader {
    fn ad(&self) -> KemWrapAd {
        KemWrapAd::AccountKeyToMaster {
            account_id: self.account_id,
            key_id: self.key_id,
            generation: self.generation,
        }
    }
}

/// Master blob format byte.
pub const MASTER_BLOB_FORMAT: u8 = 0x01;
/// `1 + 1 + 32 + 32 + 4 + 1234` (C-18.4).
pub const MASTER_BLOB_LEN: usize = 70 + KEM_WRAP_LEN;

fn blob_header_bytes(h: &MasterBlobHeader) -> [u8; 70] {
    let mut b = [0u8; 70];
    b[0] = MASTER_BLOB_FORMAT;
    b[1] = SUITE_1.id();
    b[2..34].copy_from_slice(&h.account_id);
    b[34..66].copy_from_slice(&h.key_id);
    b[66..70].copy_from_slice(&h.generation.to_be_bytes());
    b
}

/// Seals the master blob: header ‖ `kem_wrap(master_kem_public, primary_seed,
/// AccountKeyToMaster{..})` (C-18.4). Needs only the public key: any primary holder re-wraps.
pub fn seal_blob(
    master_kem_public: &KemPublicKey,
    h: &MasterBlobHeader,
    primary_seed: &KeySeed,
) -> Result<Vec<u8>, CryptoError> {
    let w = crate::wrap::kem_wrap(master_kem_public, primary_seed.expose_secret(), &h.ad())?;
    Ok([&blob_header_bytes(h)[..], &w].concat())
}

/// Derandomized [`seal_blob`] for test vectors.
#[cfg(any(test, feature = "test-vectors"))]
pub fn seal_blob_derand(
    master_kem_public: &KemPublicKey,
    h: &MasterBlobHeader,
    primary_seed: &KeySeed,
    m: &[u8; 32],
    e: &[u8; 32],
) -> Vec<u8> {
    let w = crate::wrap::kem_wrap_derand(
        master_kem_public,
        primary_seed.expose_secret(),
        &h.ad(),
        m,
        e,
    );
    [&blob_header_bytes(h)[..], &w].concat()
}

/// Parses the clear header without opening (recovery UI). Checks length, format and suite.
pub fn blob_header(blob: &[u8]) -> Result<MasterBlobHeader, CryptoError> {
    if blob.len() != MASTER_BLOB_LEN {
        return Err(CryptoError::BadLength {
            what: "master blob",
            got: blob.len(),
        });
    }
    if blob[0] != MASTER_BLOB_FORMAT {
        return Err(CryptoError::InvalidCiphertext);
    }
    Suite::from_id(blob[1])?;
    if blob[70] != blob[1] {
        return Err(CryptoError::InvalidCiphertext);
    }
    let mut account_id = [0u8; 32];
    account_id.copy_from_slice(&blob[2..34]);
    let mut key_id = [0u8; 32];
    key_id.copy_from_slice(&blob[34..66]);
    let mut g = [0u8; 4];
    g.copy_from_slice(&blob[66..70]);
    Ok(MasterBlobHeader {
        account_id,
        key_id,
        generation: u32::from_be_bytes(g),
    })
}

/// Opens the blob with the AD built from its header (C-18.4). A header that does not match
/// the AD fails as [`CryptoError::DecryptFailed`]. The caller then performs the C-18.4 chain
/// checks (account, master public keys, key ID, generation, derived public key).
pub fn open_blob(mk: &MasterKey, blob: &[u8]) -> Result<(MasterBlobHeader, KeySeed), CryptoError> {
    let h = blob_header(blob)?;
    let kp = mk.kem_key_pair();
    let seed = kem_unwrap(&kp, &blob[70..], &h.ad())?;
    Ok((h, KeySeed::from_zeroizing(seed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m_seq() -> MasterKey {
        MasterKey::from_bytes(core::array::from_fn(|i| i as u8))
    }

    const KAT_SEQ: &str =
        "FSMK1-000G-40R4-0M30-E209-185G-R38E-1W81-24GK-2GAH-C5RR-34D1-P70X-3RFW-8CXN-1T60";
    const KAT_ZERO: &str =
        "FSMK1-0000-0000-0000-0000-0000-0000-0000-0000-0000-0000-0000-0000-0003-JFP9-QYM0";

    /// crypto.md C-18.1 known answers (spec 4.6 format).
    #[test]
    fn display_known_answers() {
        assert_eq!(hex::encode(checksum(m_seq().expose_secret())), "c433b50e8c");
        assert_eq!(m_seq().to_display_string().as_str(), KAT_SEQ);
        assert_eq!(
            MasterKey::from_bytes([0; 32]).to_display_string().as_str(),
            KAT_ZERO
        );
        assert_eq!(KAT_SEQ.len(), DISPLAY_LEN);
    }

    /// crypto.md C-18.1: alphabet, branch-free symbol mapping is exact for every value.
    #[test]
    fn alphabet() {
        const ALPH: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        for v in 0..32u8 {
            assert_eq!(encode_symbol(v), ALPH[v as usize]);
            assert_eq!(decode_symbol(ALPH[v as usize]), (v, 1));
        }
        for c in 0..=255u8 {
            let (val, ok) = decode_symbol(c);
            match c {
                b'O' => assert_eq!((val, ok), (0, 1)),
                b'I' | b'L' => assert_eq!((val, ok), (1, 1)),
                _ if ALPH.contains(&c) => assert_eq!(ok, 1),
                _ => assert_eq!(ok, 0, "{c}"),
            }
        }
    }

    /// crypto.md C-18.2: round trips and accepted variants.
    #[test]
    fn parse_variants() {
        let k = MasterKey::parse(KAT_SEQ).unwrap();
        assert!(k.ct_eq(&m_seq()));
        // lower case, whitespace, no dashes, bare payload
        let lower = KAT_SEQ.to_ascii_lowercase();
        assert!(MasterKey::parse(&lower).unwrap().ct_eq(&m_seq()));
        let spaced = KAT_SEQ.replace('-', " ");
        assert!(
            MasterKey::parse(&format!("  {spaced}\n"))
                .unwrap()
                .ct_eq(&m_seq())
        );
        let bare: String = KAT_SEQ[6..].chars().filter(|c| *c != '-').collect();
        assert_eq!(bare.len(), 60);
        assert!(MasterKey::parse(&bare).unwrap().ct_eq(&m_seq()));
        // O/I/L mapping: KAT_ZERO has many 0s; replace with O, and a 1 with I / L.
        // payload zeros written as the letter O (the prefix has no '0')
        let o = KAT_ZERO.replace('0', "O");
        assert!(
            MasterKey::parse(&o)
                .unwrap()
                .ct_eq(&MasterKey::from_bytes([0; 32]))
        );
        let with_i = KAT_SEQ.replace("1W81", "IW8L");
        assert!(MasterKey::parse(&with_i).unwrap().ct_eq(&m_seq()));
        // random round trips
        for _ in 0..20 {
            let k = MasterKey::generate().unwrap();
            let s = k.to_display_string();
            assert!(MasterKey::parse(&s).unwrap().ct_eq(&k));
        }
    }

    /// crypto.md C-18.2 negatives: typos (checksum), U, bad symbols, bad pad bits, lengths,
    /// wrong prefix.
    #[test]
    fn parse_rejects() {
        // single-symbol typo -> checksum
        let typo = KAT_SEQ.replacen("40R4", "40R5", 1);
        assert_eq!(
            MasterKey::parse(&typo).unwrap_err(),
            CryptoError::BadMasterKeyChecksum
        );
        // U is excluded
        let u = KAT_SEQ.replacen("40R4", "40RU", 1);
        assert_eq!(
            MasterKey::parse(&u).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        let star = KAT_SEQ.replacen("40R4", "40R*", 1);
        assert_eq!(
            MasterKey::parse(&star).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        // pad bits: last symbol '0' -> 'A' sets pad bits (S-13, the spec's example)
        let pad = format!("{}{}", &KAT_SEQ[..79], "A");
        assert_eq!(
            MasterKey::parse(&pad).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        let spec_example =
            "FSMK1-7K2M-9QXD-4TJB-W3HN-8RPC-5VYE-6GZA-2FMS-0DKT-XB4Q-J7WH-N9R3-C5PV-E8Y6-G2ZA";
        assert_eq!(
            MasterKey::parse(spec_example).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        // lengths
        assert_eq!(
            MasterKey::parse("").unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        assert_eq!(
            MasterKey::parse(&KAT_SEQ[..79]).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        assert_eq!(
            MasterKey::parse(&format!("{KAT_SEQ}0")).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        // wrong prefix
        let p2 = KAT_SEQ.replacen("FSMK1", "FSMK2", 1);
        assert_eq!(
            MasterKey::parse(&p2).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
        // non-ASCII
        let na = KAT_SEQ.replacen("40R4", "40Ré", 1);
        assert_eq!(
            MasterKey::parse(&na).unwrap_err(),
            CryptoError::BadMasterKeyFormat
        );
    }

    /// crypto.md C-18.3: derivations.
    #[test]
    fn derivations() {
        let m = m_seq();
        assert!(m.signing_seed().ct_eq(&KeySeed::from_zeroizing(hash::kdf(
            m.expose_secret(),
            ctx::MASTER_SIG_SEED,
            &[]
        ))));
        assert!(!m.signing_seed().ct_eq(&m.kem_seed()));
        assert_eq!(
            m.kem_key_pair().public_key(),
            KemKeyPair::from_seed(&m.kem_seed()).public_key()
        );
    }

    /// crypto.md C-18.4 (spec 4.6): blob layout, open, header tampering fails, wrong master
    /// key fails, length/format/suite checks.
    #[test]
    fn blob() {
        let mk = m_seq();
        let mpub = mk.kem_key_pair().public_key().clone();
        let h = MasterBlobHeader {
            account_id: [1; 32],
            key_id: [2; 32],
            generation: 7,
        };
        let seed = KeySeed::from_bytes([3; 32]);
        let b = seal_blob(&mpub, &h, &seed).unwrap();
        assert_eq!(b.len(), MASTER_BLOB_LEN);
        assert_eq!(MASTER_BLOB_LEN, 1304);
        assert_eq!(&b[..2], &[1, 1]);
        assert_eq!(&b[2..34], &[1; 32]);
        assert_eq!(&b[66..70], &7u32.to_be_bytes());
        let (h2, s2) = open_blob(&mk, &b).unwrap();
        assert_eq!(h2, h);
        assert!(s2.ct_eq(&seed));
        // header tampering
        for i in [2usize, 40, 69] {
            let mut t = b.clone();
            t[i] ^= 1;
            assert_eq!(open_blob(&mk, &t).unwrap_err(), CryptoError::DecryptFailed);
        }
        let mut t = b.clone();
        t[0] = 2;
        assert_eq!(
            open_blob(&mk, &t).unwrap_err(),
            CryptoError::InvalidCiphertext
        );
        let mut t = b.clone();
        t[1] = 2;
        assert_eq!(
            open_blob(&mk, &t).unwrap_err(),
            CryptoError::UnsupportedSuite(2)
        );
        assert!(matches!(
            open_blob(&mk, &b[..1303]),
            Err(CryptoError::BadLength { .. })
        ));
        let other = MasterKey::from_bytes([9; 32]);
        assert_eq!(
            open_blob(&other, &b).unwrap_err(),
            CryptoError::DecryptFailed
        );
        assert_eq!(blob_header(&b).unwrap(), h);
    }
}
