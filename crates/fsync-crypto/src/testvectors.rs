//! Test vectors (crypto.md C-27).
//!
//! `testvectors/crypto-*.json` are generated here and compared on every run: the checked-in
//! file must exist and equal the regenerated content exactly. Set
//! `FSYNC_REGEN_VECTORS=1` to (re)write them after an intentional change. External
//! vectors under `testvectors/external/` preserve the published bytes and are only read.

use std::path::PathBuf;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::kem::{KemCiphertext, KemKeyPair, KemPublicKey};
use crate::live::{self, LiveHeader};
use crate::master::{self, MasterBlobHeader};
use crate::secret::*;
use crate::session::{self, SessionTranscript};
use crate::sig::{self, SigKeyPair, SigPublicKey, Signature};
use crate::wrap::{self, KemWrapAd};
use crate::{CryptoError, chunk, ctx, device, hash, ids, invite, link, pad, stream};

fn dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testvectors"))
}

fn check_or_write(name: &str, v: Value) {
    let path = dir().join(name);
    let regen = std::env::var_os("FSYNC_REGEN_VECTORS").is_some();
    if regen {
        std::fs::create_dir_all(dir()).expect("create testvectors dir");
        let mut s = serde_json::to_string_pretty(&v).expect("serialize");
        s.push('\n');
        std::fs::write(&path, s).expect("write vectors");
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{name}: vector file missing or unreadable ({e}); \
             run with FSYNC_REGEN_VECTORS=1 and commit it"
        )
    });
    let existing: Value = serde_json::from_str(&text).expect("parse vectors");
    assert!(
        existing == v,
        "{name}: regenerated vectors differ from the checked-in file \
         (set FSYNC_REGEN_VECTORS=1 only for an intentional change)"
    );
}

fn x(b: impl AsRef<[u8]>) -> String {
    hex::encode(b)
}

fn seq32() -> [u8; 32] {
    core::array::from_fn(|i| i as u8)
}

fn err(e: CryptoError) -> String {
    format!("{e:?}")
}

fn unhex(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("hex string")).expect("hex")
}

fn arr<const N: usize>(v: &Value) -> [u8; N] {
    unhex(v).try_into().expect("length")
}

// ---------------------------------------------------------------- external vectors

fn b64(v: &Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(v.as_str().expect("b64 string"))
        .expect("base64")
}

fn read_external(name: &str) -> Value {
    let p = dir().join("external").join(name);
    serde_json::from_str(&std::fs::read_to_string(p).expect("external vector")).expect("json")
}

/// RFC 5915 ECPrivateKey for P-384 without the optional public key:
/// `30 3e 02 01 01 04 30 <48-byte scalar> a0 07 06 05 2b81040022`.
fn ec_private_scalar(der: &[u8]) -> [u8; 48] {
    assert_eq!(der.len(), 64);
    assert_eq!(&der[..7], &[0x30, 0x3e, 0x02, 0x01, 0x01, 0x04, 0x30]);
    assert_eq!(&der[55..], &hex::decode("a00706052b81040022").unwrap()[..]);
    der[7..55].try_into().unwrap()
}

/// crypto.md C-27 / C-1.2: RFC 10073 Appendix E `id-MLDSA65-ECDSA-P384-SHA512`: verify `s`
/// and `sWithContext` with plain RFC verification, regenerate pk from sk, and check how the
/// C-7.5 strict profile treats them (spec 4.1 composite signature; S-1 draft pinning).
#[test]
fn external_rfc10073() {
    let v = read_external("rfc10073-mldsa65-ecdsa-p384-sha512.json");
    assert_eq!(v["tcId"], "id-MLDSA65-ECDSA-P384-SHA512");
    let pk = b64(&v["pk"]);
    let sk = b64(&v["sk"]);
    let m = b64(&v["m"]);
    let rctx = b64(&v["ctx"]);
    let s = b64(&v["s"]);
    let swc = b64(&v["sWithContext"]);
    assert_eq!(m, b"The quick brown fox jumps over the lazy dog.");
    assert_eq!(pk.len(), 2049);
    assert!(sig::verify_rfc10073(&pk, &m, &[], &s));
    assert!(sig::verify_rfc10073(&pk, &m, &rctx, &swc));
    assert!(!sig::verify_rfc10073(&pk, &m, &rctx, &s));
    assert!(!sig::verify_rfc10073(
        &pk,
        b"The quick brown fox jumps over the lazy dog!",
        &[],
        &s
    ));
    // pk regenerated from sk = ML-DSA seed (32) ‖ ECPrivateKey (64).
    let seed: [u8; 32] = sk[..32].try_into().unwrap();
    let regen = sig::rfc10073_pk_from_sk(&seed, &ec_private_scalar(&sk[32..]));
    assert_eq!(regen, pk);
    // Through the suite-1 API: with the protocol context "" the message is exactly m and the
    // RFC context is empty, so a low-S `s` verifies under the strict profile.
    let ours = SigPublicKey::from_bytes(&[&[1u8][..], &pk].concat()).unwrap();
    let wrapped = |raw: &[u8]| [&[1u8][..], raw].concat();
    let strict = Signature::from_bytes(&wrapped(&s)).expect("RFC `s` is low-S canonical DER");
    ours.verify("", &[&m], &strict).unwrap();
    // crypto.md C-7.5: the RFC's own sWithContext is high-S and is rejected by the profile.
    assert_eq!(
        Signature::from_bytes(&wrapped(&swc)).unwrap_err(),
        CryptoError::MalformedSignature
    );
}

