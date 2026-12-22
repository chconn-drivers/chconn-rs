//! Chunked packets (revision 54470): when the server requires them, each
//! message on the wire is one or more chunks, `[u32 LE size][size bytes]`,
//! then a zero size that ends it. A message holds whole packets.

use bytes::BytesMut;

use crate::error::Error;

/// Takes chunk headers out of received bytes, in place.
#[derive(Debug, Default)]
pub(crate) struct Dechunk {
    /// Bytes of the current chunk still to come.
    left: usize,
    /// Inside a message: a zero size ends it rather than being an empty chunk.
    open: bool,
    /// A chunk header cut short, kept out of the buffer.
    head: [u8; 4],
    /// How much of `head` was received.
    head_len: usize,
}

impl Dechunk {
    /// Takes the chunk headers out of the bytes received into `buf` from
    /// `from` on, moving the payload after each one back over it; the bytes
    /// before `from` are payload already. A header cut short at the end is
    /// kept here until the rest arrives.
    pub(crate) fn unchunk(&mut self, buf: &mut BytesMut, from: usize) -> Result<(), Error> {
        let (mut r, mut w) = (from, from);
        let result = loop {
            if self.left > 0 {
                let n = self.left.min(buf.len() - r);
                if n == 0 {
                    break Ok(());
                }
                if r != w {
                    buf.copy_within(r..r + n, w);
                }
                (r, w) = (r + n, w + n);
                self.left -= n;
                continue;
            }
            let n = (4 - self.head_len).min(buf.len() - r);
            self.head[self.head_len..self.head_len + n].copy_from_slice(&buf[r..r + n]);
            self.head_len += n;
            r += n;
            if self.head_len < 4 {
                break Ok(());
            }
            self.head_len = 0;
            match (u32::from_le_bytes(self.head), self.open) {
                (0, true) => self.open = false,
                (0, false) => break Err(Error::Protocol("empty chunk received".into())),
                (n, _) => {
                    self.open = true;
                    self.left = n as usize;
                }
            }
        };
        buf.truncate(w);
        result
    }
}

/// The largest chunk written; a chunk's size is a u32.
pub(crate) const MAX_CHUNK: usize = 1 << 30;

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
            // Payload received before, and taken by the decoder as it goes.
            let mut buf = BytesMut::from(&b"__"[..]);
            let mut got = Vec::new();
            for piece in wire.chunks(step) {
                let from = buf.len();
                buf.extend_from_slice(piece);
                d.unchunk(&mut buf, from).unwrap();
                if buf.len() > 3 {
                    got.extend_from_slice(&buf.split_to(3));
                }
            }
            got.extend_from_slice(&buf);
            assert_eq!(&got[..], b"__abcdefghij", "step {step}");
            assert!(d.left == 0 && !d.open && d.head_len == 0);
        }
    }

    #[test]
    fn empty_chunk_outside_a_message_is_an_error() {
        for wire in [
            vec![0u8; 4],
            framed(&[&[b"a"]]).into_iter().chain([0; 4]).collect(),
        ] {
            let mut d = Dechunk::default();
            let mut buf = BytesMut::from(&wire[..]);
            let e = d.unchunk(&mut buf, 0).unwrap_err();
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
