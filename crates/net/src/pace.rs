//! How much video the link can take, and how the screens share it.
//!
//! On a good link every screen gets its full quality. When video starts to queue up (or packets
//! get lost), the total comes down quickly and creeps back up once the link is clear. While it
//! is down, the screen you're looking at gets most of it; the others get the rest, at a lower
//! frame rate: foveated streaming, a whole screen at a time.

use std::time::{Duration, Instant};

/// Never below this in total: text stays readable, if slow to change.
const FLOOR_BPS: f64 = 4e6;
/// Never below this for a screen you aren't looking at.
const SCREEN_FLOOR_BPS: f64 = 5e5;
/// The looked-at screen's part of a slow link.
const FOCUS_SHARE: f64 = 0.7;
/// Frame interval of the other screens on a slow link (15 fps).
const BACKGROUND_INTERVAL: Duration = Duration::from_millis(66);
/// Video waiting to be sent for longer than this means the link is too slow for it.
const MAX_QUEUE: Duration = Duration::from_millis(80);
/// `hold` keeps the queue short, so a slow link mostly shows as one that never empties: a
/// quarter of what may be queued still there after this long.
const MAX_BUSY: Duration = Duration::from_millis(120);
/// New frames wait while this much is still queued: older video would only delay them.
const GATE: Duration = Duration::from_millis(40);
/// ... but this many bytes may always be queued (a small frame's worth).
const GATE_MIN_BYTES: f64 = 24_000.0;
/// Round trips this much over the best one: the queue is further along (the router's).
const MAX_EXTRA_RTT: Duration = Duration::from_millis(200);
/// Wi-Fi always loses a little; more than this is congestion.
const MAX_LOSS: f64 = 0.08;
const CUT: f64 = 0.75;
const CUT_EVERY: Duration = Duration::from_millis(300);
const RAISE: f64 = 1.06;
const RAISE_EVERY: Duration = Duration::from_millis(500);
/// Clear for this long before trying more.
const CLEAR_FOR: Duration = Duration::from_millis(1500);

/// The link right now (from the QUIC connection's counters).
#[derive(Clone, Copy, Debug, Default)]
pub struct Link {
    /// Video bytes queued but not sent yet.
    pub queued: usize,
    pub rtt: Duration,
    pub min_rtt: Duration,
    /// Packets since the connection started.
    pub sent: u64,
    pub lost: u64,
}

/// What one screen gets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Share {
    pub bitrate: u32,
    /// At least this long between frames (zero: no limit).
    pub interval: Duration,
}

pub struct Pacer {
    /// Each screen's full quality, bits per second.
    quality: f64,
    screens: usize,
    total: f64,
    last_cut: Option<Instant>,
    last_raise: Instant,
    trouble: Option<Instant>,
    /// Since when the queue hasn't emptied.
    busy: Option<Instant>,
    counted: (u64, u64),
}

impl Pacer {
    pub fn new(quality_bps: u32, screens: usize, now: Instant) -> Self {
        let quality = quality_bps as f64;
        Pacer {
            quality,
            screens: screens.max(1),
            total: quality * screens.max(1) as f64,
            last_cut: None,
            last_raise: now,
            trouble: None,
            busy: None,
            counted: (0, 0),
        }
    }

    fn full(&self) -> f64 {
        self.quality * self.screens as f64
    }

    /// Whether the link is too slow for full quality.
    pub fn limited(&self) -> bool {
        self.total < self.full() * 0.95
    }

    pub fn total_bps(&self) -> u32 {
        self.total as u32
    }

    /// Look at the link and adjust the total.
    pub fn update(&mut self, now: Instant, link: Link) {
        let queue_s = link.queued as f64 * 8.0 / self.total;
        if link.queued as f64 > self.room() / 4.0 {
            self.busy.get_or_insert(now);
        } else {
            self.busy = None;
        }
        let mut bad = queue_s > MAX_QUEUE.as_secs_f64()
            || self.busy.is_some_and(|t| now - t >= MAX_BUSY)
            || link.rtt.saturating_sub(link.min_rtt) > MAX_EXTRA_RTT;
        // loss: over enough packets to mean something
        let sent = link.sent.saturating_sub(self.counted.0);
        if sent >= 200 {
            let lost = link.lost.saturating_sub(self.counted.1);
            bad |= lost as f64 / sent as f64 > MAX_LOSS;
            self.counted = (link.sent, link.lost);
        }
        if bad {
            self.trouble = Some(now);
            if self.last_cut.is_none_or(|t| now - t >= CUT_EVERY) {
                self.total = (self.total * CUT).max(FLOOR_BPS.min(self.full()));
                self.last_cut = Some(now);
            }
        } else if self.trouble.is_none_or(|t| now - t >= CLEAR_FOR)
            && now - self.last_raise >= RAISE_EVERY
        {
            self.total = (self.total * RAISE).min(self.full());
            self.last_raise = now;
        }
    }