/// Binary test inputs ek, dk, c and k in this fixture are hex-encoded.
/// crypto.md C-27 / C-1.2: draft-24 `id-MLKEM768-ECDH-P384-SHA3-256`: dk = 64-B seed ‖
/// ECPrivateKey, regenerate ek, decaps `c` gives `k` (spec 4.1 hybrid KEM).
#[test]
fn external_composite_kem_draft24() {
    let v = read_external("draft-ietf-lamps-pq-composite-kem-24-mlkem768-ecdh-p384-sha3-256.json");
    assert_eq!(v["tcId"], "id-MLKEM768-ECDH-P384-SHA3-256");
    let ek = hex::decode(v["ek"].as_str().unwrap()).unwrap();
    let dk = hex::decode(v["dk"].as_str().unwrap()).unwrap();
    let c = hex::decode(v["c"].as_str().unwrap()).unwrap();
    let k = hex::decode(v["k"].as_str().unwrap()).unwrap();
    assert_eq!(
        (ek.len(), dk.len(), c.len(), k.len()),
        (1281, 128, 1185, 32)
    );
    let seed: [u8; 64] = dk[..64].try_into().unwrap();
    // The production key pair and decapsulation path (C-6.3) must reproduce the draft's k.
    let kp = KemKeyPair::from_components(&seed, &ec_private_scalar(&dk[64..]));
    assert_eq!(kp.public_key().as_bytes(), [&[1u8][..], &ek].concat());
    let ct = KemCiphertext::from_bytes(&[&[1u8][..], &c].concat()).unwrap();
    let ss = kp.decapsulate(&ct).unwrap();
    assert_eq!(ss.expose_secret().to_vec(), k);
    // The suite-1 public key parses (C-4.1: suite byte + draft bytes).
    KemPublicKey::from_bytes(&[&[1u8][..], &ek].concat()).unwrap();
    // Tampered ciphertext gives a different secret (implicit rejection).
    let mut bad = [&[1u8][..], &c].concat();
    bad[1] ^= 1;
    let ss2 = kp
        .decapsulate(&KemCiphertext::from_bytes(&bad).unwrap())
        .unwrap();
    assert_ne!(ss2.expose_secret().to_vec(), k);
    // Production encapsulation to the draft's public key round-trips through decapsulation.
    let pk = KemPublicKey::from_bytes(&[&[1u8][..], &ek].concat()).unwrap();
    let (ct2, ss3) = pk.encapsulate_derand(&[7; 32], &[8; 32]);
    assert!(kp.decapsulate(&ct2).unwrap().ct_eq(&ss3));
}

// ---------------------------------------------------------------- generated vectors

/// crypto.md C-27 `crypto-blake3-ctx.json`: one H/MAC/KDF/XOF sample per C-3 row.
#[test]
fn vectors_blake3_ctx() {
    let key = seq32();
    let rows: Vec<Value> = ctx::ALL
        .iter()
        .map(|c| {
            let mut xof = [0u8; 72];
            hash::kdf_xof(&key, c, &[b"info"], &mut xof);
            json!({
                "ctx": c,
                "hash": x(hash::hash(c, &[b"abc"])),
                "mac": x(hash::mac(&key, c, &[b"abc"])),
                "kdf": x(*hash::kdf(&key, c, &[b"info"])),
                "kdf_xof_72": x(xof),
            })
        })
        .collect();
    let v = json!({
        "description": "crypto.md C-2: H(ctx, m) = BLAKE3(ctx || m); MAC(K, ctx, m) = keyed_hash(K, ctx || m); KDF(K, ctx, info) = derive_key(ctx, K || info); KDF_72 = first 72 XOF bytes",
        "key": x(key),
        "message": x(b"abc"),
        "info": x(b"info"),
        "rows": rows,
    });
    // Self-check on the file: kdf is the 32-byte prefix of kdf_xof_72.
    for r in v["rows"].as_array().unwrap() {
        assert_eq!(unhex(&r["kdf"]), unhex(&r["kdf_xof_72"])[..32]);
    }
    check_or_write("crypto-blake3-ctx.json", v);
}

