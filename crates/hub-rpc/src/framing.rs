use bytes::{Buf, BytesMut};
use thiserror::Error;

pub const MAX_FRAME: usize = 64 * 1024;
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FramingError {
    #[error("Invalid frame length")]
    InvalidLength,
}

pub fn decode_frame(buf: &mut BytesMut) -> Result<Option<BytesMut>, FramingError> {
    let mut len = 0;
    for (i, &byte) in buf.iter().take(3).enumerate() {
        len |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            if len == 0 || len > MAX_FRAME || (i > 0 && byte == 0) {
                return Err(FramingError::InvalidLength);
            }
            if buf.len() < i + 1 + len {
                return Ok(None);
            }
            buf.advance(i + 1);
            return Ok(Some(buf.split_to(len)));
        }
    }
    if buf.len() >= 3 {
        Err(FramingError::InvalidLength)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmentation_and_concatenation() {
        let mut b = BytesMut::from(&[0x80][..]);
        assert_eq!(decode_frame(&mut b).unwrap(), None);
        b.extend_from_slice(&[1]);
        b.extend_from_slice(&[7; 128]);
        b.extend_from_slice(&[1, 8]);
        assert_eq!(decode_frame(&mut b).unwrap().unwrap().as_ref(), &[7; 128]);
        assert_eq!(decode_frame(&mut b).unwrap().unwrap().as_ref(), &[8]);
        assert_eq!(decode_frame(&mut b).unwrap(), None);
    }
    #[test]
    fn rejects_invalid_lengths() {
        for bad in [&[0][..], &[0x80, 0], &[0xff, 0xff, 0xff], &[0x81, 0x80, 4]] {
            assert_eq!(
                decode_frame(&mut BytesMut::from(bad)),
                Err(FramingError::InvalidLength)
            );
        }
    }
}
