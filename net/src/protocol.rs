//! Wire format (Phase 3). Little-endian, explicitly serialized field by field: never a raw
//! struct copy. Every packet: u32 magic 'ITCO', u8 type, then the body.
//! Strings: u8 length + bytes (max [`MAX_STR`], no terminator).
//!
//! Byte-for-byte the same as the C++ build's `net/protocol.cpp` (protocol version 2), so a
//! Rust build and a C++ build of the same protocol version can play together.

pub const MAGIC: u32 = 0x4F43_5449; // "ITCO"
pub const VERSION: u16 = 2; // bump on ANY wire change
pub const MAX_STR: usize = 96;

// ENet channels.
pub const CHAN_RELIABLE: u8 = 0; // Hello, Reject
pub const CHAN_STATE: u8 = 1; // State (unreliable, sequenced)
pub const CHANNELS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Type {
    Hello = 1,
    Reject = 2,
    State = 3,
}

/// Both sides send Hello on connect; each side validates the other's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub version: u16,
    pub mod_version: String,
    /// SHA-256 hex of the peer's BioShockInfinite.exe.
    pub exe_hash: String,
}

impl Default for Hello {
    fn default() -> Self {
        Self {
            version: VERSION,
            mod_version: String::new(),
            exe_hash: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reject {
    pub reason: String,
}

/// The sender's local player, ~20 Hz.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub seq: u32,
    pub has_pawn: bool,
    /// Outermost package of the player controller, e.g. "DLCA_Master_P".
    pub map: String,
    /// Name of the actor the pawn stands on; "" = none/world.
    pub base: String,
    /// Actor.XFloatingSectionIndex of the pawn; `loc` is in that space.
    pub section: i32,
    /// Sender's clock ([`crate::now_ms`]) when loc/rot were read. The receiver interpolates on
    /// this timeline, so uneven packet arrival does not show as uneven movement.
    pub time_ms: u32,
    pub loc: [f32; 3],
    /// Pitch, yaw, roll in UE units (65536 = 360 deg).
    pub rot: [i32; 3],
    pub health: f32,
    pub health_max: f32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            seq: 0,
            has_pawn: false,
            map: String::new(),
            base: String::new(),
            section: -1,
            time_ms: 0,
            loc: [0.0; 3],
            rot: [0; 3],
            health: 0.0,
            health_max: 0.0,
        }
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn new(t: Type) -> Self {
        let mut w = Self(Vec::with_capacity(64));
        w.u32(MAGIC);
        w.u8(t as u8);
        w
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    /// Longer strings are cut to MAX_STR bytes.
    fn str(&mut self, s: &str) {
        let b = &s.as_bytes()[..s.len().min(MAX_STR)];
        self.u8(b.len() as u8);
        self.0.extend_from_slice(b);
    }
}

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self { d, p: 0 }
    }
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes = self.d.get(self.p..self.p.checked_add(N)?)?;
        self.p += N;
        bytes.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn i32(&mut self) -> Option<i32> {
        self.take().map(i32::from_le_bytes)
    }
    /// Non-finite floats are malformed input.
    fn f32(&mut self) -> Option<f32> {
        self.take()
            .map(f32::from_le_bytes)
            .filter(|v| v.is_finite())
    }
    /// Sanitized to printable ASCII.
    fn str(&mut self) -> Option<String> {
        let n = usize::from(self.u8()?);
        if n > MAX_STR {
            return None;
        }
        let bytes = self.d.get(self.p..self.p + n)?;
        self.p += n;
        Some(
            bytes
                .iter()
                .map(|&c| {
                    if (0x20..=0x7E).contains(&c) {
                        c as char
                    } else {
                        '?'
                    }
                })
                .collect(),
        )
    }
    fn header(&mut self, want: Type) -> Option<()> {
        (self.u32()? == MAGIC && self.u8()? == want as u8).then_some(())
    }
    fn done(&self) -> Option<()> {
        (self.p == self.d.len()).then_some(())
    }
}

impl Hello {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new(Type::Hello);
        w.u16(self.version);
        w.str(&self.mod_version);
        w.str(&self.exe_hash);
        w.0
    }

    /// `None` on any malformed input (short, overlong string, trailing bytes).
    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        r.header(Type::Hello)?;
        let m = Self {
            version: r.u16()?,
            mod_version: r.str()?,
            exe_hash: r.str()?,
        };
        r.done()?;
        Some(m)
    }
}

impl Reject {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new(Type::Reject);
        w.str(&self.reason);
        w.0
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        r.header(Type::Reject)?;
        let m = Self { reason: r.str()? };
        r.done()?;
        Some(m)
    }
}

