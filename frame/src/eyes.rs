//! Which screen you're looking at, from the headset's eye tracking (or where your head points,
//! when there is none). The Mac gives that screen most of a slow link.
//!
//! The eyes come from Valve's own eye tracker (eye_server.rs), not SteamVR's eye-tracking
//! action, which can make SteamVR restart its tracker. Only which screen it is leaves the
//! headset, never where on it you look.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use crate::eye_server::EyeServer;
use crate::layout::Placement;
use crate::openvr::{Vr, sys};
use crate::peek;

/// How often to look.
const EVERY: Duration = Duration::from_millis(50);
/// Look at another screen for this long before it counts: a glance shouldn't switch.
const DWELL: Duration = Duration::from_millis(120);
/// Screens can be farther away than peek zones.
const MAX_DIST_M: f32 = 20.0;
/// How far beyond a screen's edge still counts as looking at it.
const MARGIN_M: f32 = 0.03;

/// A reading older than this doesn't count (blinks, headset off).
const FRESH: Duration = Duration::from_millis(400);

type Ray = ([f32; 3], [f32; 3]);
type Reading = ([f32; 3], Instant);

/// Reads the eye tracker on its own thread (it waits for each reading), only while wanted.
struct Eyes {
    /// The last direction, head-relative (-Z forward), and when.
    latest: Arc<Mutex<Option<Reading>>>,
    wanted: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
}

impl Eyes {
    fn start() -> Result<Self> {
        let mut server = EyeServer::open()?;
        let latest = Arc::new(Mutex::new(None));
        let (wanted, quit) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (l, w, q) = (latest.clone(), wanted.clone(), quit.clone());
        std::thread::Builder::new()
            .name("eyes".into())
            .spawn(move || {
                while !q.load(Ordering::Relaxed) {
                    // asked for again on every look: nobody looking, no eye tracking
                    if w.swap(false, Ordering::Relaxed) {
                        match server.next(Duration::from_millis(150)) {
                            Ok(Some(g)) => {
                                *l.lock().unwrap() = Some((g.combined(), Instant::now()))
                            }
                            Ok(None) => {}
                            Err(e) => {
                                warn!("eye tracking stopped, using head direction: {e}");
                                return;
                            }
                        }
                    }
                    std::thread::sleep(EVERY);
                }
            })?;
        Ok(Eyes {
            latest,
            wanted,
            quit,
        })
    }

    /// Where the eyes look, in the room. None while they aren't tracked.
    fn ray(&self, hmd: &sys::HmdMatrix34_t) -> Option<Ray> {
        self.wanted.store(true, Ordering::Relaxed);
        let (dir, at) = (*self.latest.lock().unwrap())?;
        (at.elapsed() < FRESH).then(|| in_room(hmd, dir))
    }
}

impl Drop for Eyes {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// A head-relative direction as a ray in the room.
fn in_room(hmd: &sys::HmdMatrix34_t, d: [f32; 3]) -> Ray {
    let m = &hmd.m;
    (
        [m[0][3], m[1][3], m[2][3]],
        [0, 1, 2].map(|r| m[r][0] * d[0] + m[r][1] * d[1] + m[r][2] * d[2]),
    )
}

/// The nearest screen the ray meets.
fn looked_at(ray: Ray, screens: &[(u32, Placement)]) -> Option<u32> {
    screens
        .iter()
        .filter_map(|(id, p)| {
            let (t, x, y) = peek::plane_hit(ray.0, ray.1, p, MAX_DIST_M)?;
            (x.abs() <= p.width_m / 2.0 + MARGIN_M && y.abs() <= p.height_m() / 2.0 + MARGIN_M)
                .then_some((t, *id))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, id)| id)
}

/// Follows which screen you look at.
pub struct Focus {
    eyes: Option<Eyes>,
    checked: Instant,
    candidate: Option<(u32, Instant)>,
    current: Option<u32>,
    using_eyes: bool,
}

impl Focus {
    pub fn new() -> Self {
        let eyes = Eyes::start()
            .map_err(|e| warn!("eye tracking unavailable, using head direction: {e:#}"))
            .ok();
        Focus {
            eyes,
            checked: Instant::now(),
            candidate: None,
            current: None,
            using_eyes: false,
        }
    }

