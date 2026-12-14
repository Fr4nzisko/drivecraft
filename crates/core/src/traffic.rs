//! How much data a sync moves, and how fast, for each direction.
//!
//! rclone reports one speed for both directions. DriveCraft knows the
//! direction of each transfer, so it counts the bytes itself, from the
//! answers that the engine reads during a sync anyway.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The time that a speed covers. A speed limit moves the data in bursts, so
/// a shorter time makes the value jump.
const WINDOW: Duration = Duration::from_secs(5);

/// The data that DriveCraft moved. The speeds are in bytes per second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub upload_speed: u64,
    pub download_speed: u64,
    /// The bytes of the sync that runs, or of the last sync.
    pub uploaded: u64,
    pub downloaded: u64,
    /// The bytes since the start of DriveCraft.
    pub total_uploaded: u64,
    pub total_downloaded: u64,
}

/// Counts the bytes of the syncs. Each pair is (uploaded, downloaded).
#[derive(Default)]
pub struct Meter {
    /// The finished transfers of this sync.
    done: (u64, u64),
    /// All bytes of this sync. It never goes down: rclone can report a
    /// transfer as finished a moment after it stops to report it as running.
    sync: (u64, u64),
    /// The bytes of the earlier syncs.
    before: (u64, u64),
    samples: VecDeque<(Instant, u64, u64)>,
}

impl Meter {
    /// A new sync starts.
    pub fn start(&mut self, now: Instant) {
        self.before.0 += self.sync.0;
        self.before.1 += self.sync.1;
        self.done = (0, 0);
        self.sync = (0, 0);
        self.samples.clear();
        self.samples.push_back((now, 0, 0));
    }

    /// Transfers that finished since the last call.
    pub fn finished(&mut self, uploaded: u64, downloaded: u64) {
        self.done.0 += uploaded;
        self.done.1 += downloaded;
    }

    /// The bytes of the transfers that run at `now`.
    pub fn record(&mut self, now: Instant, uploading: u64, downloading: u64) {
        self.sync.0 = self.sync.0.max(self.done.0 + uploading);
        self.sync.1 = self.sync.1.max(self.done.1 + downloading);
        self.samples.push_back((now, self.sync.0, self.sync.1));
        // One sample stays that is as old as the window, or older.
        while self
            .samples
            .get(1)
            .is_some_and(|s| now.duration_since(s.0) >= WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// The sync ended: the speeds are zero, and the volumes stay.
    pub fn stop(&mut self) {
        self.sync.0 = self.sync.0.max(self.done.0);
        self.sync.1 = self.sync.1.max(self.done.1);
        self.samples.clear();
    }

    pub fn traffic(&self) -> Traffic {
        let (up, down) = match (self.samples.front(), self.samples.back()) {
            (Some(a), Some(b)) if b.0 > a.0 => {
                let secs = b.0.duration_since(a.0).as_secs_f64();
                let speed = |from: u64, to: u64| ((to - from) as f64 / secs) as u64;
                (speed(a.1, b.1), speed(a.2, b.2))
            }
            _ => (0, 0),
        };
        Traffic {
            upload_speed: up,
            download_speed: down,
            uploaded: self.sync.0,
            downloaded: self.sync.1,
            total_uploaded: self.before.0 + self.sync.0,
            total_downloaded: self.before.1 + self.sync.1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speed_covers_the_last_seconds() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut m = Meter::default();
        m.start(t0);
        assert_eq!(m.traffic(), Traffic::default());
        m.record(at(1), 1000, 200);
        assert_eq!(m.traffic().upload_speed, 1000);
        assert_eq!(m.traffic().download_speed, 200);
        // Nothing moves any more: after the window, the speed is zero.
        for s in 2..=7 {
            m.record(at(s), 1000, 200);
        }
        assert_eq!(m.traffic().upload_speed, 0);
        assert_eq!(m.traffic().uploaded, 1000);
        assert!(m.samples.len() <= 7);
    }

    #[test]
    fn a_finished_transfer_counts_once_and_the_volume_never_goes_down() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut m = Meter::default();
        m.start(t0);
        m.record(at(1), 0, 900);
        // rclone does not report the transfer as running any more, and not
        // yet as finished.
        m.record(at(2), 0, 0);
        assert_eq!(m.traffic().downloaded, 900);
        m.finished(0, 1000);
        m.record(at(3), 0, 50);
        assert_eq!(m.traffic().downloaded, 1050);
        m.stop();
        assert_eq!(m.traffic().download_speed, 0);
        assert_eq!(m.traffic().downloaded, 1050);
        // The next sync counts from zero; the total goes on.
        m.start(at(10));
        m.finished(30, 0);
        m.record(at(11), 0, 0);
        let t = m.traffic();
        assert_eq!((t.uploaded, t.downloaded), (30, 0));
        assert_eq!((t.total_uploaded, t.total_downloaded), (30, 1050));
    }
}
