//! Invitations: the `Acceptance` structure and invite links (encoding.md E-11).

use fsync_crypto::secret::InviteSecret;
use fsync_crypto::sig::{SigKeyPair, SigPublicKey, Signature};
use fsync_crypto::{CryptoError, ctx};
use zeroize::Zeroizing;

use crate::chain::suite_byte_ok;
use crate::codec::{Bytes, Decode, Decoder, Encode, Encoder, MapDecoder, Result, ensure};
use crate::ids::{AccountId, DeviceId, InviteId, KeyId, SpaceId};
use crate::json::{b64_decode, b64_encode};

/// An invitee's acceptance (E-11.2, API `POST /v1/invites/{id}/accept`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acceptance {
    /// `MAC(K_inv, INVITE_ACCEPT_MAC, mac_input())`; present iff the invite has a secret.
    pub mac: Option<[u8; 32]>,
    /// Composite signature over `ctx || cbor(acceptance \ {sig})`.
    pub sig: Bytes,
    /// Suite.
    pub suite: u8,
    /// Space.
    pub space_id: SpaceId,
    /// A device that holds `account_key_id`.
    pub device_id: DeviceId,
    /// Invitation.
    pub invite_id: InviteId,
    /// Accepting account.
    pub account_id: AccountId,
    /// Account key the space should be wrapped to.
    pub account_key_id: KeyId,
}

impl Acceptance {
    /// Signing context (`fsync invite acceptance v1`).
    pub const SIG_CTX: &'static str = ctx::ACCEPTANCE_SIG;

    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "mac",
        "sig",
        "suite",
        "space_id",
        "device_id",
        "invite_id",
        "account_id",
        "account_key_id",
    ];

    fn encode_fields(&self, e: &mut Encoder, with_mac: bool, with_sig: bool) {
        let mac = if with_mac { self.mac.as_ref() } else { None };
        e.map(6 + usize::from(mac.is_some()) + usize::from(with_sig));
        if let Some(m) = mac {
            e.text("mac");
            e.bytes(m);
        }
        if with_sig {
            e.text("sig");
            self.sig.encode(e);
        }
        e.text("suite");
        e.u64(u64::from(self.suite));
        e.text("space_id");
        self.space_id.encode(e);
        e.text("device_id");
        self.device_id.encode(e);
        e.text("invite_id");
        self.invite_id.encode(e);
        e.text("account_id");
        self.account_id.encode(e);
        e.text("account_key_id");
        self.account_key_id.encode(e);
    }

    /// `cbor(acceptance \ {sig})` (`mac` included when present).
    pub fn signed_body(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_fields(&mut e, true, false);
        e.into_vec()
    }

    /// `cbor(acceptance \ {mac, sig})`, the input of `invite::acceptance_mac`.
    pub fn mac_input(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_fields(&mut e, false, false);
        e.into_vec()
    }

    /// Signs (after `mac` is set).
    pub fn sign(&mut self, key: &SigKeyPair) -> core::result::Result<(), CryptoError> {
        let sig = key.sign(Self::SIG_CTX, &[&self.signed_body()])?;
        self.sig = Bytes(sig.as_bytes().to_vec());
        Ok(())
    }

    /// Deterministic signature for test vectors only.
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn sign_deterministic(&mut self, key: &SigKeyPair) {
        let sig = key.sign_deterministic(Self::SIG_CTX, &[&self.signed_body()]);
        self.sig = Bytes(sig.as_bytes().to_vec());
    }

    /// Verifies `sig` with the device's public key (server.md P-10).
    pub fn verify(&self, pk: &SigPublicKey) -> core::result::Result<(), CryptoError> {
        let sig = Signature::from_bytes(&self.sig)?;
        pk.verify(Self::SIG_CTX, &[&self.signed_body()], &sig)
    }

    /// `ctx || signed_body` for vectors only; never pass it to crypto (E-3.2).
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn signing_input(&self) -> Vec<u8> {
        [Self::SIG_CTX.as_bytes(), &self.signed_body()].concat()
    }
}