impl State {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new(Type::State);
        w.u32(self.seq);
        w.u8(u8::from(self.has_pawn));
        w.str(&self.map);
        w.str(&self.base);
        w.i32(self.section);
        w.u32(self.time_ms);
        for f in self.loc {
            w.f32(f);
        }
        for v in self.rot {
            w.i32(v);
        }
        w.f32(self.health);
        w.f32(self.health_max);
        w.0
    }

    /// `None` on any malformed input (short, overlong string, non-finite float, trailing bytes).
    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        r.header(Type::State)?;
        let seq = r.u32()?;
        let has_pawn = match r.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let map = r.str()?;
        let base = r.str()?;
        let section = r.i32()?;
        let time_ms = r.u32()?;
        let loc = [r.f32()?, r.f32()?, r.f32()?];
        let rot = [r.i32()?, r.i32()?, r.i32()?];
        let health = r.f32()?;
        let health_max = r.f32()?;
        r.done()?;
        Some(Self {
            seq,
            has_pawn,
            map,
            base,
            section,
            time_ms,
            loc,
            rot,
            health,
            health_max,
        })
    }
}

/// The type if the header is valid, else `None`.
pub fn peek_type(data: &[u8]) -> Option<Type> {
    let mut r = Reader::new(data);
    if r.u32()? != MAGIC {
        return None;
    }
    match r.u8()? {
        1 => Some(Type::Hello),
        2 => Some(Type::Reject),
        3 => Some(Type::State),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> State {
        State {
            seq: 7,
            has_pawn: true,
            map: "DLCA_Master_P".into(),
            base: String::new(),
            section: 0,
            time_ms: 0x0102_0304,
            loc: [1.5, -2.0, 5380.5],
            rot: [0, 16384, -1],
            health: 1600.0,
            health_max: 1600.0,
        }
    }

    #[test]
    fn state_bytes_match_the_cpp_encoder() {
        // Field order and sizes of protocol.cpp: magic, type, seq, has_pawn, map, base,
        // section, time_ms, loc[3], rot[3], health, health_max.
        let mut want = Vec::new();
        want.extend_from_slice(b"ITCO");
        want.push(3);
        want.extend_from_slice(&7u32.to_le_bytes());
        want.push(1);
        want.push(13);
        want.extend_from_slice(b"DLCA_Master_P");
        want.push(0);
        want.extend_from_slice(&0i32.to_le_bytes());
        want.extend_from_slice(&[4, 3, 2, 1]);
        for f in [1.5f32, -2.0, 5380.5] {
            want.extend_from_slice(&f.to_le_bytes());
        }
        for v in [0i32, 16384, -1] {
            want.extend_from_slice(&v.to_le_bytes());
        }
        want.extend_from_slice(&1600f32.to_le_bytes());
        want.extend_from_slice(&1600f32.to_le_bytes());
        assert_eq!(sample_state().encode(), want);
        assert_eq!(State::decode(&want), Some(sample_state()));
        assert_eq!(peek_type(&want), Some(Type::State));
    }

    #[test]
    fn hello_and_reject_round_trip() {
        let h = Hello {
            version: VERSION,
            mod_version: "0.5.0".into(),
            exe_hash: "AB".repeat(32),
        };
        let bytes = h.encode();
        assert_eq!(&bytes[..7], &[b'I', b'T', b'C', b'O', 1, 2, 0]);
        assert_eq!(Hello::decode(&bytes), Some(h));
        let r = Reject {
            reason: "session full".into(),
        };
        assert_eq!(Reject::decode(&r.encode()), Some(r));
        // A Hello is not a Reject.
        assert_eq!(Reject::decode(&bytes), None);
    }

    #[test]
    fn malformed_input_is_refused() {
        let good = sample_state().encode();
        assert!(State::decode(&good[..good.len() - 1]).is_none(), "short");
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(State::decode(&trailing).is_none(), "trailing byte");
        let mut pawn = good.clone();
        pawn[9] = 2;
        assert!(State::decode(&pawn).is_none(), "has_pawn > 1");
        let mut nan = sample_state();
        nan.health = f32::NAN;
        assert!(State::decode(&nan.encode()).is_none(), "non-finite float");
        let mut long = b"ITCO\x02".to_vec();
        long.push(MAX_STR as u8 + 1);
        long.extend(std::iter::repeat_n(b'x', MAX_STR + 1));
        assert!(Reject::decode(&long).is_none(), "overlong string");
        assert_eq!(peek_type(b"ITCO\x04"), None);
        assert_eq!(peek_type(b"XTCO\x01"), None);
    }

    #[test]
    fn strings_are_cut_and_sanitized() {
        let r = Reject {
            reason: "y".repeat(200),
        };
        let decoded = Reject::decode(&r.encode()).unwrap();
        assert_eq!(decoded.reason.len(), MAX_STR);
        let mut bytes = b"ITCO\x02".to_vec();
        bytes.extend_from_slice(&[3, b'a', 0x07, 0xC3]);
        assert_eq!(Reject::decode(&bytes).unwrap().reason, "a??");
    }
}