fn keygen_row(seed: [u8; 32]) -> Value {
    let s = KeySeed::from_bytes(seed);
    let kem = KemKeyPair::from_seed(&s);
    let sg = SigKeyPair::from_seed(&s);
    json!({
        "seed": x(seed),
        "kem_public": x(kem.public_key().as_bytes()),
        "kem_fingerprint": x(kem.public_key().fingerprint()),
        "sig_public": x(sg.public_key().as_bytes()),
        "sig_fingerprint": x(sg.public_key().fingerprint()),
    })
}

/// crypto.md C-27 `crypto-keygen.json`: seeds → KEM and signature public keys (C-5.2,
/// C-5.3), fingerprints (C-4.3), DeviceKeys::device_id (encoding.md E-4), master public
/// keys (C-18.3).
#[test]
fn vectors_keygen() {
    let seeds = [seq32(), [0u8; 32], [0xff; 32], [0x42; 32]];
    let keys: Vec<Value> = seeds.iter().map(|s| keygen_row(*s)).collect();
    let dk = device::DeviceKeys::from_seeds(
        &KeySeed::from_bytes(seq32()),
        &KeySeed::from_bytes([0x42; 32]),
    );
    let mk = MasterKey::from_bytes(seq32());
    let v = json!({
        "description": "crypto.md C-5: KemKeyPair/SigKeyPair::from_seed; fingerprints C-4.3; device_id = H(DEVICE_ID, u32le(len(dsig)) || dsig || dkem)[0..16]; master keys C-18.3",
        "keys": keys,
        "device": {
            "kem_seed": x(seq32()),
            "sig_seed": x([0x42; 32]),
            "device_id": x(dk.device_id()),
        },
        "master": {
            "master_key": x(mk.expose_secret()),
            "master_sig_seed": x(mk.signing_seed().expose_secret()),
            "master_kem_seed": x(mk.kem_seed().expose_secret()),
            "master_public": x(mk.signing_key_pair().public_key().as_bytes()),
            "master_kem_public": x(mk.kem_key_pair().public_key().as_bytes()),
        },
    });
    // Known answers of C-27 appear in the file.
    let k0 = &v["keys"][0];
    assert!(
        k0["kem_public"]
            .as_str()
            .unwrap()
            .starts_with("0157060b9b47cc02e1")
    );
    assert_eq!(
        k0["kem_fingerprint"],
        "b5cb96b9f4cdfd18064bbf286685abdba84427085fa4e47415de72af20ef1d25"
    );
    assert!(
        k0["sig_public"]
            .as_str()
            .unwrap()
            .starts_with("011cc0c11eb0dbb603")
    );
    assert_eq!(
        device::device_id_of(
            &unhex(&v["keys"][3]["sig_public"]),
            &unhex(&v["keys"][0]["kem_public"])
        ),
        arr::<16>(&v["device"]["device_id"])
    );
    check_or_write("crypto-keygen.json", v);
}

/// crypto.md C-27 `crypto-kem.json`: encapsulate_derand → ct, ss; decaps (C-6).
#[test]
fn vectors_kem() {
    let cases: Vec<Value> = [
        (seq32(), [1u8; 32], [2u8; 32]),
        ([0x42; 32], [0xaa; 32], [0x55; 32]),
    ]
    .iter()
    .map(|(seed, m, e)| {
        let kp = KemKeyPair::from_seed(&KeySeed::from_bytes(*seed));
        let (ct, ss) = kp.public_key().encapsulate_derand(m, e);
        assert!(kp.decapsulate(&ct).unwrap().ct_eq(&ss));
        let mut bad = ct.as_bytes().to_vec();
        bad[1] ^= 1;
        let rej = kp
            .decapsulate(&KemCiphertext::from_bytes(&bad).unwrap())
            .unwrap();
        json!({
            "recipient_seed": x(seed),
            "recipient_public": x(kp.public_key().as_bytes()),
            "m": x(m),
            "e": x(e),
            "ciphertext": x(ct.as_bytes()),
            "shared_secret": x(ss.expose_secret()),
            "tampered_ciphertext_byte1_xor1_shared_secret": x(rej.expose_secret()),
        })
    })
    .collect();
    let v = json!({
        "description": "crypto.md C-6: composite ML-KEM-768 + ECDH P-384 (draft-24 combiner); eph scalar = p384_scalar(KEM_ENCAPS_P384, e)",
        "cases": cases,
    });
    for c in v["cases"].as_array().unwrap() {
        let kp = KemKeyPair::from_seed(&KeySeed::from_bytes(arr(&c["recipient_seed"])));
        let ct = KemCiphertext::from_bytes(&unhex(&c["ciphertext"])).unwrap();
        assert_eq!(
            kp.decapsulate(&ct).unwrap().expose_secret()[..],
            unhex(&c["shared_secret"])[..]
        );
    }
    check_or_write("crypto-kem.json", v);
}

