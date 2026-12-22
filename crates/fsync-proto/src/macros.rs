//! Internal helper macros for strict, text-keyed FS-CBOR maps (E-16.1 implementer rules:
//! `KEYS` in canonical order, `encode` writes them in that order, `decode` requests them in
//! that order through `MapDecoder::strict`).

/// Implements `KEYS`, `Encode` and strict `Decode` for a struct whose every field is a
/// required map key. Fields must be listed in canonical key order; an optional
/// `validate = path` function runs the struct's L1 rules after decoding.
macro_rules! cbor_map {
    ($t:ident { $($f:ident : $key:literal),* $(,)? } $(validate = $v:path)?) => {
        impl $t {
            /// Map keys in canonical order (E-2.3 rule 3).
            pub const KEYS: &'static [&'static str] = &[$($key),*];
        }
        impl $crate::codec::Encode for $t {
            fn encode(&self, e: &mut $crate::codec::Encoder) {
                e.map(Self::KEYS.len());
                $(
                    e.text($key);
                    $crate::codec::Encode::encode(&self.$f, e);
                )*
            }
        }
        impl $crate::codec::Decode for $t {
            fn decode(d: &mut $crate::codec::Decoder<'_>) -> $crate::codec::Result<Self> {
                let mut m = $crate::codec::MapDecoder::strict(d)?;
                $( let $f = m.req($key)?; )*
                m.finish()?;
                let v = $t { $($f),* };
                $( $v(&v)?; )?
                Ok(v)
            }
        }
    };
}

pub(crate) use cbor_map;
