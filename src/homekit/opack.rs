//! OPACK, the compact encoding of the messages on a HomeKit Data Stream.

/// A decoded value. Dictionaries keep their order.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Data(Vec<u8>),
    Array(Vec<Value>),
    Dict(Vec<(Value, Value)>),
}

impl Value {
    /// A dictionary from string keys.
    pub fn dict(entries: Vec<(&str, Value)>) -> Value {
        Value::Dict(entries.into_iter().map(|(k, v)| (Value::Str(k.to_string()), v)).collect())
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(d) => d.iter().find(|(k, _)| matches!(k, Value::Str(s) if s == key)).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    fn write(&self, o: &mut Vec<u8>) {
        fn sized(o: &mut Vec<u8>, small: u8, long: u8, bytes: &[u8]) {
            let n = bytes.len();
            if n <= 32 {
                o.push(small + n as u8);
            } else if n <= 0xFF {
                o.extend([long, n as u8]);
            } else if n <= 0xFFFF {
                o.push(long + 1);
                o.extend((n as u16).to_le_bytes());
            } else {
                o.push(long + 2);
                o.extend((n as u32).to_le_bytes());
            }
            o.extend(bytes);
        }
        match self {
            Value::Null => o.push(0x04),
            Value::Bool(b) => o.push(if *b { 0x01 } else { 0x02 }),
            Value::Int(i) => match *i {
                -1 => o.push(0x07),
                0..=39 => o.push(0x08 + *i as u8),
                i if i8::try_from(i).is_ok() => o.extend([0x30, i as u8]),
                i if i16::try_from(i).is_ok() => {
                    o.push(0x31);
                    o.extend((i as i16).to_le_bytes());
                }
                i if i32::try_from(i).is_ok() => {
                    o.push(0x32);
                    o.extend((i as i32).to_le_bytes());
                }
                i => {
                    o.push(0x33);
                    o.extend(i.to_le_bytes());
                }
            },
            Value::Float(f) => {
                o.push(0x36);
                o.extend(f.to_le_bytes());
            }
            Value::Str(s) => sized(o, 0x40, 0x61, s.as_bytes()),
            Value::Data(d) => sized(o, 0x70, 0x91, d),
            Value::Array(a) => {
                if a.len() <= 14 {
                    o.push(0xD0 + a.len() as u8);
                    a.iter().for_each(|v| v.write(o));
                } else {
                    o.push(0xDF);
                    a.iter().for_each(|v| v.write(o));
                    o.push(0x03);
                }
            }
            Value::Dict(d) => {
                let each = |o: &mut Vec<u8>| {
                    for (k, v) in d {
                        k.write(o);
                        v.write(o);
                    }
                };
                if d.len() <= 14 {
                    o.push(0xE0 + d.len() as u8);
                    each(o);
                } else {
                    o.push(0xEF);
                    each(o);
                    o.push(0x03);
                }
            }
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
    /// Values a later reference (0xA0..) can point back to, in order of appearance.
    seen: Vec<Value>,
    depth: u32,
}

enum Read {
    Value(Value),
    Terminator,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(s)
    }

    fn le(&mut self, n: usize) -> Option<u64> {
        Some(self.take(n)?.iter().rev().fold(0u64, |a, b| a << 8 | *b as u64))
    }

    fn track(&mut self, v: Value) -> Value {
        self.seen.push(v.clone());
        v
    }

    fn container(&mut self, count: Option<usize>, pairs: bool) -> Option<Value> {
        self.depth += 1;
        if self.depth > 16 {
            return None;
        }
        let mut items = Vec::new();
        let per = if pairs { 2 } else { 1 };
        loop {
            if count.is_some_and(|c| items.len() == c * per) {
                break;
            }
            match self.value()? {
                Read::Value(v) => items.push(v),
                // Only an open-ended container ends this way, and only between entries.
                Read::Terminator if count.is_none() && items.len() % per == 0 => break,
                Read::Terminator => return None,
            }
        }
        self.depth -= 1;
        Some(if pairs {
            let mut it = items.into_iter();
            let mut d = Vec::new();
            while let (Some(k), Some(v)) = (it.next(), it.next()) {
                d.push((k, v));
            }
            Value::Dict(d)
        } else {
            Value::Array(items)
        })
    }

    fn value(&mut self) -> Option<Read> {
        let tag = *self.take(1)?.first()?;
        let v = match tag {
            0x01 => Value::Bool(true),
            0x02 => Value::Bool(false),
            0x03 => return Some(Read::Terminator),
            0x04 => Value::Null,
            // UUID
            0x05 => {
                let d = Value::Data(self.take(16)?.to_vec());
                self.track(d)
            }
            // Date (seconds, as a double) and floats
            0x06 | 0x36 => {
                let f = Value::Float(f64::from_bits(self.le(8)?));
                self.track(f)
            }
            0x35 => {
                let f = Value::Float(f32::from_bits(self.le(4)? as u32) as f64);
                self.track(f)
            }
            0x07 => Value::Int(-1),
            0x08..=0x2F => Value::Int((tag - 0x08) as i64),
            0x30..=0x33 => {
                let n = 1usize << (tag - 0x30);
                let u = self.le(n)?;
                let shift = 64 - 8 * n as u32;
                let i = Value::Int(((u << shift) as i64) >> shift);
                self.track(i)
            }
            0x40 => Value::Str(String::new()),
            0x41..=0x60 => {
                let s = Value::Str(String::from_utf8_lossy(self.take((tag - 0x40) as usize)?).into_owned());
                self.track(s)
            }
            0x61..=0x64 => {
                let len = self.le(1 << (tag - 0x61))? as usize;
                let s = Value::Str(String::from_utf8_lossy(self.take(len)?).into_owned());
                self.track(s)
            }
            0x6F => {
                let rest = self.b.get(self.pos..)?;
                let n = rest.iter().position(|b| *b == 0)?;
                let s = Value::Str(String::from_utf8_lossy(&rest[..n]).into_owned());
                self.pos += n + 1;
                self.track(s)
            }
            0x70 => Value::Data(Vec::new()),
            0x71..=0x90 => {
                let d = Value::Data(self.take((tag - 0x70) as usize)?.to_vec());
                self.track(d)
            }
            0x91..=0x94 => {
                let len = self.le(1 << (tag - 0x91))? as usize;
                let d = Value::Data(self.take(len)?.to_vec());
                self.track(d)
            }
            // A value that appeared before; the reference itself is not counted.
            0xA0..=0xC0 => self.seen.get((tag - 0xA0) as usize)?.clone(),
            0xC1..=0xC4 => {
                let idx = self.le(1 << (tag - 0xC1))? as usize;
                self.seen.get(idx)?.clone()
            }
            0xD0..=0xDE => self.container(Some((tag - 0xD0) as usize), false)?,
            0xDF => self.container(None, false)?,
            0xE0..=0xEE => self.container(Some((tag - 0xE0) as usize), true)?,
            0xEF => self.container(None, true)?,
            _ => return None,
        };
        Some(Read::Value(v))
    }
}

/// One value from the front of `buf` and how many bytes it took.
pub fn decode(buf: &[u8]) -> Option<(Value, usize)> {
    let mut r = Reader { b: buf, pos: 0, seen: Vec::new(), depth: 0 };
    match r.value()? {
        Read::Value(v) => Some((v, r.pos)),
        Read::Terminator => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let v = Value::dict(vec![
            ("protocol", Value::Str("dataSend".into())),
            ("id", Value::Int(300)),
            ("big", Value::Int(-5_000_000_000)),
            ("small", Value::Int(39)),
            ("neg", Value::Int(-1)),
            ("ok", Value::Bool(true)),
            ("data", Value::Data(vec![7; 70000])),
            ("list", Value::Array(vec![Value::Null, Value::Float(1.5), Value::Str("x".repeat(40))])),
        ]);
        let bytes = v.encode();
        let (back, used) = decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(back, v);
        assert_eq!(back.get("id").and_then(Value::as_i64), Some(300));
        assert_eq!(back.get("protocol").and_then(Value::as_str), Some("dataSend"));
    }

    /// The header of a hello request as an Apple controller sends it.
    #[test]
    fn reads_a_controller_header() {
        let bytes = [0xE3, 0x48, b'p', b'r', b'o', b't', b'o', b'c', b'o', b'l', 0x47, b'c', b'o', b'n', b't', b'r', b'o', b'l', 0x47, b'r', b'e', b'q', b'u', b'e', b's', b't', 0x45, b'h', b'e', b'l', b'l', b'o', 0x42, b'i', b'd', 0x33, 1, 0, 0, 0, 0, 0, 0, 0];
        let (v, used) = decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(v.get("request").and_then(Value::as_str), Some("hello"));
        assert_eq!(v.get("id").and_then(Value::as_i64), Some(1));
    }

    #[test]
    fn references_point_back_at_earlier_values() {
        // ["dataSend", 1000, <first>, <second>]: small ints, bools and containers are not counted.
        let mut bytes = vec![0xD5, 0x48];
        bytes.extend(b"dataSend");
        bytes.extend([0x0A, 0x31, 0xE8, 0x03, 0xA0, 0xA1]);
        let (v, _) = decode(&bytes).unwrap();
        assert_eq!(
            v,
            Value::Array(vec![Value::Str("dataSend".into()), Value::Int(2), Value::Int(1000), Value::Str("dataSend".into()), Value::Int(1000)])
        );
    }

    #[test]
    fn open_ended_containers_and_bad_input() {
        let (v, used) = decode(&[0xEF, 0x41, b'a', 0x09, 0x03, 0xFF]).unwrap();
        assert_eq!((v, used), (Value::dict(vec![("a", Value::Int(1))]), 5));
        assert!(decode(&[0xE1, 0x41, b'a']).is_none(), "cut off");
        assert!(decode(&[0x91, 200, 1, 2]).is_none(), "length past the end");
        assert!(decode(&[0xA0]).is_none(), "reference to nothing");
        assert!(decode(&[0x30, 0xFF]).unwrap().0 == Value::Int(-1));
    }
}