/// crypto.md C-27 `crypto-sig.json`: deterministic signatures and negatives (C-7, C-7.5).
#[test]
fn vectors_sig() {
    let kp = SigKeyPair::from_seed(&KeySeed::from_bytes(seq32()));
    let cases: Vec<Value> = [
        (ctx::BATCH_SIG, &b"batch body"[..]),
        (ctx::CHAIN_SIG, b""),
        (ctx::SESSION_SIG, &[0xab; 300][..]),
    ]
    .iter()
    .map(|(c, body)| {
        let s = kp.sign_deterministic(c, &[body]);
        json!({ "ctx": c, "body": x(body), "signature": x(s.as_bytes()) })
    })
    .collect();
    let good = kp.sign_deterministic(ctx::BATCH_SIG, &[b"batch body"]);
    let mut trailing = good.as_bytes().to_vec();
    trailing.push(0);
    let mut wrong_suite = good.as_bytes().to_vec();
    wrong_suite[0] = 2;
    let neg = |name: &str, bytes: Vec<u8>| {
        let e = Signature::from_bytes(&bytes).map(|_| ()).unwrap_err();
        json!({ "name": name, "signature": x(&bytes), "error": err(e) })
    };
    let negatives = vec![
        neg("high_s", sig::tests::high_s(&good)),
        neg("non_canonical_der", sig::tests::non_canonical_der(&good)),
        neg("trailing_byte", trailing),
        neg("wrong_suite", wrong_suite),
    ];
    let v = json!({
        "description": "crypto.md C-7: composite ML-DSA-65 + ECDSA P-384 (RFC 10073), M = ctx || body, RFC ctx empty, ML-DSA rnd = 0^32; negatives fail Signature::from_bytes (C-7.5)",
        "seed": x(seq32()),
        "public_key": x(kp.public_key().as_bytes()),
        "cases": cases,
        "negatives": negatives,
    });
    let pk = SigPublicKey::from_bytes(&unhex(&v["public_key"])).unwrap();
    for (c, ctxs) in v["cases"].as_array().unwrap().iter().zip([
        ctx::BATCH_SIG,
        ctx::CHAIN_SIG,
        ctx::SESSION_SIG,
    ]) {
        let s = Signature::from_bytes(&unhex(&c["signature"])).unwrap();
        pk.verify(ctxs, &[&unhex(&c["body"])], &s).unwrap();
    }
    check_or_write("crypto-sig.json", v);
}

/// crypto.md C-27 `crypto-wrap.json`: every KEM and symmetric wrap purpose (C-12).
#[test]
fn vectors_wrap() {
    let kp = KemKeyPair::from_seed(&KeySeed::from_bytes(seq32()));
    let secret = [0x5a; 32];
    let kem: Vec<Value> = wrap::tests::all_kem_ads()
        .iter()
        .map(|ad| {
            let w = wrap::kem_wrap_derand(kp.public_key(), &secret, ad, &[1; 32], &[2; 32]);
            assert_eq!(*wrap::kem_unwrap(&kp, &w, ad).unwrap(), secret);
            json!({
                "purpose": ad.purpose(),
                "variant": format!("{ad:?}"),
                "ad": x(ad.to_bytes(kp.public_key())),
                "wrap": x(&w),
            })
        })
        .collect();
    let key = AeadKey::from_bytes([0x33; 32]);
    let sym: Vec<Value> = wrap::tests::all_sym_ads()
        .iter()
        .map(|ad| {
            let w = wrap::sym_wrap_with_nonce(&key, &secret, ad, &[0x24; 24]);
            assert_eq!(*wrap::sym_unwrap(&key, &w, ad).unwrap(), secret);
            json!({
                "purpose": ad.purpose(),
                "variant": format!("{ad:?}"),
                "ad": x(ad.to_bytes()),
                "wrap": x(w),
            })
        })
        .collect();
    let v = json!({
        "description": "crypto.md C-12: kem_wrap_derand(recipient, secret, ad, m, e) and sym_wrap_with_nonce(key, secret, ad, nonce)",
        "recipient_seed": x(seq32()),
        "secret": x(secret),
        "kem_m": x([1u8; 32]),
        "kem_e": x([2u8; 32]),
        "kem": kem,
        "sym_key": x(key.expose_secret()),
        "sym_nonce": x([0x24u8; 24]),
        "sym": sym,
    });
    check_or_write("crypto-wrap.json", v);
}

