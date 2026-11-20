//! Varints.

/// Appends `v` as LEB128: 7 bits per byte, low group first, high bit set
/// on every byte but the last.
pub(crate) fn put_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Reads one varint at `*at` and moves `*at` past it. `None`, with `*at`
/// unchanged, when `bytes` ends inside the value or it overflows `u64`.
pub(crate) fn get_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for k in 0..10 {
        let b = *bytes.get(*at + k)?;
        let group = (b & 0x7f) as u64;
        if k == 9 && group > 1 {
            return None;
        }
        v |= group << (7 * k);
        if b & 0x80 == 0 {
            *at += k + 1;
            return Some(v);
        }
    }
    None
}

pub(crate) fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

pub(crate) fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip() {
        for v in [0, 1, 127, 128, u64::MAX] {
            let mut out = Vec::new();
            put_varint(v, &mut out);
            let mut at = 0;
            assert_eq!(get_varint(&out, &mut at), Some(v));
            assert_eq!(at, out.len());
        }
        for v in [i64::MIN, -1, 0, 1, i64::MAX] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
        let mut out = Vec::new();
        put_varint(300, &mut out);
        let mut at = 0;
        assert_eq!(get_varint(&out[..1], &mut at), None);
        assert_eq!(at, 0);
        assert_eq!(get_varint(&[0xff; 10], &mut at), None);
        assert_eq!(at, 0);
    }
}
