//! Live messages (encoding.md E-12; spec 6.6). Cryptography is crypto.md C-16, called only
//! through `fsync_crypto::live`.

use fsync_crypto::CryptoError;
use fsync_crypto::live::{self as clive, LiveHeader};
use fsync_crypto::secret::LiveRoot;

use crate::codec::{
    Bytes, Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Result, ensure,
};
use crate::ids::{DeviceId, Head, NodeTag, SpaceId};
use crate::macros::cbor_map;
use crate::op::{OpKind, padding_for};

/// A live message (E-12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Live {
    /// `nonce || AEAD` under `K_live_enc` of `epoch`.
    pub ct: Bytes,
    /// MAC under `K_live_mac(device_id)`.
    pub mac: [u8; 32],
    /// Sender's verified log position.
    pub seq: u64,
    /// Head at `seq`.
    pub head: Head,
    /// Epoch whose `K_live` is used (E-17 issue 6).
    pub epoch: u32,
    /// Per `(space_id, device_id)`, starts at 1.
    pub counter: u64,
    /// Space.
    pub space_id: SpaceId,
    /// Sending device.
    pub device_id: DeviceId,
}

fn validate_live(l: &Live) -> Result<()> {
    ensure(l.counter >= 1, "live counter starts at 1")?;
    ensure(l.ct.len() >= 24 + 16, "live ct shorter than nonce and tag")
}

cbor_map!(Live {
    ct: "ct",
    mac: "mac",
    seq: "seq",
    head: "head",
    epoch: "epoch",
    counter: "counter",
    space_id: "space_id",
    device_id: "device_id",
} validate = validate_live);

impl Live {
    /// The crypto.md C-16 header of this message.
    pub fn header(&self) -> LiveHeader {
        LiveHeader {
            space_id: self.space_id.0,
            epoch: self.epoch,
            device_id: self.device_id.0,
            counter: self.counter,
        }
    }
}

/// One provisional op (E-12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveOp {
    /// Kind.
    pub kind: OpKind,
    /// `cbor(PayloadHeader) || cbor(PayloadBody)`, unpadded.
    pub payload: Bytes,
    /// Node tag.
    pub node_tag: NodeTag,
}

cbor_map!(LiveOp {
    kind: "kind",
    payload: "payload",
    node_tag: "node_tag",
});

/// Provisional ops (E-12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveOps {
    /// At least one op.
    pub ops: Vec<LiveOp>,
    /// `device_seq` of the durable batch that will carry these ops.
    pub until_device_seq: u64,
}

/// The plaintext of a live message (E-12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LivePlain {
    /// `type: "ops"`.
    Ops(LiveOps),
    /// `type: "presence"`: application-defined bytes.
    Presence {
        /// The bytes.
        data: Bytes,
    },
}

impl Encode for LivePlain {
    fn encode(&self, e: &mut Encoder) {
        match self {
            LivePlain::Ops(o) => {
                e.map(3);
                e.text("ops");
                o.ops.encode(e);
                e.text("type");
                e.text("ops");
                e.text("until_device_seq");
                e.u64(o.until_device_seq);
            }
            LivePlain::Presence { data } => {
                e.map(2);
                e.text("data");
                data.encode(e);
                e.text("type");
                e.text("presence");
            }
        }
    }
}

impl Decode for LivePlain {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let ops: Option<Vec<LiveOp>> = m.opt("ops")?;
        let data: Option<Bytes> = m.opt("data")?;
        let t: String = m.req("type")?;
        let until: Option<u64> = m.opt("until_device_seq")?;
        m.finish()?;
        match (t.as_str(), ops, data, until) {
            ("ops", Some(ops), None, Some(until_device_seq)) => {
                ensure(!ops.is_empty(), "live ops must be non-empty")?;
                Ok(LivePlain::Ops(LiveOps {
                    ops,
                    until_device_seq,
                }))
            }
            ("presence", None, Some(data), None) => Ok(LivePlain::Presence { data }),
            _ => Err(DecodeError::Invalid(
                "live plaintext does not match its type",
            )),
        }
    }
}

/// `cbor(LivePlain) || 0x00 * p`, minimal `p` so that `len(ct) - 24` is a multiple of 256
/// (E-12.1, the E-9.4 rule).
pub fn pad_live(p: &LivePlain) -> Vec<u8> {
    let mut v = p.to_cbor();
    let pad = padding_for(v.len());
    v.resize(v.len() + pad, 0);
    v
}

/// Decodes exactly one `LivePlain` and requires the rest to be `0x00`.
pub fn unpad_live(pt: &[u8]) -> Result<LivePlain> {
    let mut d = Decoder::new(pt);
    let p: LivePlain = d.decode()?;
    ensure(
        pt[d.position()..].iter().all(|&b| b == 0),
        "non-zero padding",
    )?;
    Ok(p)
}