/// crypto.md C-27 `crypto-stream.json`: lengths 1, 65535, 65536, 65537, 131072, 4325376;
/// truncation and reorder negatives (C-9; spec 5.2).
#[test]
fn vectors_stream() {
    let key = AeadKey::from_bytes([0x11; 32]);
    let prefix = [0x22u8; 19];
    let ad = chunk::header();
    let cases: Vec<Value> = [1usize, 65535, 65536, 65537, 131072, 4325376]
        .iter()
        .map(|&len| {
            let pt = stream::tests::pattern(len);
            let ct = stream::seal(&key, &prefix, &ad, &pt);
            assert_eq!(stream::open(&key, &prefix, &ad, &ct).unwrap(), pt);
            let n = stream::segment_count(len as u64);
            let mut c = json!({
                "plaintext_len": len,
                "segments": n,
                "ciphertext_len": ct.len(),
                "ciphertext_blake3": x(hash::plain_hash(&ct)),
                "ciphertext_head_64": x(&ct[..64.min(ct.len())]),
                "ciphertext_tail_64": x(&ct[ct.len().saturating_sub(64)..]),
            });
            if len == 1 {
                c["ciphertext"] = json!(x(&ct));
            }
            if n >= 2 {
                let seg = stream::SEALED_SEGMENT_LEN;
                let trunc = &ct[..(n as usize - 1) * seg];
                let s1_end = (2 * seg).min(ct.len());
                let reorder = [&ct[seg..s1_end], &ct[..seg], &ct[s1_end..]].concat();
                c["truncated_to_whole_segments"] =
                    json!(err(stream::open(&key, &prefix, &ad, trunc).unwrap_err()));
                c["first_two_segments_swapped"] =
                    json!(err(stream::open(&key, &prefix, &ad, &reorder).unwrap_err()));
            }
            c
        })
        .collect();
    let v = json!({
        "description": "crypto.md C-9: STREAM over XChaCha20-Poly1305, 64 KiB segments, nonce = prefix || u32_be(i) || last; plaintext byte i = i mod 251; ad = chunk header 0101",
        "key": x(key.expose_secret()),
        "prefix": x(prefix),
        "ad": x(ad),
        "cases": cases,
    });
    check_or_write("crypto-stream.json", v);
}

/// crypto.md C-27 `crypto-padme.json` (C-10, spec 5.2).
#[test]
fn vectors_padme() {
    let inputs: Vec<u64> = vec![
        0,
        1,
        2,
        3,
        4,
        5,
        7,
        8,
        9,
        16,
        17,
        100,
        1000,
        4100,
        65540,
        262148,
        1048580,
        4194308,
        4194304 + 4,
        1 << 32,
        (1 << 40) + 1,
    ];
    let rows: Vec<Value> = inputs
        .iter()
        .map(|&l| json!({ "len": l, "padme": pad::padme(l) }))
        .collect();
    check_or_write(
        "crypto-padme.json",
        json!({ "description": "crypto.md C-10 Padme(L)", "cases": rows }),
    );
}

