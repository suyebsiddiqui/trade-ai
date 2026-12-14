//! A minimal protobuf (proto3) codec for the TWS API messages: varints, doubles, strings and nested messages.
//! Fields are written in the order they are added (callers add them by field number, like upb does).

#[derive(Default, Clone)]
pub struct Enc(pub Vec<u8>);

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

impl Enc {
    pub fn new() -> Self {
        Enc(vec![])
    }
    fn key(&mut self, field: u32, wire: u8) {
        varint(&mut self.0, ((field as u64) << 3) | wire as u64);
    }
    /// int32 / int64 / bool / enum (negative int32 is sign-extended to 10 bytes, as protobuf does)
    pub fn int(&mut self, field: u32, v: i64) -> &mut Self {
        self.key(field, 0);
        varint(&mut self.0, v as u64);
        self
    }
    pub fn boolean(&mut self, field: u32, v: bool) -> &mut Self {
        self.int(field, v as i64)
    }
    pub fn double(&mut self, field: u32, v: f64) -> &mut Self {
        self.key(field, 1);
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn string(&mut self, field: u32, v: &str) -> &mut Self {
        self.bytes(field, v.as_bytes())
    }
    pub fn bytes(&mut self, field: u32, v: &[u8]) -> &mut Self {
        self.key(field, 2);
        varint(&mut self.0, v.len() as u64);
        self.0.extend_from_slice(v);
        self
    }
    pub fn msg(&mut self, field: u32, m: &Enc) -> &mut Self {
        self.bytes(field, &m.0)
    }
}

#[derive(Debug, Clone)]
pub enum Val<'a> {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes(&'a [u8]),
}

/// A decoded message: (field number, value) in wire order.
#[derive(Debug, Clone, Default)]
pub struct Msg<'a>(pub Vec<(u32, Val<'a>)>);

fn read_varint(b: &[u8], i: &mut usize) -> Result<u64, String> {
    let (mut v, mut shift) = (0u64, 0u32);
    loop {
        let x = *b.get(*i).ok_or("truncated varint")?;
        *i += 1;
        v |= ((x & 0x7f) as u64) << shift;
        if x & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            return Err("varint too long".into());
        }
    }
}

impl<'a> Msg<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Msg<'a>, String> {
        let mut out = vec![];
        let mut i = 0;
        while i < b.len() {
            let k = read_varint(b, &mut i)?;
            let (field, wire) = ((k >> 3) as u32, (k & 7) as u8);
            let v = match wire {
                0 => Val::Varint(read_varint(b, &mut i)?),
                1 => {
                    let s = b.get(i..i + 8).ok_or("truncated fixed64")?;
                    i += 8;
                    Val::Fixed64(u64::from_le_bytes(s.try_into().unwrap()))
                }
                2 => {
                    let n = read_varint(b, &mut i)? as usize;
                    let s = b.get(i..i + n).ok_or("truncated bytes")?;
                    i += n;
                    Val::Bytes(s)
                }
                5 => {
                    let s = b.get(i..i + 4).ok_or("truncated fixed32")?;
                    i += 4;
                    Val::Fixed32(u32::from_le_bytes(s.try_into().unwrap()))
                }
                w => return Err(format!("wire type {w} not supported")),
            };
            out.push((field, v));
        }
        Ok(Msg(out))
    }
    fn last(&self, f: u32) -> Option<&Val<'a>> {
        self.0.iter().rev().find(|e| e.0 == f).map(|e| &e.1)
    }
    pub fn has(&self, f: u32) -> bool {
        self.last(f).is_some()
    }
    pub fn int(&self, f: u32) -> i64 {
        match self.last(f) {
            Some(Val::Varint(v)) => *v as i64,
            _ => 0,
        }
    }
    /// int32 fields: protobuf sign-extends negatives
    pub fn i32(&self, f: u32) -> i32 {
        self.int(f) as i32
    }
    pub fn boolean(&self, f: u32) -> bool {
        self.int(f) != 0
    }
    pub fn double(&self, f: u32) -> f64 {
        match self.last(f) {
            Some(Val::Fixed64(v)) => f64::from_bits(*v),
            _ => 0.0,
        }
    }
    pub fn string(&self, f: u32) -> String {
        match self.last(f) {
            Some(Val::Bytes(b)) => String::from_utf8_lossy(b).to_string(),
            _ => String::new(),
        }
    }
    pub fn msg(&self, f: u32) -> Msg<'a> {
        match self.last(f) {
            Some(Val::Bytes(b)) => Msg::parse(b).unwrap_or_default(),
            _ => Msg::default(),
        }
    }
    pub fn msgs(&self, f: u32) -> Vec<Msg<'a>> {
        self.0.iter().filter(|e| e.0 == f).filter_map(|e| match e.1 {
            Val::Bytes(b) => Msg::parse(b).ok(),
            _ => None,
        }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip() {
        // python: ContractDataRequest(reqId=5, contract=Contract(conId=0, symbol=CSPX, secType=STK, exchange=LSEETF, currency=USD))
        let mut c = Enc::new();
        c.int(1, 0).string(2, "CSPX").string(3, "STK").string(8, "LSEETF").string(10, "USD");
        let mut r = Enc::new();
        r.int(1, 5).msg(2, &c);
        let hex: String = r.0.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "0805121a08001204435350581a0353544b42064c53454554465203555344");
        let m = Msg::parse(&r.0).unwrap();
        assert_eq!(m.int(1), 5);
        assert_eq!(m.msg(2).string(2), "CSPX");
        let mut n = Enc::new();
        n.int(72, -1);
        assert_eq!(Msg::parse(&n.0).unwrap().i32(72), -1);
    }
}
