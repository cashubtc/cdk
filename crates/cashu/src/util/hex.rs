// Copyright (c) 2022-2023 Yuki Kishimoto
// Distributed under the MIT software license

//! Hex

use core::fmt;

use crate::ensure_cdk;

/// Hex error
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// An invalid character was found
    InvalidHexCharacter {
        /// Char
        c: char,
        /// Char index
        index: usize,
    },
    /// A hex string's length needs to be even, as two digits correspond to
    /// one byte.
    OddLength,
    /// The hex string's length does not match the output buffer length.
    InvalidStringLength,
}

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHexCharacter { c, index } => {
                write!(f, "Invalid character {c} at position {index}")
            }
            Self::OddLength => write!(f, "Odd number of digits"),
            Self::InvalidStringLength => write!(f, "Invalid string length"),
        }
    }
}

const HEX_CHARS: &[u8; 16] = b"0123456789abcdef";

/// Hex encode into an existing byte slice.
///
/// Returns [`Error::InvalidStringLength`] if `out.len() != data.as_ref().len() * 2`.
#[inline]
pub fn encode_to_slice<T>(data: T, out: &mut [u8]) -> Result<(), Error>
where
    T: AsRef<[u8]>,
{
    let bytes: &[u8] = data.as_ref();
    ensure_cdk!(
        bytes.len().checked_mul(2) == Some(out.len()),
        Error::InvalidStringLength
    );

    for (byte, chunk) in bytes.iter().zip(out.chunks_exact_mut(2)) {
        chunk[0] = HEX_CHARS[(byte >> 4) as usize];
        chunk[1] = HEX_CHARS[(byte & 0x0f) as usize];
    }

    Ok(())
}

/// Hex encode
pub fn encode<T>(data: T) -> String
where
    T: AsRef<[u8]>,
{
    let bytes: &[u8] = data.as_ref();
    let mut hex: String = String::with_capacity(2 * bytes.len());
    for byte in bytes.iter() {
        hex.push(HEX_CHARS[(byte >> 4) as usize] as char);
        hex.push(HEX_CHARS[(byte & 0x0f) as usize] as char);
    }
    hex
}

const fn val(c: u8, idx: usize) -> Result<u8, Error> {
    match c {
        b'A'..=b'F' => Ok(c - b'A' + 10),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'0'..=b'9' => Ok(c - b'0'),
        _ => Err(Error::InvalidHexCharacter {
            c: c as char,
            index: idx,
        }),
    }
}

/// Hex decode into an existing byte slice.
///
/// Returns [`Error::OddLength`] if `hex` has an odd number of bytes,
/// [`Error::InvalidStringLength`] if `hex.len() != out.len() * 2`, or
/// [`Error::InvalidHexCharacter`] if any byte is not a valid ASCII hex digit.
#[inline]
pub fn decode_to_slice<T>(hex: T, out: &mut [u8]) -> Result<(), Error>
where
    T: AsRef<[u8]>,
{
    let hex = hex.as_ref();
    let len = hex.len();

    ensure_cdk!(len % 2 == 0, Error::OddLength);
    ensure_cdk!(len / 2 == out.len(), Error::InvalidStringLength);

    for (i, slot) in out.iter_mut().enumerate() {
        let high = val(hex[i * 2], i * 2)?;
        let low = val(hex[i * 2 + 1], i * 2 + 1)?;
        *slot = (high << 4) | low;
    }

    Ok(())
}

/// Hex decode
pub fn decode<T>(hex: T) -> Result<Vec<u8>, Error>
where
    T: AsRef<[u8]>,
{
    let hex = hex.as_ref();
    let len = hex.len();

    ensure_cdk!(len % 2 == 0, Error::OddLength);

    let mut bytes: Vec<u8> = Vec::with_capacity(len / 2);

    for i in (0..len).step_by(2) {
        let high = val(hex[i], i)?;
        let low = val(hex[i + 1], i + 1)?;
        bytes.push((high << 4) | low);
    }

    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode() {
        assert_eq!(encode("foobar"), "666f6f626172");
    }

    #[test]
    fn test_decode() {
        assert_eq!(
            decode("666f6f626172"),
            Ok(String::from("foobar").into_bytes())
        );
        assert_eq!(decode("AF"), Ok(vec![0xaf]));
        assert_eq!(decode("ff"), Ok(vec![0xff]));
    }

    #[test]
    fn test_invalid_length() {
        assert_eq!(decode("1").unwrap_err(), Error::OddLength);
        assert_eq!(decode("666f6f6261721").unwrap_err(), Error::OddLength);
        assert_eq!(Error::OddLength.to_string(), "Odd number of digits");
    }

    #[test]
    fn test_invalid_char() {
        let error = decode("66ag").unwrap_err();
        assert_eq!(error, Error::InvalidHexCharacter { c: 'g', index: 3 });
        assert_eq!(error.to_string(), "Invalid character g at position 3");
    }

    #[test]
    fn test_encode_to_slice() {
        let mut out = [0u8; 12];
        encode_to_slice(b"foobar", &mut out).unwrap();
        assert_eq!(&out, b"666f6f626172");

        let mut empty = [];
        encode_to_slice(b"", &mut empty).unwrap();

        let mut too_short = [0u8; 10];
        assert_eq!(
            encode_to_slice(b"foobar", &mut too_short).unwrap_err(),
            Error::InvalidStringLength
        );

        let mut too_long = [0u8; 14];
        assert_eq!(
            encode_to_slice(b"foobar", &mut too_long).unwrap_err(),
            Error::InvalidStringLength
        );
        assert_eq!(
            Error::InvalidStringLength.to_string(),
            "Invalid string length"
        );
    }

    #[test]
    fn test_decode_to_slice() {
        let mut out = [0u8; 6];
        decode_to_slice("666f6f626172", &mut out).unwrap();
        assert_eq!(&out, b"foobar");

        let mut upper = [0u8; 2];
        decode_to_slice("AF0f", &mut upper).unwrap();
        assert_eq!(upper, [0xaf, 0x0f]);

        let mut empty = [];
        decode_to_slice("", &mut empty).unwrap();

        assert_eq!(
            decode_to_slice("abc", &mut upper).unwrap_err(),
            Error::OddLength
        );
        assert_eq!(
            decode_to_slice("af", &mut upper).unwrap_err(),
            Error::InvalidStringLength
        );
        assert_eq!(
            decode_to_slice("af0f12", &mut upper).unwrap_err(),
            Error::InvalidStringLength
        );
        assert_eq!(
            decode_to_slice("66ag", &mut upper).unwrap_err(),
            Error::InvalidHexCharacter { c: 'g', index: 3 }
        );
        assert_eq!(
            decode_to_slice("66ga", &mut upper).unwrap_err(),
            Error::InvalidHexCharacter { c: 'g', index: 2 }
        );
    }
}