/// crypto.md C-27 `crypto-master.json` (C-18): round trips, typos, O/I/L mapping, bad pad
/// bits, bad checksum, blob wrapped to master_kem_public.
#[test]
fn vectors_master() {
    let keys: Vec<Value> = [seq32(), [0u8; 32], [0xff; 32]]
        .iter()
        .map(|m| {
            let mk = MasterKey::from_bytes(*m);
            let s = mk.to_display_string();
            assert!(MasterKey::parse(&s).unwrap().ct_eq(&mk));
            json!({ "master_key": x(m), "checksum": x(&mk.payload()[32..]), "display": s.as_str() })
        })
        .collect();
    let disp = MasterKey::from_bytes(seq32())
        .to_display_string()
        .to_string();
    let parse_case = |name: &str, input: String| {
        let out = match MasterKey::parse(&input) {
            Ok(k) => json!({ "ok": x(k.expose_secret()) }),
            Err(e) => json!({ "error": err(e) }),
        };
        json!({ "name": name, "input": input, "result": out })
    };
    let parse = vec![
        parse_case("lower_case", disp.to_ascii_lowercase()),
        parse_case("no_dashes_spaces", disp.replace('-', " ")),
        parse_case("bare_payload", disp[6..].replace('-', "")),
        parse_case(
            "O_I_L_mapping",
            disp.replace("1W81", "IW8L").replace("0M30", "OM3O"),
        ),
        parse_case("typo_checksum", disp.replacen("40R4", "40R5", 1)),
        parse_case("transposition", disp.replacen("40R4", "04R4", 1)),
        parse_case("letter_U", disp.replacen("40R4", "40RU", 1)),
        parse_case("bad_pad_bits", format!("{}A", &disp[..79])),
        parse_case("too_short", disp[..79].to_string()),
        parse_case("wrong_prefix", disp.replacen("FSMK1", "FSMK2", 1)),
        parse_case(
            "spec_example",
            "FSMK1-7K2M-9QXD-4TJB-W3HN-8RPC-5VYE-6GZA-2FMS-0DKT-XB4Q-J7WH-N9R3-C5PV-E8Y6-G2ZA"
                .into(),
        ),
    ];
    let mk = MasterKey::from_bytes(seq32());
    let h = MasterBlobHeader {
        account_id: [0x66; 32],
        key_id: [0x77; 32],
        generation: 3,
    };
    let primary = KeySeed::from_bytes([0x99; 32]);
    let blob = master::seal_blob_derand(
        mk.kem_key_pair().public_key(),
        &h,
        &primary,
        &[1; 32],
        &[2; 32],
    );
    let (h2, s2) = master::open_blob(&mk, &blob).unwrap();
    assert_eq!(h2, h);
    assert!(s2.ct_eq(&primary));
    let v = json!({
        "description": "crypto.md C-18: FSMK1 format and parse; master blob = 01 01 account_id key_id u32_be(generation) kem_wrap(master_kem_public, primary_seed, AccountKeyToMaster)",
        "keys": keys,
        "parse": parse,
        "blob": {
            "master_key": x(seq32()),
            "master_kem_public": x(mk.kem_key_pair().public_key().as_bytes()),
            "account_id": x([0x66u8; 32]),
            "key_id": x([0x77u8; 32]),
            "generation": 3,
            "primary_seed": x(primary.expose_secret()),
            "kem_m": x([1u8; 32]),
            "kem_e": x([2u8; 32]),
            "blob": x(&blob),
        },
    });
    assert_eq!(
        v["keys"][0]["display"],
        "FSMK1-000G-40R4-0M30-E209-185G-R38E-1W81-24GK-2GAH-C5RR-34D1-P70X-3RFW-8CXN-1T60"
    );
    check_or_write("crypto-master.json", v);
}

/// crypto.md C-27 `crypto-session.json` (C-17): signature body, key, request and connect MACs.
#[test]
fn vectors_session() {
    let dkem = KemKeyPair::from_seed(&KeySeed::from_bytes(seq32()));
    let dsig = SigKeyPair::from_seed(&KeySeed::from_bytes([0x42; 32]));
    let (ct, ss) = dkem.public_key().encapsulate_derand(&[3; 32], &[4; 32]);
    let t = SessionTranscript {
        api: "https://sync.example.org/api",
        account_id: [0x66; 32],
        device_id: [0x77; 16],
        kem_ciphertext: &ct,
        client_nonce: [0xc1; 32],
        server_nonce: [0x5e; 32],
    };
    let body = t.body().unwrap();
    let sig = dsig.sign_deterministic(ctx::SESSION_SIG, &[&body]);
    session::verify_session(dsig.public_key(), &t, &sig).unwrap();
    let k = session::session_key(
        &ss,
        &t.account_id,
        &t.device_id,
        &t.client_nonce,
        &t.server_nonce,
    );
    let bh = session::body_hash(b"{\"x\":1}");
    let rm = k.request_mac("PUT", "/api/v1/spaces/abc/log?since=5", &bh, 1_765_000_000);
    let rm_empty = k.request_mac("GET", "/api/v1/me", &session::body_hash(b""), 1_765_000_001);
    let cm = k.connect_mac(&t.client_nonce, &t.server_nonce);
    let v = json!({
        "description": "crypto.md C-17: session transcript, signature (rnd = 0^32), K_sess, request MAC, PROVE MAC",
        "dkem_seed": x(seq32()),
        "dsig_seed": x([0x42u8; 32]),
        "kem_m": x([3u8; 32]),
        "kem_e": x([4u8; 32]),
        "api": t.api,
        "account_id": x(t.account_id),
        "device_id": x(t.device_id),
        "client_nonce": x(t.client_nonce),
        "server_nonce": x(t.server_nonce),
        "kem_ciphertext": x(ct.as_bytes()),
        "shared_secret": x(ss.expose_secret()),
        "signature_body": x(&body),
        "signature": x(sig.as_bytes()),
        "session_key": x(k.expose_secret()),
        "request": {
            "method": "PUT", "target": "/api/v1/spaces/abc/log?since=5", "body": x(b"{\"x\":1}"),
            "body_hash": x(bh), "timestamp": 1_765_000_000u64,
            "mac": x(rm),
            "header": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rm),
        },
        "request_empty_body": {
            "method": "GET", "target": "/api/v1/me", "timestamp": 1_765_000_001u64, "mac": x(rm_empty),
        },
        "connect_mac": x(cm),
    });
    check_or_write("crypto-session.json", v);
}

