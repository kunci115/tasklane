//! Free-space states with hysteresis, and what each one lets the cleaner do.

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use super::planner::Scope;

const GB: u64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiskState {
    Ok = 0,
    Soft = 1,
    Hard = 2,
    Critical = 3,
}

impl DiskState {
    pub fn as_str(self) -> &'static str {
        match self {
            DiskState::Ok => "ok",
            DiskState::Soft => "soft",
            DiskState::Hard => "hard",
            DiskState::Critical => "critical",
        }
    }
    fn from_u8(n: u8) -> DiskState {
        match n {
            1 => DiskState::Soft,
            2 => DiskState::Hard,
            3 => DiskState::Critical,
            _ => DiskState::Ok,
        }
    }
    fn better(self) -> DiskState {
        DiskState::from_u8((self as u8).saturating_sub(1))
    }
    /// What a pass started in this state may delete: soft is the safest class only, hard and worse everything.
    pub fn scope(self) -> Scope {
        if self >= DiskState::Hard {
            Scope::All
        } else {
            Scope::Safe
        }
    }
}

/// Free-space limits in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marks {
    pub soft: u64,
    pub hard: u64,
    pub critical: u64,
    pub hysteresis: u64,
}

impl Marks {
    pub fn from_gb(soft: u64, hard: u64, critical: u64, hysteresis: u64) -> Marks {
        Marks {
            soft: soft * GB,
            hard: hard * GB,
            critical: critical * GB,
            hysteresis: hysteresis * GB,
        }
    }

    fn limit(&self, s: DiskState) -> u64 {
        match s {
            DiskState::Ok => u64::MAX,
            DiskState::Soft => self.soft,
            DiskState::Hard => self.hard,
            DiskState::Critical => self.critical,
        }
    }

    fn raw(&self, free: u64) -> DiskState {
        if free < self.critical {
            DiskState::Critical
        } else if free < self.hard {
            DiskState::Hard
        } else if free < self.soft {
            DiskState::Soft
        } else {
            DiskState::Ok
        }
    }

    /// The state for `free` bytes, given the previous one. Getting worse is immediate; getting better
    /// needs the limit plus the hysteresis, so a disk that hovers at a limit does not flap.
    pub fn classify(&self, free: u64, prev: DiskState) -> DiskState {
        let mut s = prev;
        while s != DiskState::Ok && free >= self.limit(s).saturating_add(self.hysteresis) {
            s = s.better();
        }
        s.max(self.raw(free))
    }
}

/// What the daemon last saw, shared between the loop, the admission brake and the console.
#[derive(Debug)]
pub struct Live {
    state: AtomicU8,
    free: AtomicU64,
}

impl Default for Live {
    fn default() -> Self {
        Live {
            state: AtomicU8::new(0),
            free: AtomicU64::new(u64::MAX),
        }
    }
}

impl Live {
    pub fn state(&self) -> DiskState {
        DiskState::from_u8(self.state.load(Ordering::Relaxed))
    }
    /// Free bytes at the last look, if there was one.
    pub fn free(&self) -> Option<u64> {
        match self.free.load(Ordering::Relaxed) {
            u64::MAX => None,
            v => Some(v),
        }
    }
    /// Record a reading and return the new state.
    pub fn observe(&self, free: u64, marks: &Marks) -> DiskState {
        let next = marks.classify(free, self.state());
        self.state.store(next as u8, Ordering::Relaxed);
        self.free.store(free, Ordering::Relaxed);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m() -> Marks {
        Marks::from_gb(100, 50, 20, 10)
    }

    #[test]
    fn the_state_follows_the_free_space() {
        let m = m();
        assert_eq!(m.classify(150 * GB, DiskState::Ok), DiskState::Ok);
        assert_eq!(m.classify(99 * GB, DiskState::Ok), DiskState::Soft);
        assert_eq!(m.classify(49 * GB, DiskState::Ok), DiskState::Hard);
        assert_eq!(m.classify(19 * GB, DiskState::Ok), DiskState::Critical);
    }

    #[test]
    fn the_state_comes_back_only_past_the_hysteresis() {
        let m = m();
        // hard at 49 GB: 55 GB is still hard, 60 GB is soft
        assert_eq!(m.classify(55 * GB, DiskState::Hard), DiskState::Hard);
        assert_eq!(m.classify(60 * GB, DiskState::Hard), DiskState::Soft);
        // soft at 99 GB: 105 GB stays soft, 110 GB is ok
        assert_eq!(m.classify(105 * GB, DiskState::Soft), DiskState::Soft);
        assert_eq!(m.classify(110 * GB, DiskState::Soft), DiskState::Ok);
        // critical goes straight to ok after a big recovery
        assert_eq!(m.classify(300 * GB, DiskState::Critical), DiskState::Ok);
        // and a drop is never delayed
        assert_eq!(m.classify(49 * GB, DiskState::Soft), DiskState::Hard);
    }

    #[test]
    fn a_disk_hovering_at_a_limit_does_not_flap() {
        let m = m();
        let mut s = DiskState::Ok;
        let mut changes = 0;
        for free in [101, 99, 101, 99, 103, 98, 104, 99, 100, 101] {
            let n = m.classify(free * GB, s);
            if n != s {
                changes += 1;
            }
            s = n;
        }
        assert_eq!(changes, 1);
        assert_eq!(s, DiskState::Soft);
    }

    #[test]
    fn only_hard_and_worse_may_touch_more_than_images() {
        assert_eq!(DiskState::Soft.scope(), Scope::Safe);
        assert_eq!(DiskState::Ok.scope(), Scope::Safe);
        assert_eq!(DiskState::Hard.scope(), Scope::All);
        assert_eq!(DiskState::Critical.scope(), Scope::All);
    }

    #[test]
    fn live_remembers_the_last_reading() {
        let l = Live::default();
        assert_eq!(l.free(), None);
        assert_eq!(l.observe(40 * GB, &m()), DiskState::Hard);
        assert_eq!(l.state(), DiskState::Hard);
        assert_eq!(l.free(), Some(40 * GB));
    }
}