impl Encode for Acceptance {
    fn encode(&self, e: &mut Encoder) {
        self.encode_fields(e, true, true);
    }
}

impl Decode for Acceptance {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let mac = m.opt("mac")?;
        let sig: Bytes = m.req("sig")?;
        let suite: u8 = m.req("suite")?;
        let space_id = m.req("space_id")?;
        let device_id = m.req("device_id")?;
        let invite_id = m.req("invite_id")?;
        let account_id = m.req("account_id")?;
        let account_key_id = m.req("account_key_id")?;
        m.finish()?;
        ensure(suite_byte_ok(&sig, suite), "suite byte mismatch (E-2.8)")?;
        Ok(Acceptance {
            mac,
            sig,
            suite,
            space_id,
            device_id,
            invite_id,
            account_id,
            account_key_id,
        })
    }
}

/// `https://<instance>/invite/<invite_id as Hex>`, plus `#<B64(I)>` when self-delivered
/// (E-11.1).
pub fn invite_url(instance: &str, id: &InviteId, secret: Option<&InviteSecret>) -> String {
    let mut s = format!("https://{instance}/invite/{}", id.to_hex());
    if let Some(i) = secret {
        s.push('#');
        s.push_str(&b64_encode(i.expose_secret()));
    }
    s
}

/// A parsed invite link. The secret is held in crypto's zeroizing [`InviteSecret`]
/// (redacted `Debug`, constant-time `ct_eq`, no `PartialEq`).
#[derive(Clone, Debug)]
pub struct InviteLink {
    /// Instance host (and port).
    pub instance: String,
    /// Invitation.
    pub invite_id: InviteId,
    /// The invite secret `I` from the fragment, if self-delivered.
    pub secret: Option<InviteSecret>,
}

/// Parses a link produced by [`invite_url`]. Strict: `https://`, path `/invite/<32 hex>`,
/// optional fragment of exactly 32 bytes in B64.
pub fn parse_invite_url(url: &str) -> Option<InviteLink> {
    let rest = url.strip_prefix("https://")?;
    let (main, frag) = match rest.split_once('#') {
        Some((m, f)) => (m, Some(f)),
        None => (rest, None),
    };
    let (instance, id) = main.split_once("/invite/")?;
    if instance.is_empty() || instance.contains('/') {
        return None;
    }
    let invite_id = InviteId::from_hex(id)?;
    let secret = match frag {
        None => None,
        Some(f) => {
            let raw = Zeroizing::new(b64_decode(f)?);
            Some(InviteSecret::from_slice(&raw).ok()?)
        }
    };
    Some(InviteLink {
        instance: instance.to_string(),
        invite_id,
        secret,
    })
}

/// The email as stored in an invite: trimmed of ASCII whitespace (E-11.1).
pub fn normalize_email(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_ascii_whitespace())
}

