//! Snapshot interpolation for the other player's puppet (Phase 4 step 4). Pure math, no game or
//! network dependencies, so it is unit-tested on any platform (`cargo test`).
//!
//! The sender stamps every position with its own clock. We learn the difference between the two
//! clocks from the fastest packets seen, then show the other player [`Interp::DELAY_MS`] in the
//! past, between the two samples around that moment. Uneven packet arrival (jitter) therefore
//! does not become uneven movement, as long as it stays below `DELAY_MS` minus one send
//! interval. Both clocks are u32 milliseconds and may wrap.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pose {
    pub loc: [f32; 3],
    /// UE units, 65536 = 360 degrees.
    pub yaw: i32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    /// Sender clock.
    t: u32,
    p: Pose,
}

const CAP: usize = 16;

#[derive(Clone, Debug, Default)]
pub struct Interp {
    buf: [Sample; CAP],
    n: usize,
    /// Our clock minus the sender's clock (plus the shortest travel time).
    offset: u32,
    has_offset: bool,
}

impl Interp {
    /// 2 send intervals at 20 Hz.
    pub const DELAY_MS: u32 = 100;
    /// Then hold the last position.
    pub const MAX_EXTRAP_MS: u32 = 100;
    /// A pause this long restarts the timeline.
    pub const GAP_MS: u32 = 2000;
    /// Units/s between samples: snap, don't slide.
    pub const TELEPORT_SPEED: f32 = 6000.0;

    pub fn clear(&mut self) {
        self.n = 0;
        self.has_offset = false;
    }

    #[cfg_attr(not(test), allow(dead_code))] // used by the tests
    pub fn count(&self) -> usize {
        self.n
    }

    /// `send_ms`: the sender's clock when the pose was read. `recv_ms`: our clock when it
    /// arrived. Duplicates and out-of-order samples are ignored. True if the sample was stored.
    pub fn push(&mut self, send_ms: u32, recv_ms: u32, p: Pose) -> bool {
        if self.n > 0 {
            let dt = send_ms.wrapping_sub(self.buf[self.n - 1].t) as i32;
            if dt == 0 {
                return false;
            }
            if dt > Self::GAP_MS as i32 || dt < -(Self::GAP_MS as i32) {
                self.clear(); // the sender paused, restarted, or its clock jumped
            } else if dt < 0 {
                return false;
            }
        }
        let d = recv_ms.wrapping_sub(send_ms); // clock difference + this packet's travel time
        if !self.has_offset {
            self.offset = d;
            self.has_offset = true;
        } else {
            let late = d.wrapping_sub(self.offset) as i32;
            // The fastest packet defines the offset. Later ones pull it up only when they are
            // 64 ms or more behind (a route change, or clocks drifting apart), 1/64 at a time:
            // ordinary jitter never moves the timeline.
            if late < 0 {
                self.offset = d;
            } else {
                self.offset = self.offset.wrapping_add((late / 64) as u32);
            }
        }
        if self.n == CAP {
            self.buf.copy_within(1.., 0);
            self.n -= 1;
        }
        self.buf[self.n] = Sample { t: send_ms, p };
        self.n += 1;
        true
    }

    /// The pose to show at our clock time `now_ms`; `None` while there is no sample.
    pub fn sample(&self, now_ms: u32) -> Option<Pose> {
        if self.n == 0 {
            return None;
        }
        // On the sender's timeline.
        let target = now_ms
            .wrapping_sub(self.offset)
            .wrapping_sub(Self::DELAY_MS);
        let newest = &self.buf[self.n - 1];
        let ahead = target.wrapping_sub(newest.t) as i32;
        if ahead >= 0 {
            let mut out = newest.p;
            if ahead == 0 || self.n < 2 {
                return Some(out);
            }
            let prev = &self.buf[self.n - 2];
            let span = newest.t.wrapping_sub(prev.t) as f32;
            if span <= 0.0 || span > 250.0 || teleport(prev, newest) {
                return Some(out);
            }
            let e = (ahead as u32).min(Self::MAX_EXTRAP_MS) as f32;
            for i in 0..3 {
                out.loc[i] += (newest.p.loc[i] - prev.p.loc[i]) / span * e;
            }
            return Some(out);
        }
        for i in (0..self.n - 1).rev() {
            let a = &self.buf[i];
            let into = target.wrapping_sub(a.t) as i32;
            if into < 0 {
                continue;
            }
            let b = &self.buf[i + 1];
            if teleport(a, b) {
                return Some(b.p);
            }
            let f = into as f32 / b.t.wrapping_sub(a.t) as f32;
            let mut out = Pose::default();
            for k in 0..3 {
                out.loc[k] = a.p.loc[k] + (b.p.loc[k] - a.p.loc[k]) * f;
            }
            // Shortest way round: the difference as a signed 16-bit angle.
            let turn = b.p.yaw.wrapping_sub(a.p.yaw) as u16 as i16 as i32;
            out.yaw = a.p.yaw.wrapping_add((turn as f32 * f).round() as i32) & 0xFFFF;
            return Some(out);
        }
        Some(self.buf[0].p) // older than everything we have
    }
}