    /// Each screen's share, `focus` being the one you're looking at.
    pub fn share(&self, screen: usize, focus: Option<usize>) -> Share {
        let even = Share {
            bitrate: (self.total / self.screens as f64).min(self.quality) as u32,
            interval: Duration::ZERO,
        };
        let Some(focus) = focus.filter(|&f| f < self.screens) else {
            return even;
        };
        if !self.limited() || self.screens == 1 {
            return even;
        }
        // never less than an even share, however few screens there are
        let most = (self.total * FOCUS_SHARE)
            .max(self.total / self.screens as f64)
            .min(self.quality);
        if screen == focus {
            return Share {
                bitrate: most as u32,
                interval: Duration::ZERO,
            };
        }
        let rest = (self.total - most) / (self.screens - 1) as f64;
        Share {
            bitrate: rest.clamp(SCREEN_FLOOR_BPS.min(self.quality), self.quality) as u32,
            interval: BACKGROUND_INTERVAL,
        }
    }

    /// How many bytes may be queued before new frames wait.
    fn room(&self) -> f64 {
        (self.total / 8.0 * GATE.as_secs_f64()).max(GATE_MIN_BYTES)
    }

    /// Whether a new frame of this screen should wait for the queue to drain. The screens you
    /// aren't looking at wait sooner, so they never hold up the one you are.
    pub fn hold(&self, screen: usize, focus: Option<usize>, queued: usize) -> bool {
        let room = self.room();
        let background = self.limited() && focus.is_some_and(|f| f != screen);
        queued as f64 > if background { room / 4.0 } else { room }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: u32 = 20_000_000;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Run a link that carries `link_bps` under screens that always use their whole share, for
    /// `secs`; returns the pacer and the longest queue (seconds) after the first `settle` ones.
    fn run(p: &mut Pacer, t0: Instant, link_bps: f64, secs: u64, settle: u64) -> f64 {
        let (mut queued, mut worst) = (0.0f64, 0.0f64);
        for i in 0..secs * 100 {
            let now = t0 + ms(i * 10);
            for s in 0..p.screens {
                if !p.hold(s, Some(0), queued as usize) {
                    queued += p.share(s, Some(0)).bitrate as f64 / 8.0 * 0.01;
                }
            }
            queued = (queued - link_bps / 8.0 * 0.01).max(0.0);
            let link = Link {
                queued: queued as usize,
                ..Link::default()
            };
            p.update(now, link);
            if i >= settle * 100 {
                worst = worst.max(queued * 8.0 / link_bps);
            }
        }
        worst
    }

    #[test]
    fn good_link_changes_nothing() {
        let t0 = Instant::now();
        let mut p = Pacer::new(Q, 3, t0);
        run(&mut p, t0, 500e6, 10, 0);
        assert!(!p.limited());
        for s in 0..3 {
            let full = Share {
                bitrate: Q,
                interval: Duration::ZERO,
            };
            assert_eq!(p.share(s, Some(1)), full);
        }
    }

    #[test]
    fn slow_link_keeps_the_queue_short() {
        let t0 = Instant::now();
        let mut p = Pacer::new(Q, 3, t0);
        let worst = run(&mut p, t0, 10e6, 20, 3);
        assert!(p.limited());
        assert!(worst < 0.15, "queued for {worst:.3} s");
    }

    #[test]
    fn recovers_when_the_link_does() {
        let t0 = Instant::now();
        let mut p = Pacer::new(Q, 3, t0);
        run(&mut p, t0, 8e6, 10, 0);
        assert!(p.limited());
        run(&mut p, t0 + ms(10_000), 500e6, 30, 0);
        assert!(!p.limited());
    }

    #[test]
    fn looked_at_screen_gets_most_of_a_slow_link() {
        let t0 = Instant::now();
        let mut p = Pacer::new(Q, 3, t0);
        p.total = 20e6;
        let (a, b, c) = (
            p.share(0, Some(1)),
            p.share(1, Some(1)),
            p.share(2, Some(1)),
        );
        assert_eq!(b.bitrate, 14_000_000);
        assert_eq!(b.interval, Duration::ZERO);
        assert_eq!(a, c);
        assert_eq!(a.bitrate, 3_000_000);
        assert!(a.interval > Duration::ZERO);
        assert!(p.hold(0, Some(1), 50_000) && !p.hold(1, Some(1), 50_000));
        // not known where you look: shared evenly
        assert_eq!(p.share(0, None).bitrate, p.share(1, None).bitrate);
        // a display that no longer exists counts as not known
        assert_eq!(p.share(0, Some(9)), p.share(0, None));
    }

    #[test]
    fn a_little_loss_is_wifi_a_lot_is_congestion() {
        let t0 = Instant::now();
        let mut p = Pacer::new(Q, 1, t0);
        let link = |sent, lost| Link {
            sent,
            lost,
            ..Link::default()
        };
        p.update(t0, link(1000, 20));
        assert!(!p.limited());
        p.update(t0 + ms(100), link(2000, 220));
        assert!(p.limited());
    }

    #[test]
    fn never_below_the_floor() {
        let t0 = Instant::now();
        let mut p = Pacer::new(Q, 2, t0);
        run(&mut p, t0, 1e5, 30, 0);
        assert!(p.total >= FLOOR_BPS);
        assert!(p.share(1, Some(0)).bitrate >= SCREEN_FLOOR_BPS as u32);
    }
}
