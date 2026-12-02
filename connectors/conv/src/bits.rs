//! Writing H.264/H.265 syntax: bits, Exp-Golomb codes, and NAL units with
//! emulation prevention.

#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    /// Bits used in the last byte (0 = it is full or there is none).
    used: u8,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes the low `n` bits of `v`, most significant first.
    pub fn u(&mut self, n: u32, v: u64) -> &mut Self {
        for i in (0..n).rev() {
            self.bit(v >> i & 1 == 1);
        }
        self
    }

    pub fn flag(&mut self, b: bool) -> &mut Self {
        self.bit(b);
        self
    }

    fn bit(&mut self, b: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if b {
            *self.bytes.last_mut().unwrap() |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) % 8;
    }

    /// Unsigned Exp-Golomb.
    pub fn ue(&mut self, v: u32) -> &mut Self {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.u(len - 1, 0).u(len, x)
    }

    /// Signed Exp-Golomb.
    pub fn se(&mut self, v: i32) -> &mut Self {
        let m = if v > 0 { 2 * v as u32 - 1 } else { (-(v as i64) * 2) as u32 };
        self.ue(m)
    }

    pub fn bit_len(&self) -> usize {
        self.bytes.len() * 8 - if self.used == 0 { 0 } else { 8 - self.used as usize }
    }

    pub fn byte_aligned(&self) -> bool {
        self.used == 0
    }

    /// rbsp_trailing_bits: a one, then zeros to the byte boundary.
    pub fn trailing(&mut self) -> &mut Self {
        self.bit(true);
        while self.used != 0 {
            self.bit(false);
        }
        self
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Inserts emulation prevention bytes: no 00 00 0x (x <= 3) in the payload.
pub fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 2);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// A NAL unit with a 4-byte start code: header bytes and an escaped payload.
pub fn nal(header: &[u8], rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend(header);
    out.extend(escape(rbsp));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        let mut w = BitWriter::new();
        // 0 -> 1, 1 -> 010, 2 -> 011, 3 -> 00100
        w.ue(0).ue(1).ue(2).ue(3);
        assert_eq!(w.bit_len(), 1 + 3 + 3 + 5);
        assert_eq!(w.into_bytes(), vec![0b1010_0110, 0b0100_0000]);
        let mut w = BitWriter::new();
        // se: 1 -> 010, -1 -> 011, 2 -> 00100
        w.se(1).se(-1).se(2).trailing();
        assert_eq!(w.into_bytes(), vec![0b0100_1100, 0b1001_0000]);
        let mut w = BitWriter::new();
        w.ue(u32::MAX - 1);
        assert_eq!(w.bit_len(), 63);
    }

    #[test]
    fn emulation_prevention() {
        assert_eq!(escape(&[0, 0, 1, 0, 0, 0, 0, 0, 3, 5]), vec![0, 0, 3, 1, 0, 0, 3, 0, 0, 3, 0, 3, 5]);
        assert_eq!(escape(&[0, 0, 4]), vec![0, 0, 4]);
        assert_eq!(nal(&[0x40, 1], &[0, 0, 2]), vec![0, 0, 0, 1, 0x40, 1, 0, 0, 3, 2]);
    }
}