/// The server's comparison of an invited address with a verified email: ASCII
/// case-insensitive after trimming (E-11.1).
pub fn emails_match(invited: &str, verified: &str) -> bool {
    normalize_email(invited).eq_ignore_ascii_case(normalize_email(verified))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{from_slice, keys_canonical};
    use fsync_crypto::secret::{InviteSecret, KeySeed};

    fn acc() -> Acceptance {
        Acceptance {
            mac: None,
            sig: Bytes(vec![1]),
            suite: 1,
            space_id: SpaceId([0xa5; 16]),
            device_id: DeviceId([0x77; 16]),
            invite_id: InviteId([0x5e; 16]),
            account_id: AccountId([0x66; 32]),
            account_key_id: KeyId([0x44; 32]),
        }
    }

    /// encoding E-11.2: canonical key order; `mac` optional; round trip.
    #[test]
    fn acceptance_encoding() {
        assert!(keys_canonical(Acceptance::KEYS));
        let a = acc();
        assert_eq!(from_slice::<Acceptance>(&a.to_cbor()).unwrap(), a);
        let mut b = acc();
        b.mac = Some([9; 32]);
        let bytes = b.to_cbor();
        assert_eq!(&bytes[..5], &[0xa8, 0x63, b'm', b'a', b'c']);
        assert_eq!(from_slice::<Acceptance>(&bytes).unwrap(), b);
        // mac_input excludes mac and sig; signed_body excludes only sig
        assert_eq!(b.mac_input(), a.mac_input());
        assert_ne!(b.signed_body(), a.signed_body());
        assert_eq!(b.mac_input()[0], 0xa6);
        assert_eq!(b.signed_body()[0], 0xa7);
    }

    /// encoding E-2.8: suite equality on the signature.
    #[test]
    fn acceptance_suite_rule() {
        let mut a = acc();
        a.sig = Bytes(vec![2]);
        assert!(from_slice::<Acceptance>(&a.to_cbor()).is_err());
    }

    /// encoding E-11.2 / crypto.md C-20: MAC over mac_input, signature covers the MAC;
    /// tampering any field breaks verification.
    #[test]
    fn acceptance_sign_verify_mac() {
        let k = SigKeyPair::from_seed(&KeySeed::from_bytes([3; 32]));
        let i = InviteSecret::from_bytes([4; 32]);
        let mut a = acc();
        a.mac = Some(fsync_crypto::invite::acceptance_mac(
            &i.mac_key(),
            &a.mac_input(),
        ));
        a.sign(&k).unwrap();
        a.verify(k.public_key()).unwrap();
        let mac = a.mac.unwrap();
        fsync_crypto::invite::verify_acceptance_mac(&i.mac_key(), &a.mac_input(), &mac).unwrap();
        let mut t = a.clone();
        t.account_key_id = KeyId([0x45; 32]);
        assert!(t.verify(k.public_key()).is_err());
        assert!(
            fsync_crypto::invite::verify_acceptance_mac(&i.mac_key(), &t.mac_input(), &mac)
                .is_err()
        );
        let mut t = a.clone();
        t.mac = Some([0; 32]);
        assert!(t.verify(k.public_key()).is_err(), "sig covers mac");
        let rt: Acceptance = from_slice(&a.to_cbor()).unwrap();
        rt.verify(k.public_key()).unwrap();
    }

    /// encoding E-11.1: invite links.
    #[test]
    fn links() {
        let id = InviteId([0x5e; 16]);
        let u = invite_url("sync.example.org", &id, None);
        assert_eq!(
            u,
            format!("https://sync.example.org/invite/{}", "5e".repeat(16))
        );
        let l = parse_invite_url(&u).unwrap();
        assert_eq!(
            (l.instance.as_str(), l.invite_id, l.secret.is_none()),
            ("sync.example.org", id, true)
        );
        let i = InviteSecret::from_bytes([7; 32]);
        let u = invite_url("sync.example.org", &id, Some(&i));
        let l = parse_invite_url(&u).unwrap();
        assert!(l.secret.as_ref().unwrap().ct_eq(&i));
        // Debug never prints the secret
        let dbg = format!("{l:?}");
        assert!(dbg.contains("redacted"), "{dbg}");
        assert!(!dbg.contains("BwcH"), "{dbg}");
        assert!(parse_invite_url("http://x/invite/00").is_none());
        assert!(parse_invite_url(&format!("https://x/invite/{}", "5E".repeat(16))).is_none());
        assert!(parse_invite_url(&format!("https://x/invite/{}#AAAA", "5e".repeat(16))).is_none());
    }

    /// encoding E-11.1: email trimming and ASCII case-insensitive comparison.
    #[test]
    fn emails() {
        assert_eq!(normalize_email("  a@b.org\t"), "a@b.org");
        assert!(emails_match(" Alice@Example.org ", "alice@example.org"));
        assert!(!emails_match("alice@example.org", "alicе@example.org"));
    }
}
