//! Zero-copy cursor over a byte slice.

use crate::codec::column::kinds::Budget;
use crate::error::DecodeError;

/// Cursor over a borrowed buffer. Every read is atomic: on error the position
/// is unchanged.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    /// What the sparse and replicated columns of the block being read have
    /// taken once expanded; a block decode sets it.
    pub budget: Budget,
}

macro_rules! read_le {
    ($($name:ident: $t:ty),* $(,)?) => {$(
        pub fn $name(&mut self) -> Result<$t, DecodeError> {
            let b = self.bytes(size_of::<$t>())?;
            Ok(<$t>::from_le_bytes(b.try_into().expect("length checked by bytes")))
        }
    )*};
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            budget: Budget::default(),
        }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Fails with `NeedMore(n - remaining)` when fewer than `n` bytes are left.
    pub fn need(&self, n: usize) -> Result<(), DecodeError> {
        match n.checked_sub(self.remaining()) {
            Some(missing) if missing > 0 => Err(DecodeError::NeedMore(missing)),
            _ => Ok(()),
        }
    }

    /// Moves to byte `pos`; a position past the end is `NeedMore`.
    pub fn seek(&mut self, pos: usize) -> Result<(), DecodeError> {
        if pos > self.buf.len() {
            return Err(DecodeError::NeedMore(pos - self.buf.len()));
        }
        self.pos = pos;
        Ok(())
    }

    /// The unread bytes, without consuming them.
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        self.need(n)?;
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    read_le!(u8: u8, i32: i32, u64: u64);

    pub fn uvarint(&mut self) -> Result<u64, DecodeError> {
        let rest = &self.buf[self.pos..];
        let mut v: u64 = 0;
        for i in 0..10 {
            let Some(&b) = rest.get(i) else {
                return Err(DecodeError::NeedMore(1));
            };
            if i == 9 && b > 1 {
                return Err(DecodeError::Corrupt("varint overflows u64".into()));
            }
            v |= u64::from(b & 0x7f) << (7 * i);
            if b < 0x80 {
                self.pos += i + 1;
                return Ok(v);
            }
        }
        Err(DecodeError::Corrupt("varint longer than 10 bytes".into()))
    }

    /// Reads a uvarint length and that many bytes, without allocating.
    pub fn string(&mut self) -> Result<&'a [u8], DecodeError> {
        let start = self.pos;
        let len = self.uvarint()?;
        let len = usize::try_from(len).map_err(|_| {
            self.pos = start;
            DecodeError::Corrupt("string length does not fit usize".into())
        })?;
        self.bytes(len).inspect_err(|_| self.pos = start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::write::put_uvarint;

    #[test]
    fn uvarint_roundtrip() {
        for v in [0, 127, 128, 300, u64::MAX] {
            let mut w = Vec::new();
            put_uvarint(&mut w, v);
            let mut r = Reader::new(&w);
            assert_eq!(r.uvarint(), Ok(v));
            assert_eq!(r.remaining(), 0);
        }
    }

    #[test]
    fn uvarint_eleven_bytes_is_corrupt() {
        let mut b = vec![0x80; 10];
        b.push(0x01);
        assert!(matches!(
            Reader::new(&b).uvarint(),
            Err(DecodeError::Corrupt(_))
        ));
        let mut b = vec![0xff; 9];
        b.push(0x02);
        assert!(matches!(
            Reader::new(&b).uvarint(),
            Err(DecodeError::Corrupt(_))
        ));
    }

    #[test]
    fn short_read_is_need_more() {
        let mut r = Reader::new(&[1, 2]);
        assert_eq!(r.i32(), Err(DecodeError::NeedMore(2)));
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn truncated_uvarint_is_need_more() {
        assert_eq!(
            Reader::new(&[0x80]).uvarint(),
            Err(DecodeError::NeedMore(1))
        );
    }

    #[test]
    fn huge_length_is_need_more_not_alloc() {
        let mut w = Vec::new();
        put_uvarint(&mut w, 1 << 40);
        w.extend_from_slice(&[1, 2, 3]);
        let mut r = Reader::new(&w);
        assert!(matches!(r.string(), Err(DecodeError::NeedMore(_))));
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn string_and_scalars() {
        let mut w = Vec::new();
        crate::codec::write::put_string(&mut w, b"abc");
        crate::codec::write::put_i32(&mut w, -2);
        crate::codec::write::put_u64(&mut w, 1 << 40);
        let mut r = Reader::new(&w);
        assert_eq!(r.string(), Ok(&b"abc"[..]));
        assert_eq!(r.i32(), Ok(-2));
        assert_eq!(r.u64(), Ok(1 << 40));
    }
}
