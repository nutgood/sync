//! Randomness (crypto.md C-23). Only `getrandom::fill`; failures are [`CryptoError::Rng`].

use crate::CryptoError;

/// Fills `buf` with random bytes.
pub fn fill(buf: &mut [u8]) -> Result<(), CryptoError> {
    getrandom::fill(buf).map_err(|_| CryptoError::Rng)
}

/// 32 random bytes.
pub fn random32() -> Result<[u8; 32], CryptoError> {
    let mut b = [0u8; 32];
    fill(&mut b)?;
    Ok(b)
}

/// A uniform `u32` from 4 random bytes (client.md retry jitter).
pub fn u32() -> Result<u32, CryptoError> {
    let mut b = [0u8; 4];
    fill(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

pub(crate) fn random24() -> Result<[u8; 24], CryptoError> {
    let mut b = [0u8; 24];
    fill(&mut b)?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crypto.md C-23: values come from the OS RNG and differ between calls.
    #[test]
    fn random_values_differ() {
        let a = random32().unwrap();
        let b = random32().unwrap();
        assert_ne!(a, b);
        let mut buf = [0u8; 64];
        fill(&mut buf).unwrap();
        assert_ne!(buf, [0u8; 64]);
        let xs: Vec<u32> = (0..8).map(|_| u32().unwrap()).collect();
        assert!(xs.windows(2).any(|w| w[0] != w[1]));
        fill(&mut []).unwrap();
    }
}
