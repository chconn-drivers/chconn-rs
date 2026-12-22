//! Little-endian and varint writers for the native wire format.

/// Appends `v` as an unsigned LEB128 varint.
pub(crate) fn put_uvarint(w: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        w.push((v as u8) | 0x80);
        v >>= 7;
    }
    w.push(v as u8);
}

/// Appends a uvarint length followed by the bytes of `s`.
pub(crate) fn put_string(w: &mut Vec<u8>, s: &[u8]) {
    put_uvarint(w, s.len() as u64);
    w.extend_from_slice(s);
}

macro_rules! put_le {
    ($($name:ident: $t:ty),* $(,)?) => {$(
        #[doc = concat!("Appends a little-endian `", stringify!($t), "`.")]
        pub(crate) fn $name(w: &mut Vec<u8>, v: $t) {
            w.extend_from_slice(&v.to_le_bytes());
        }
    )*};
}

put_le!(put_u8: u8, put_i32: i32, put_u64: u64);