/// Why a received live message is dropped (E-12.1; never applied).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LiveError {
    /// MAC, AEAD or length failure.
    #[error("crypto: {0}")]
    Crypto(CryptoError),
    /// Padding or plaintext decoding failure.
    #[error("plaintext: {0}")]
    Plain(DecodeError),
}

/// Builds a live message: pads, seals and MACs with `root = K_live` of `epoch`.
#[allow(clippy::too_many_arguments)]
pub fn seal_live(
    root: &LiveRoot,
    space_id: SpaceId,
    epoch: u32,
    device_id: DeviceId,
    counter: u64,
    seq: u64,
    head: Head,
    plain: &LivePlain,
) -> core::result::Result<Live, CryptoError> {
    let mut l = Live {
        ct: Bytes::default(),
        mac: [0; 32],
        seq,
        head,
        epoch,
        counter,
        space_id,
        device_id,
    };
    let h = l.header();
    l.ct = Bytes(clive::seal(root, &h, &pad_live(plain))?);
    l.mac = clive::mac(root, &h, seq, &head.0, &l.ct);
    Ok(l)
}

/// Opens a received live message: MAC first (constant time), then AEAD, then padding
/// (E-12.1). The replay rule (`counter` above the last seen) is the caller's
/// (`fsync_crypto::live::ReplayGuard`), after this succeeds.
pub fn open_live(root: &LiveRoot, l: &Live) -> core::result::Result<LivePlain, LiveError> {
    let h = l.header();
    clive::verify_mac(root, &h, l.seq, &l.head.0, &l.ct, &l.mac).map_err(LiveError::Crypto)?;
    let pt = clive::open(root, &h, &l.ct).map_err(LiveError::Crypto)?;
    unpad_live(&pt).map_err(LiveError::Plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{from_slice, keys_canonical};
    use fsync_crypto::secret::SpaceEpochKey;

    fn plain() -> LivePlain {
        LivePlain::Ops(LiveOps {
            ops: vec![LiveOp {
                kind: OpKind::Doc,
                payload: Bytes(vec![1, 2, 3]),
                node_tag: NodeTag([8; 32]),
            }],
            until_device_seq: 7,
        })
    }

    /// encoding E-12: canonical key order and round trips.
    #[test]
    fn encoding() {
        assert!(keys_canonical(Live::KEYS));
        assert!(keys_canonical(LiveOp::KEYS));
        assert!(keys_canonical(&["ops", "type", "until_device_seq"]));
        assert!(keys_canonical(&["data", "type"]));
        let p = plain();
        assert_eq!(from_slice::<LivePlain>(&p.to_cbor()).unwrap(), p);
        let q = LivePlain::Presence {
            data: Bytes(vec![5]),
        };
        assert_eq!(from_slice::<LivePlain>(&q.to_cbor()).unwrap(), q);
        // presence with until_device_seq is invalid
        let mut e = Encoder::new();
        e.map(3);
        e.text("data");
        e.bytes(&[1]);
        e.text("type");
        e.text("presence");
        e.text("until_device_seq");
        e.u64(1);
        assert!(from_slice::<LivePlain>(&e.into_vec()).is_err());
    }

    /// encoding E-12.1: seal/open; MAC before decrypt; tampering and padding rules.
    #[test]
    fn seal_open() {
        let root = SpaceEpochKey::from_bytes([1; 32]).live_root();
        let l = seal_live(
            &root,
            SpaceId([2; 16]),
            3,
            DeviceId([4; 16]),
            1,
            10,
            Head([5; 32]),
            &plain(),
        )
        .unwrap();
        assert_eq!((l.ct.len() - 24) % 256, 0);
        let rt: Live = from_slice(&l.to_cbor()).unwrap();
        assert_eq!(open_live(&root, &rt).unwrap(), plain());
        let mut t = l.clone();
        t.seq = 11;
        assert!(matches!(
            open_live(&root, &t),
            Err(LiveError::Crypto(CryptoError::BadMac))
        ));
        let mut t = l.clone();
        t.epoch = 4;
        assert!(open_live(&root, &t).is_err());
        let other = SpaceEpochKey::from_bytes([9; 32]).live_root();
        assert!(open_live(&other, &l).is_err());
        // counter 0 is invalid on the wire
        let mut t = l.clone();
        t.counter = 0;
        assert!(from_slice::<Live>(&t.to_cbor()).is_err());
    }

    /// encoding E-12.1: readers require zero padding but not minimal padding.
    #[test]
    fn padding() {
        let p = plain();
        let padded = pad_live(&p);
        assert_eq!((padded.len() + 16) % 256, 0);
        assert_eq!(unpad_live(&padded).unwrap(), p);
        let mut longer = padded.clone();
        longer.extend_from_slice(&[0; 256]);
        assert_eq!(unpad_live(&longer).unwrap(), p);
        let mut bad = padded;
        let last = bad.len() - 1;
        bad[last] = 1;
        assert!(unpad_live(&bad).is_err());
    }
}
