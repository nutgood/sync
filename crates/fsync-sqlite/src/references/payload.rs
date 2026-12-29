//! Versioned, deterministic, typed fields. The remote end cannot supply
//! local SQL, identifiers or row keys. Null and empty fields stay distinct.
use super::*;
use fsync_proto::{
    Bytes, Decode, Encode,
    codec::{Decoder, Encoder},
    references::{MAX_ATTRIBUTES, MAX_DESCRIPTOR},
};

const VERSION: u8 = 1;
const OBJECT: u8 = 1;
const COLLECTION: u8 = 2;
const LINK: u8 = 3;

fn pack(kind: u8, first: impl Encode, second: impl Encode) -> Result<Vec<u8>> {
    let mut buf = Encoder::new();
    buf.array(4);
    VERSION.encode(&mut buf);
    kind.encode(&mut buf);
    first.encode(&mut buf);
    second.encode(&mut buf);
    let body = buf.into_vec();
    let limit = if kind == OBJECT {
        MAX_DESCRIPTOR
    } else {
        MAX_ATTRIBUTES
    };
    // Leave room for protected framing and a file key on an asset with media.
    if body.len() + 128 > limit {
        return Err(Error::Constraint(
            "Selected fields exceed the shared reference record limit".into(),
        ));
    }
    Ok(body)
}

fn unpack<T: Decode, U: Decode>(kind: u8, body: &[u8]) -> Result<(T, U)> {
    let mut d = Decoder::new(body);
    d.array_of(4).map_err(|_| Error::InvalidChange)?;
    if d.decode::<u8>().ok() != Some(VERSION) || d.decode::<u8>().ok() != Some(kind) {
        return Err(Error::InvalidChange);
    }
    let first = d.decode().map_err(|_| Error::InvalidChange)?;
    let second = d.decode().map_err(|_| Error::InvalidChange)?;
    d.finish().map_err(|_| Error::InvalidChange)?;
    Ok((first, second))
}

pub fn asset(title: Option<String>, revision: Vec<u8>) -> Result<Vec<u8>> {
    pack(OBJECT, title, Bytes(revision))
}
pub fn album(name: Option<String>) -> Result<Vec<u8>> {
    pack(COLLECTION, name, 0_u8)
}
pub fn link(position: Option<i64>, caption: Option<String>) -> Result<Vec<u8>> {
    pack(LINK, position, caption)
}

pub fn read_asset(body: &[u8]) -> Result<(Option<String>, Vec<u8>)> {
    let (name, Bytes(revision)) = unpack(OBJECT, body)?;
    Ok((name, revision))
}
pub fn read_album(body: &[u8]) -> Result<Option<String>> {
    let (name, reserved): (Option<String>, u8) = unpack(COLLECTION, body)?;
    if reserved != 0 {
        return Err(Error::InvalidChange);
    }
    Ok(name)
}
pub type LinkFields = (Option<i64>, Option<String>);

pub fn read_link(body: &[u8]) -> Result<LinkFields> {
    unpack(LINK, body)
}

/// Link attributes come from any contributor, who may use another format or
/// none at all. Show a link we cannot read without an order or caption. Its
/// signed head still guards edits. A new caption replaces the old bytes.
pub fn show_link(body: Option<&[u8]>) -> LinkFields {
    body.and_then(|b| read_link(b).ok()).unwrap_or_default()
}