fn teleport(a: &Sample, b: &Sample) -> bool {
    let d: [f32; 3] = std::array::from_fn(|i| b.p.loc[i] - a.p.loc[i]);
    let dt = b.t.wrapping_sub(a.t) as f32 / 1000.0;
    dt <= 0.0 || (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() > Interp::TELEPORT_SPEED * dt
}

#[cfg(test)]
mod tests {
    use super::{Interp, Pose};

    fn near(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    fn at(x: f32, yaw: i32) -> Pose {
        Pose {
            loc: [x, 0.0, 0.0],
            yaw,
        }
    }

    // The sender's clock is 1,000,000 ms behind ours and packets take 30 ms.
    const SKEW: u32 = 1_000_000;
    const LAG: u32 = 30;
    const DELAY: u32 = Interp::DELAY_MS;

    #[test]
    fn interpolates_extrapolates_and_holds() {
        let mut in_ = Interp::default();
        assert!(in_.sample(0).is_none());
        // 100 units every 50 ms = 2000 units/s.
        for i in 0..10u32 {
            assert!(in_.push(i * 50, i * 50 + SKEW + LAG, at(i as f32 * 100.0, 0)));
        }
        assert!(
            !in_.push(450, 450 + SKEW + LAG, at(0.0, 0)),
            "duplicate time"
        );
        assert!(!in_.push(400, 500 + SKEW + LAG, at(0.0, 0)), "out of order");
        // Our time for sender time 325 + delay: between samples 6 and 7.
        let p = in_.sample(325 + SKEW + LAG + DELAY).unwrap();
        assert!(near(p.loc[0], 650.0, 0.5), "{p:?}");
        // Exactly on a sample.
        assert!(near(
            in_.sample(200 + SKEW + LAG + DELAY).unwrap().loc[0],
            400.0,
            0.5
        ));
        // 40 ms past the newest sample: extrapolated along the last velocity.
        assert!(near(
            in_.sample(490 + SKEW + LAG + DELAY).unwrap().loc[0],
            980.0,
            0.5
        ));
        // Far past the newest: extrapolation is capped, then it holds.
        assert!(near(
            in_.sample(5000 + SKEW + LAG + DELAY).unwrap().loc[0],
            1100.0,
            0.5
        ));
        // Before the oldest sample still held.
        assert!(near(in_.sample(SKEW).unwrap().loc[0], 0.0, 0.5));
    }

    #[test]
    fn jitter_does_not_show() {
        // Every other packet arrives 40 ms late. Shown movement must stay even, because the
        // timeline is the sender's.
        let mut in_ = Interp::default();
        let mut last = -1.0f32;
        let mut even = true;
        let mut pushed = 0u32;
        let mut now = SKEW;
        while now < SKEW + 2000 {
            while pushed * 50 + SKEW + LAG + if pushed % 2 == 1 { 40 } else { 0 } <= now {
                in_.push(pushed * 50, now, at(pushed as f32 * 100.0, 0));
                pushed += 1;
            }
            if let Some(p) = in_.sample(now) {
                if last >= 0.0 && now > SKEW + 400 {
                    even = even && near(p.loc[0] - last, 10.0, 1.5);
                }
                last = p.loc[0];
            }
            now += 5;
        }
        assert!(even);
    }

    #[test]
    fn yaw_teleport_and_gap() {
        // Yaw takes the short way across 0, and a teleport snaps instead of sliding.
        let mut in_ = Interp::default();
        in_.push(0, SKEW, at(0.0, 65000));
        in_.push(50, 50 + SKEW, at(10.0, 536));
        assert_eq!(in_.sample(25 + SKEW + DELAY).unwrap().yaw, 0); // halfway from 65000 to 536 through 65536
        in_.push(100, 100 + SKEW, at(50000.0, 536));
        assert!(near(
            in_.sample(75 + SKEW + DELAY).unwrap().loc[0],
            50000.0,
            0.5
        ));
        // A long pause restarts the timeline: the old samples are dropped.
        in_.push(100 + 5000, 5100 + SKEW, at(7.0, 0));
        assert_eq!(in_.count(), 1);
        assert!(near(in_.sample(5100 + SKEW).unwrap().loc[0], 7.0, 0.5));
    }

    #[test]
    fn clock_wrap() {
        // u32 clock wrap on both clocks.
        let mut in_ = Interp::default();
        let (s0, r0) = (0xFFFF_FF00u32, 0xFFFF_FFE0u32);
        for i in 0..12u32 {
            in_.push(
                s0.wrapping_add(i * 50),
                r0.wrapping_add(i * 50),
                at(i as f32, 0),
            );
        }
        assert!(near(
            in_.sample(r0.wrapping_add(325 + DELAY)).unwrap().loc[0],
            6.5,
            0.01
        ));
    }

    #[test]
    fn keeps_the_newest_sixteen() {
        let mut in_ = Interp::default();
        for i in 0..40u32 {
            in_.push(i * 50, i * 50 + SKEW, at(i as f32, 0));
        }
        assert_eq!(in_.count(), 16);
        // The oldest kept sample is #24.
        assert!(near(in_.sample(SKEW).unwrap().loc[0], 24.0, 0.01));
    }
}
