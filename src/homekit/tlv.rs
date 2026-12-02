//! TLV8, as HomeKit uses it: one byte type, one byte length, value. A value
//! longer than 255 bytes continues in further items of the same type.

/// Builds a TLV8 buffer.
#[derive(Default, Clone)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, ty: u8, value: &[u8]) -> &mut Self {
        if value.is_empty() {
            self.0.extend([ty, 0]);
            return self;
        }
        for chunk in value.chunks(255) {
            self.0.push(ty);
            self.0.push(chunk.len() as u8);
            self.0.extend(chunk);
        }
        self
    }

    pub fn u8(&mut self, ty: u8, v: u8) -> &mut Self {
        self.put(ty, &[v])
    }

    pub fn u16(&mut self, ty: u8, v: u16) -> &mut Self {
        self.put(ty, &v.to_le_bytes())
    }

    pub fn u32(&mut self, ty: u8, v: u32) -> &mut Self {
        self.put(ty, &v.to_le_bytes())
    }

    /// The empty item HomeKit puts between list entries (type 0 in
    /// characteristic values, 0xFF in pairing lists).
    pub fn sep(&mut self, ty: u8) -> &mut Self {
        self.0.extend([ty, 0]);
        self
    }

    pub fn done(&self) -> Vec<u8> {
        self.0.clone()
    }
}

/// Items in order, with continued values joined. None when the buffer is cut
/// off.
pub fn parse(buf: &[u8]) -> Option<Vec<(u8, Vec<u8>)>> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut i = 0;
    let mut joins = false;
    while i < buf.len() {
        let (ty, len) = (buf[i], *buf.get(i + 1)? as usize);
        let value = buf.get(i + 2..i + 2 + len)?;
        match out.last_mut() {
            Some(last) if joins && last.0 == ty => last.1.extend(value),
            _ => out.push((ty, value.to_vec())),
        }
        // Only a full item continues in the next one of the same type.
        joins = len == 255;
        i += 2 + len;
    }
    Some(out)
}

/// The first item of a type.
pub fn get(items: &[(u8, Vec<u8>)], ty: u8) -> Option<&[u8]> {
    items.iter().find(|(t, _)| *t == ty).map(|(_, v)| v.as_slice())
}

pub fn get_u8(items: &[(u8, Vec<u8>)], ty: u8) -> Option<u8> {
    get(items, ty).and_then(|v| v.first().copied())
}

/// A little-endian number of 1 to 8 bytes.
pub fn get_uint(items: &[(u8, Vec<u8>)], ty: u8) -> Option<u64> {
    let v = get(items, ty)?;
    if v.is_empty() || v.len() > 8 {
        return None;
    }
    Some(v.iter().rev().fold(0u64, |a, b| a << 8 | *b as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_values_split_and_join() {
        let long: Vec<u8> = (0..600u32).map(|i| i as u8).collect();
        let mut w = Writer::new();
        w.u8(6, 2).put(3, &long).put(2, b"salt");
        let buf = w.done();
        assert_eq!(buf.len(), 3 + (600 + 3 * 2) + 6);
        let items = parse(&buf).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(get(&items, 3).unwrap(), &long[..]);
        assert_eq!(get_u8(&items, 6), Some(2));
        assert_eq!(get(&items, 2).unwrap(), b"salt");
    }

    #[test]
    fn a_255_byte_value_does_not_swallow_the_next_item_of_another_type() {
        let mut w = Writer::new();
        w.put(1, &[7; 255]).put(2, &[1]);
        let items = parse(&w.done()).unwrap();
        assert_eq!(items[0].1.len(), 255);
        assert_eq!(items[1], (2, vec![1]));
    }

    #[test]
    fn separated_entries_stay_apart() {
        let mut w = Writer::new();
        w.u8(1, 0).sep(0).u8(1, 1);
        let items = parse(&w.done()).unwrap();
        assert_eq!(items, vec![(1, vec![0]), (0, vec![]), (1, vec![1])]);
    }

    #[test]
    fn cut_off_input_is_refused() {
        assert!(parse(&[1, 5, 0]).is_none());
        assert!(parse(&[1]).is_none());
        assert_eq!(get_uint(&parse(&[4, 2, 0x34, 0x12]).unwrap(), 4), Some(0x1234));
    }
}