    /// Forget it (the screens changed): the next one looked at is reported again.
    pub fn reset(&mut self) {
        self.candidate = None;
        self.current = None;
    }

    /// Whether it's time to look again.
    pub fn due(&self) -> bool {
        self.checked.elapsed() >= EVERY
    }

    /// The screen you're looking at, when it changed. Looking at none keeps the last one.
    pub fn update(&mut self, vr: &Vr, screens: &[(u32, Placement)]) -> Option<u32> {
        self.checked = Instant::now();
        let hmd = vr.hmd_pose()?;
        let eyes = self.eyes.as_ref().and_then(|e| e.ray(&hmd));
        if eyes.is_some() && !self.using_eyes {
            self.using_eyes = true;
            info!("eye tracking works: the screen you look at gets priority");
        }
        let ray = eyes.unwrap_or_else(|| peek::gaze(&hmd));
        self.settle(looked_at(ray, screens), Instant::now())
    }

    fn settle(&mut self, seen: Option<u32>, now: Instant) -> Option<u32> {
        let Some(id) = seen.filter(|&id| Some(id) != self.current) else {
            self.candidate = None;
            return None;
        };
        match self.candidate {
            Some((c, since)) if c == id => {
                if now - since < DWELL {
                    return None;
                }
                self.candidate = None;
                self.current = Some(id);
                Some(id)
            }
            _ => {
                self.candidate = Some((id, now));
                None
            }
        }
    }
}

/// `frame-display eyes`: print what eye tracking says for 10 s.
pub fn probe() -> Result<()> {
    let vr = Vr::init_overlay()?;
    let eyes = Eyes::start()?;
    let places: Vec<_> = crate::layout::Layouts::load()
        .screens
        .into_values()
        .enumerate()
        .map(|(i, p)| (i as u32, p))
        .collect();
    let (mut tracked, n) = (0, 200);
    for i in 0..n {
        let ray = vr
            .hmd_pose()
            .and_then(|h| Some((eyes.ray(&h)?, peek::gaze(&h).1)));
        tracked += ray.is_some() as u32;
        if i % 10 == 9 {
            match ray {
                Some((r, head)) => {
                    let c: f32 = (0..3).map(|k| r.1[k] * head[k]).sum();
                    println!(
                        "eyes {:.0}° from straight ahead; saved screen looked at: {:?}",
                        c.clamp(-1.0, 1.0).acos().to_degrees(),
                        looked_at(r, &places)
                    );
                }
                None => println!("eyes not tracked"),
            }
        }
        std::thread::sleep(EVERY);
    }
    println!("tracked {tracked} of {n} times");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focus() -> Focus {
        Focus {
            eyes: None,
            checked: Instant::now(),
            candidate: None,
            current: None,
            using_eyes: false,
        }
    }

    #[test]
    fn glances_dont_switch() {
        let (mut f, t) = (focus(), Instant::now());
        let ms = Duration::from_millis;
        assert_eq!(f.settle(Some(1), t), None);
        assert_eq!(f.settle(Some(1), t + ms(150)), Some(1));
        assert_eq!(f.settle(Some(1), t + ms(200)), None); // reported once
        assert_eq!(f.settle(Some(2), t + ms(250)), None);
        assert_eq!(f.settle(Some(1), t + ms(300)), None); // back again: a glance
        assert_eq!(f.settle(Some(2), t + ms(500)), None);
        assert_eq!(f.settle(None, t + ms(550)), None); // looking at none keeps the last
        assert_eq!(f.current, Some(1));
        assert_eq!(f.settle(Some(2), t + ms(600)), None);
        assert_eq!(f.settle(Some(2), t + ms(750)), Some(2));
    }

    #[test]
    fn eyes_turn_with_the_head() {
        // head at (1, 2, 3), turned 90° left: its forward (-Z) is the room's -X
        let hmd = sys::HmdMatrix34_t {
            m: [
                [0.0, 0.0, 1.0, 1.0],
                [0.0, 1.0, 0.0, 2.0],
                [-1.0, 0.0, 0.0, 3.0],
            ],
        };
        assert_eq!(
            in_room(&hmd, [0.0, 0.0, -1.0]),
            ([1.0, 2.0, 3.0], [-1.0, 0.0, 0.0])
        );
        assert_eq!(in_room(&hmd, [0.0, 0.0, -1.0]), peek::gaze(&hmd));
    }
}