/// crypto.md C-27 `crypto-live.json` (C-16).
#[test]
fn vectors_live() {
    let sek = SpaceEpochKey::from_bytes(seq32());
    let root = sek.live_root();
    let h = LiveHeader {
        space_id: [0xa5; 16],
        epoch: 3,
        device_id: [0x77; 16],
        counter: 42,
    };
    let padded = {
        let mut p = b"\xa1\x61\x74\x01".to_vec();
        p.resize(240, 0);
        p
    };
    let ct = live::seal_with_nonce(&root, &h, &padded, &[0xcc; 24]);
    let head = [0x11; 32];
    let mac = live::mac(&root, &h, 1000, &head, &ct);
    assert_eq!(live::open(&root, &h, &ct).unwrap(), padded);
    let v = json!({
        "description": "crypto.md C-16: live ct = nonce || Seal(K_live_enc, nonce, LIVE_AD || hdr, padded); mac = MAC(K_live_mac(dev), LIVE_MAC, hdr || u64_be(seq) || head || ct)",
        "sek": x(seq32()),
        "k_live": x(root.expose_secret()),
        "k_live_enc": x(*hash::kdf(root.expose_secret(), ctx::LIVE_ENC_KEY, &[])),
        "k_live_mac": x(*hash::kdf(root.expose_secret(), ctx::LIVE_MAC_KEY, &[&h.device_id])),
        "space_id": x(h.space_id), "epoch": h.epoch, "device_id": x(h.device_id), "counter": h.counter,
        "header": x(h.to_bytes()),
        "nonce": x([0xccu8; 24]),
        "padded": x(&padded),
        "ct": x(&ct),
        "seq": 1000, "head": x(head),
        "mac": x(mac),
    });
    check_or_write("crypto-live.json", v);
}

