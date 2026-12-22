//! Chunked packets (revision 54470): when the server requires them, each
//! message on the wire is one or more chunks, `[u32 LE size][size bytes]`,
//! then a zero size that ends it. A message holds whole packets.

use bytes::{Buf, BytesMut};

use crate::error::Error;

/// Takes chunk headers out of received bytes.
#[derive(Debug, Default)]
pub(crate) struct Dechunk {
    /// Bytes of the current chunk still to come.
    left: usize,
    /// Inside a message: a zero size ends it rather than being an empty chunk.
    open: bool,
}

impl Dechunk {
    /// Moves the payload in `raw` to `out`, leaving in `raw` only a chunk
    /// header cut short.
    pub(crate) fn unchunk(&mut self, raw: &mut BytesMut, out: &mut BytesMut) -> Result<(), Error> {
        loop {
            if self.left > 0 {
                let n = self.left.min(raw.len());
                if n == 0 {
                    return Ok(());
                }
                out.extend_from_slice(&raw[..n]);
                raw.advance(n);
                self.left -= n;
                continue;
            }
            let Some(head) = raw.get(..4) else {
                return Ok(());
            };
            let size = u32::from_le_bytes(head.try_into().expect("4 bytes"));
            raw.advance(4);
            match (size, self.open) {
                (0, true) => self.open = false,
                (0, false) => return Err(Error::Protocol("empty chunk received".into())),
                (n, _) => {
                    self.open = true;
                    self.left = n as usize;
                }
            }
        }
    }
}

/// The largest chunk written; a chunk's size is a u32.
const MAX_CHUNK: usize = 1 << 30;

/// The chunk headers that frame `body`, as the pieces to write in turn: one
/// header before each piece of at most [`MAX_CHUNK`] bytes, and with `end` a
/// zero after them all.
pub(crate) fn frame(body: &[u8], end: bool) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let pieces = body
        .chunks(MAX_CHUNK)
        .map(|p| ((p.len() as u32).to_le_bytes(), p));
    pieces.chain(end.then_some(([0; 4], &[][..])))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(messages: &[&[&[u8]]]) -> Vec<u8> {
        let mut w = Vec::new();
        for m in messages {
            for c in *m {
                w.extend((c.len() as u32).to_le_bytes());
                w.extend(*c);
            }
            w.extend([0; 4]);
        }
        w
    }

    #[test]
    fn unchunks_in_any_pieces() {
        let wire = framed(&[&[b"abc", b"de"], &[b"f"], &[b"ghij"]]);
        for step in 1..=wire.len() {
            let mut d = Dechunk::default();
            let (mut raw, mut out) = (BytesMut::new(), BytesMut::new());
            for piece in wire.chunks(step) {
                raw.extend_from_slice(piece);
                d.unchunk(&mut raw, &mut out).unwrap();
            }
            assert_eq!(&out[..], b"abcdefghij", "step {step}");
            assert!(raw.is_empty() && d.left == 0 && !d.open);
        }
    }

    #[test]
    fn empty_chunk_outside_a_message_is_an_error() {
        for wire in [
            vec![0u8; 4],
            framed(&[&[b"a"]]).into_iter().chain([0; 4]).collect(),
        ] {
            let mut d = Dechunk::default();
            let mut raw = BytesMut::from(&wire[..]);
            let e = d.unchunk(&mut raw, &mut BytesMut::new()).unwrap_err();
            assert!(matches!(e, Error::Protocol(_)), "{e}");
        }
    }

    #[test]
    fn frames_with_and_without_the_end() {
        let pieces = |end| {
            frame(b"xyz", end)
                .flat_map(|(h, p)| h.into_iter().chain(p.iter().copied()))
                .collect::<Vec<u8>>()
        };
        assert_eq!(pieces(false), [3, 0, 0, 0, b'x', b'y', b'z']);
        assert_eq!(pieces(true), [3, 0, 0, 0, b'x', b'y', b'z', 0, 0, 0, 0]);
        assert_eq!(frame(b"", true).count(), 1);
    }
}