/// crypto.md C-27 `crypto-link.json` (C-19).
#[test]
fn vectors_link() {
    let l = LinkSecret::from_bytes(seq32());
    let kem = l.kem_key_pair();
    let bearer = l.bearer();
    let v = json!({
        "description": "crypto.md C-19: link KEM/sig keys from KDF(L, LINK_*_SEED, \"\"), bearer = KDF(L, LINK_BEARER, \"\"), bearer_hash = H(LINK_BEARER_HASH, bearer), link_id = H(LINK_ID, kem_public)",
        "link_secret": x(l.expose_secret()),
        "link_secret_b64url": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(l.expose_secret()),
        "kem_seed": x(kem.seed().expose_secret()),
        "kem_public": x(kem.public_key().as_bytes()),
        "sig_public": x(l.sig_key_pair().public_key().as_bytes()),
        "bearer": x(bearer.expose_secret()),
        "bearer_header": format!("FSync-Link {}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bearer.expose_secret())),
        "bearer_hash": x(link::bearer_hash(bearer.expose_secret())),
        "link_id": x(hash::hash(ctx::LINK_ID, &[kem.public_key().as_bytes()])),
    });
    check_or_write("crypto-link.json", v);
}

/// crypto.md C-27 `crypto-invite.json` (C-20).
#[test]
fn vectors_invite() {
    let i = InviteSecret::from_bytes(seq32());
    let k = i.mac_key();
    let mac_input = b"\xa3\x61\x61\x01\x61\x62\x02\x61\x63\x03";
    let mac = invite::acceptance_mac(&k, mac_input);
    let admin = KemKeyPair::from_seed(&KeySeed::from_bytes([0x42; 32]));
    let ad = KemWrapAd::InviteMacKeyToAdmin {
        space_id: [0xa5; 16],
        invite_id: [0x1d; 16],
        member: [0x66; 32],
        key_id: [0x77; 32],
        key_gen: 1,
    };
    let w = wrap::kem_wrap_derand(
        admin.public_key(),
        k.expose_secret(),
        &ad,
        &[5; 32],
        &[6; 32],
    );
    assert_eq!(
        *wrap::kem_unwrap(&admin, &w, &ad).unwrap(),
        *k.expose_secret()
    );
    let v = json!({
        "description": "crypto.md C-20: K_inv = KDF(I, INVITE_MAC_KEY, \"\"); mac = MAC(K_inv, INVITE_ACCEPT_MAC, mac_input); K_inv wrapped with InviteMacKeyToAdmin",
        "invite_secret": x(i.expose_secret()),
        "invite_secret_b64url": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(i.expose_secret()),
        "k_inv": x(k.expose_secret()),
        "mac_input": x(mac_input),
        "mac": x(mac),
        "admin_seed": x([0x42u8; 32]),
        "wrap_ad": x(ad.to_bytes(admin.public_key())),
        "kem_m": x([5u8; 32]),
        "kem_e": x([6u8; 32]),
        "wrap": x(&w),
    });
    check_or_write("crypto-invite.json", v);
}

/// crypto.md C-27 `crypto-safety.json` (C-22).
#[test]
fn vectors_safety() {
    let pairs = [
        ([1u8; 32], [2u8; 32]),
        (seq32(), [0xff; 32]),
        ([0u8; 32], [0u8; 32]),
    ];
    let rows: Vec<Value> = pairs
        .iter()
        .map(|(a, b)| {
            let s = ids::safety_number(a, b);
            assert_eq!(s, ids::safety_number(b, a));
            json!({ "a": x(a), "b": x(b), "safety_number": s })
        })
        .collect();
    check_or_write(
        "crypto-safety.json",
        json!({ "description": "crypto.md C-22 safety numbers", "cases": rows }),
    );
}

/// Space key schedule vectors (C-13, C-14): SEK, STK, DK and FK derivations, shared with
/// chunker.md C-17 and prolly-tree.md (cross-crate agreement, C-27).
#[test]
fn vectors_space() {
    let sek = SpaceEpochKey::from_bytes(seq32());
    let stk = SpaceTagKey::from_bytes([0x42; 32]);
    let dk = DedupKey::from_bytes([0x99; 32]);
    let fk = FileKey::from_bytes([0x5f; 32]);
    let node = [0x0d; 16];
    let h = dk.chunk_mac(b"chunk data");
    let (rk, rp) = chunk::manifest_root_key(&fk);
    let (sk, sp) = chunk::manifest_sub_key(&fk, b"sub manifest body");
    let v = json!({
        "description": "crypto.md C-13 / C-14 key schedule",
        "sek": x(sek.expose_secret()),
        "stk": x(stk.expose_secret()),
        "dk": x(dk.expose_secret()),
        "fk": x(fk.expose_secret()),
        "node_id": x(node),
        "op_key": x(sek.op_key().expose_secret()),
        "file_key_wrap_key": x(sek.file_key_wrap_key(&node).expose_secret()),
        "live_root": x(sek.live_root().expose_secret()),
        "view_key_docs_v1": x(sek.view_key("docs", 1).expose_secret()),
        "meta_key": x(sek.meta_key().expose_secret()),
        "history_key": x(sek.history_key().expose_secret()),
        "checkpoint_key": x(sek.checkpoint_key().expose_secret()),
        "node_tag": x(stk.node_tag(&node)),
        "view_name_tag_docs_v1": x(stk.view_name_tag("docs", 1)),
        "tree_state_key": x(stk.tree_state_key().expose_secret()),
        "tree_boundary_key": x(stk.tree_boundary_key().expose_secret()),
        "tree_locality": x(stk.tree_locality()),
        "chunk_data": x(b"chunk data"),
        "chunk_mac": x(h),
        "chunk_key": x(dk.chunk_key(&h).expose_secret()),
        "chunk_nonce_prefix": x(chunk::nonce_prefix(&h)),
        "chunker_hash_key_a": x(*dk.chunker_hash_key_a()),
        "chunker_hash_key_b": x(*dk.chunker_hash_key_b()),
        "chunker_aes_key": x(*dk.chunker_aes_key()),
        "manifest_root_key": x(rk.expose_secret()),
        "manifest_root_prefix": x(rp),
        "manifest_sub_body": x(b"sub manifest body"),
        "manifest_sub_key": x(sk.expose_secret()),
        "manifest_sub_prefix": x(sp),
    });
    check_or_write("crypto-space.json", v);
}
