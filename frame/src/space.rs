//! SteamVR's play spaces: which one you're in, and where it is now.
//!
//! SteamVR gives every play space you set up an id (its "universe"), and switches to it when
//! the headset recognises the place. Until then, and anywhere you haven't set one up, it uses
//! a throwaway id with a 1 × 1 m square for a boundary: that counts as no space here.
//!
//! Raw tracking coordinates (`openvr::ROOM`, where the screens live) start afresh whenever
//! tracking does, e.g. after the headset slept. What stays put in the real room is the
//! boundary you drew, so a session linked to a space remembers its corners along with the
//! screens: where the corners are now says how far everything has to move (`fit`).
//!
//! Read-only: this app never changes a play space.

use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::layout::Placement;
use crate::openvr::{Vr, sys::HmdMatrix34_t};

/// SteamVR's id while it isn't tracking (standby, starting up).
const DUMMY_ID: u64 = 424242;
/// Corners this far from where they were (metres) have moved.
const MOVED_M: f32 = 0.005;
/// A fit leaving the corners further off than this (RMS, metres) isn't the same boundary.
const SAME_BOUNDARY_M: f32 = 0.10;
/// A space counts as entered once it has been the same for this long.
const ENTER_AFTER: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(250);
/// This far over the boundary (metres) is out of the space (leaning over it isn't).
const OUTSIDE_M: f32 = 0.25;

type P3 = [f32; 3];

/// A play space, and its boundary's corners on the floor in raw (room) space.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Space {
    pub id: u64,
    pub corners: Vec<P3>,
}

/// Is this the 1 × 1 m square SteamVR makes up where no play space is set up?
fn made_up(standing: &[P3]) -> bool {
    standing.len() == 4
        && standing
            .iter()
            .all(|c| (c[0].abs() - 0.5).abs() < 0.01 && (c[2].abs() - 0.5).abs() < 0.01)
}

/// Standing-space points in raw space, given the raw → standing pose.
fn to_raw(raw_to_standing: &HmdMatrix34_t, points: &[P3]) -> Vec<P3> {
    let m = &raw_to_standing.m;
    points
        .iter()
        .map(|p| {
            let d = [0, 1, 2].map(|i| p[i] - m[i][3]);
            [0, 1, 2].map(|i| (0..3).map(|k| m[k][i] * d[k]).sum())
        })
        .collect()
}

impl Space {
    /// The play space SteamVR has recognised (None: none, or not yet).
    pub fn read(vr: &Vr) -> Option<Space> {
        let id = vr.universe_id()?;
        if id == 0 || id == DUMMY_ID {
            return None;
        }
        vr.hmd_pose()?;
        let standing = vr.live_bounds();
        if standing.len() < 3 || made_up(&standing) {
            return None;
        }
        Some(Space {
            id,
            corners: to_raw(&vr.raw_to_standing(), &standing),
        })
    }

    /// The same space, its boundary where it was (within a few millimetres)?
    fn unmoved(&self, o: &Space) -> bool {
        self.id == o.id
            && self.corners.len() == o.corners.len()
            && self
                .corners
                .iter()
                .zip(&o.corners)
                .all(|(a, b)| (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>() < MOVED_M.powi(2))
    }

    /// How far outside the boundary a point is, on the floor (0: inside).
    pub fn outside_by(&self, p: P3) -> f32 {
        let n = self.corners.len();
        let (mut inside, mut nearest) = (false, f32::MAX);
        for i in 0..n {
            let (a, b) = (self.corners[i], self.corners[(i + 1) % n]);
            if (a[2] > p[2]) != (b[2] > p[2])
                && p[0] < (b[0] - a[0]) * (p[2] - a[2]) / (b[2] - a[2]) + a[0]
            {
                inside = !inside;
            }
            let (dx, dz) = (b[0] - a[0], b[2] - a[2]);
            let t = (((p[0] - a[0]) * dx + (p[2] - a[2]) * dz) / (dx * dx + dz * dz).max(1e-9))
                .clamp(0.0, 1.0);
            nearest = nearest.min((p[0] - a[0] - dx * t).hypot(p[2] - a[2] - dz * t));
        }
        if inside { 0.0 } else { nearest }
    }
}

/// A move of everything in a space: a turn about the vertical axis, then a shift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shift {
    yaw: f32,
    from: P3,
    to: P3,
}

impl Shift {
    pub fn point(&self, p: P3) -> P3 {
        let (s, c) = self.yaw.sin_cos();
        let d = [0, 1, 2].map(|i| p[i] - self.from[i]);
        [
            self.to[0] + d[0] * c + d[2] * s,
            self.to[1] + d[1],
            self.to[2] - d[0] * s + d[2] * c,
        ]
    }

    pub fn place(&self, p: &mut Placement) {
        p.pos = self.point(p.pos);
        p.yaw += self.yaw;
    }
}

/// The move that takes a boundary's corners from `a` to `b` (least squares; gravity is known,
/// so it only turns about the vertical). None: not the same boundary (it was drawn again).
pub fn fit(a: &[P3], b: &[P3]) -> Option<Shift> {
    if a.len() != b.len() || a.len() < 3 {
        return None;
    }
    let mean = |v: &[P3]| [0, 1, 2].map(|i| v.iter().map(|p| p[i]).sum::<f32>() / v.len() as f32);
    let (from, to) = (mean(a), mean(b));
    let (mut sin, mut cos) = (0.0, 0.0);
    for (p, q) in a.iter().zip(b) {
        let (px, pz) = (p[0] - from[0], p[2] - from[2]);
        let (qx, qz) = (q[0] - to[0], q[2] - to[2]);
        sin += qx * pz - qz * px;
        cos += qx * px + qz * pz;
    }
    let shift = Shift {
        yaw: sin.atan2(cos),
        from,
        to,
    };
    let off: f32 = a
        .iter()
        .zip(b)
        .map(|(p, q)| {
            let r = shift.point(*p);
            (0..3).map(|i| (r[i] - q[i]).powi(2)).sum::<f32>()
        })
        .sum();
    ((off / a.len() as f32).sqrt() < SAME_BOUNDARY_M).then_some(shift)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// In a play space (another one, or the same again).
    Entered,
    /// Still in it, but its raw coordinates moved (SteamVR corrected its tracking).
    Moved,
    /// SteamVR doesn't know the place (any more).
    Left,
}

/// Follows which play space you're in, ignoring passing readings.
pub struct Watch {
    pub here: Option<Space>,
    /// A reading that differs from `here`, and since when it has held.
    next: Option<(Space, Instant)>,
    polled: Instant,
}

impl Watch {
    pub fn new() -> Self {
        Watch {
            here: None,
            next: None,
            polled: Instant::now() - POLL,
        }
    }

    /// Ask SteamVR, a few times a second.
    pub fn poll(&mut self, vr: &Vr) -> Option<Change> {
        if self.polled.elapsed() < POLL {
            return None;
        }
        self.polled = Instant::now();
        self.update(Space::read(vr), Instant::now())
    }

    fn update(&mut self, seen: Option<Space>, now: Instant) -> Option<Change> {
        let Some(seen) = seen else {
            self.next = None;
            return self.here.take().map(|_| Change::Left);
        };
        if self.here.as_ref().is_some_and(|h| h.unmoved(&seen)) {
            self.next = None;
            return None;
        }
        let since = match &self.next {
            Some((s, t)) if s.unmoved(&seen) => *t,
            _ => {
                self.next = Some((seen, now));
                return None;
            }
        };
        // (a move in the same space only has to show twice in a row)
        let same = self.here.as_ref().is_some_and(|h| h.id == seen.id);
        if !same && now.duration_since(since) < ENTER_AFTER {
            return None;
        }
        self.next = None;
        self.here = Some(seen);
        Some(if same { Change::Moved } else { Change::Entered })
    }
}

/// Out of the play space: once you step over its boundary, until you're back inside. Out there
/// everything hides (the menu shows beside Steam when you open it), unless you ask for more.
#[derive(Default)]
pub struct Outing {
    pub out: bool,
    /// Asked for out there: the screens, Full immersion.
    screens: bool,
    immersion: bool,
}

impl Outing {
    /// `outside`: how far outside the boundary you are. None: no play space to go by (then
    /// it stays as it is: tracking drops out for a moment, or you've walked well away).
    pub fn update(&mut self, outside: Option<f32>) {
        match outside {
            Some(d) if d <= 0.0 => *self = Outing::default(),
            Some(d) if d > OUTSIDE_M => self.out = true,
            _ => {}
        }
    }

    /// The screens and zones are hidden.
    pub fn hides_screens(&self) -> bool {
        self.out && !self.screens
    }

    /// Full immersion shows the real room.
    pub fn shows_room(&self) -> bool {
        self.out && !self.immersion
    }

    pub fn bring_screens(&mut self) {
        self.screens = true;
    }

    pub fn immerse(&mut self) {
        self.immersion = true;
    }
}

/// Play spaces SteamVR replaced by one drawn over them: (old, new) universe ids, oldest first.
/// SteamVR gives a redrawn boundary a new id and says so only in its tracker's log
/// ("Discarded the persistent world OLD. Reason: It conflicts with the newly accepted full
/// Chaperone bounds of universe NEW").
pub fn redraws() -> Vec<(u64, u64)> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let dir = std::path::Path::new(&home).join(".local/share/Steam/logs");
    let mut logs = tracker_logs(&dir);
    // (named by date and time: in order)
    logs.sort();
    let mut out = Vec::new();
    for log in logs.iter().rev().take(40).rev() {
        if let Ok(text) = std::fs::read_to_string(log) {
            out.extend(parse_redraws(&text));
        }
    }
    out
}

/// The tracker's logs: `XRService-<date>/XRService-<time>.log` under Steam's log folder.
fn tracker_logs(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let named = |p: &std::path::Path| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("XRService-"))
    };
    let Ok(days) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for d in days.flatten().map(|d| d.path()).filter(|p| named(p)) {
        if let Ok(files) = std::fs::read_dir(&d) {
            out.extend(
                files
                    .flatten()
                    .map(|f| f.path())
                    .filter(|p| named(p) && p.extension().is_some_and(|e| e == "log")),
            );
        }
    }
    out
}

fn parse_redraws(text: &str) -> Vec<(u64, u64)> {
    const OLD: &str = "Discarded the persistent world ";
    const NEW: &str = "conflicts with the newly accepted full Chaperone bounds of universe ";
    let num = |s: &str| -> Option<u64> {
        s.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    };
    text.lines()
        .filter_map(|l| {
            let old = num(&l[l.find(OLD)? + OLD.len()..])?;
            let new = num(&l[l.find(NEW)? + NEW.len()..])?;
            Some((old, new))
        })
        .collect()
}

/// The spaces `id` replaced, nearest first (a space redrawn twice: both before it).
pub fn replaced_by(redraws: &[(u64, u64)], id: u64) -> Vec<u64> {
    let mut out = Vec::new();
    let mut cur = id;
    while let Some(&(old, _)) = redraws.iter().rev().find(|(_, new)| *new == cur) {
        if out.contains(&old) || old == id {
            break;
        }
        out.push(old);
        cur = old;
    }
    out
}

/// `frame-display space`: print the play space you're in, as it changes, for 60 s (or
/// PROBE_SECONDS). Read-only.
pub fn probe() -> Result<()> {
    let vr = Vr::init_overlay()?;
    let secs: u64 = std::env::var("PROBE_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let start = Instant::now();
    let mut last: Option<(Option<u64>, Option<Space>)> = None;
    while start.elapsed() < Duration::from_secs(secs) {
        let (id, now) = (vr.universe_id(), Space::read(&vr));
        let changed = match (&last, &now) {
            (Some((i, Some(a))), Some(b)) => *i != id || !a.unmoved(b),
            (Some((i, a)), b) => *i != id || a.is_some() != b.is_some(),
            (None, _) => true,
        };
        if changed {
            let t = start.elapsed().as_secs_f32();
            match &now {
                Some(s) => {
                    let head = vr.hmd_pose().map(|h| [0, 1, 2].map(|i| h.m[i][3]));
                    println!(
                        "{t:5.1}s  play space {}: {} corners, the first at {:.3?}; {:.2?} m outside",
                        s.id,
                        s.corners.len(),
                        s.corners[0],
                        head.map(|h| s.outside_by(h)),
                    );
                    if let Some((_, Some(a))) = &last {
                        println!("        moved by {:.3?}", fit(&a.corners, &s.corners));
                    }
                }
                None => println!("{t:5.1}s  no play space (universe {id:?})"),
            }
            last = Some((id, now));
        }
        vr.poll_quit();
        std::thread::sleep(POLL);
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An L-shaped boundary, turned and moved.
    pub fn space(id: u64, yaw: f32, to: P3) -> Space {
        let s = Shift {
            yaw,
            from: [0.0; 3],
            to,
        };
        Space {
            id,
            corners: [
                [-1.0, 0.0, -1.0],
                [1.0, 0.0, -1.0],
                [1.0, 0.0, 0.2],
                [0.1, 0.0, 0.3],
                [0.0, 0.0, 1.0],
                [-1.0, 0.0, 1.1],
            ]
            .map(|c| s.point(c))
            .to_vec(),
        }
    }

    #[test]
    fn fit_finds_the_move() {
        let a = space(1, 0.3, [0.5, -1.2, 2.0]);
        for yaw in [0.0, 1.0, -2.5, 3.1] {
            let want = Shift {
                yaw,
                from: [0.2, 0.0, 0.4],
                to: [-3.0, 0.1, 1.5],
            };
            let b: Vec<P3> = a.corners.iter().map(|c| want.point(*c)).collect();
            let got = fit(&a.corners, &b).unwrap();
            let mut screen = Placement::new([0.7, 0.1, -0.9], 1.0);
            let w = want.point(screen.pos);
            got.place(&mut screen);
            assert!((0..3).all(|i| (screen.pos[i] - w[i]).abs() < 1e-3));
            assert!((screen.yaw - yaw).sin().abs() < 1e-3);
            // the screen faces the same way relative to the boundary
            let ahead = want.point([0.7 + 0.0, 0.1, -0.9 + 1.0]);
            let f = screen.rotation();
            assert!((screen.pos[0] + f[0][2] - ahead[0]).abs() < 1e-3);
            assert!((screen.pos[2] + f[2][2] - ahead[2]).abs() < 1e-3);
        }
    }

    #[test]
    fn a_boundary_drawn_again_does_not_fit() {
        let a = space(1, 0.0, [0.0; 3]);
        let mut b = a.corners.clone();
        b[2][0] += 0.8;
        assert_eq!(fit(&a.corners, &b), None);
        b.pop();
        assert_eq!(fit(&a.corners, &b), None);
    }

    #[test]
    fn standing_to_raw_undoes_the_pose() {
        // (measured on the Frame)
        let m = HmdMatrix34_t {
            m: [
                [0.29294854, 0.0, -0.9561282, 0.6325448],
                [0.0, 1.0, 0.0, 0.8268783],
                [0.9561282, 0.0, 0.29294854, 0.4841132],
            ],
        };
        let raw = [0.4f32, -0.8, 1.3];
        let standing =
            [0, 1, 2].map(|i| (0..3).map(|k| m.m[i][k] * raw[k]).sum::<f32>() + m.m[i][3]);
        let back = to_raw(&m, &[standing])[0];
        assert!((0..3).all(|i| (back[i] - raw[i]).abs() < 1e-5));
    }

    #[test]
    fn the_made_up_square_is_no_space() {
        let sq = [[-0.5, 0.0, -0.5], [-0.5, 0.0, 0.5], [0.5, 0.0, 0.5], [0.5, 0.0, -0.5]];
        assert!(made_up(&sq));
        assert!(!made_up(&sq.map(|c| [c[0] * 2.0, 0.0, c[2]])));
        assert!(!made_up(&space(1, 0.0, [0.0; 3]).corners));
    }

    #[test]
    fn inside_and_outside() {
        let s = space(1, 0.0, [0.0; 3]);
        assert_eq!(s.outside_by([-0.5, 1.6, 0.5]), 0.0);
        assert!((s.outside_by([1.5, 1.6, -0.5]) - 0.5).abs() < 1e-4);
        assert!(s.outside_by([0.8, 1.6, 0.8]) > 0.3, "in the L's notch");
    }

    #[test]
    fn watch_enters_moves_and_leaves() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let (a, b) = (space(1, 0.0, [0.0; 3]), space(2, 0.0, [0.0; 3]));
        let nudged = space(1, 0.0, [0.03, 0.0, 0.0]);
        let mut w = Watch::new();
        assert_eq!(w.update(Some(a.clone()), at(0)), None);
        assert_eq!(w.update(Some(a.clone()), at(500)), None, "not for long enough");
        assert_eq!(w.update(Some(a.clone()), at(1000)), Some(Change::Entered));
        assert_eq!(w.update(Some(a.clone()), at(1250)), None);
        assert_eq!(w.update(Some(nudged.clone()), at(1500)), None, "once: passing");
        assert_eq!(w.update(Some(nudged.clone()), at(1750)), Some(Change::Moved));
        assert_eq!(w.update(Some(b.clone()), at(2000)), None);
        assert_eq!(w.update(Some(b), at(3000)), Some(Change::Entered));
        assert_eq!(w.update(None, at(3250)), Some(Change::Left));
        assert_eq!(w.update(None, at(3500)), None);
    }

    #[test]
    fn going_out_and_coming_back() {
        let mut o = Outing::default();
        o.update(None);
        assert!(!o.out, "no play space: as before");
        o.update(Some(0.2));
        assert!(!o.out, "only leaning out");
        o.update(Some(0.3));
        assert!(o.hides_screens() && o.shows_room());
        o.update(Some(0.1));
        assert!(o.out, "not back in yet");
        o.update(None);
        assert!(o.out, "walked away");
        o.bring_screens();
        o.update(Some(0.5));
        assert!(!o.hides_screens() && o.shows_room(), "only the screens asked for");
        o.immerse();
        assert!(!o.shows_room());
        o.update(Some(0.0));
        assert!(!o.out);
        o.update(Some(0.3));
        assert!(o.hides_screens() && o.shows_room(), "back in and out again");
    }

    #[test]
    fn redrawn_spaces_from_the_trackers_log() {
        let log = "\
Fri Dec 18 2026 08:40:34.004737 INFO: [Mapper] acceptChaperoneSetupForWorld: Accepting a Chaperone for universe 3845625688205535632
Fri Dec 18 2026 08:40:34.007602 INFO: [PersistentWorldMaintenance] Discarded the persistent world 7908574412884635865. Reason: It conflicts with the newly accepted full Chaperone bounds of universe 3845625688205535632
Thu Dec 17 2026 17:53:43.744811 INFO: [PersistentWorldMaintenance] Discarded the persistent world 8922053531687937417. Reason: Remain within the limit of 1 worlds
Fri Dec 18 2026 09:00:00.000000 INFO: [PersistentWorldMaintenance] Discarded the persistent world 3845625688205535632. Reason: It conflicts with the newly accepted full Chaperone bounds of universe 55
";
        let r = parse_redraws(log);
        assert_eq!(r, vec![(7908574412884635865, 3845625688205535632), (3845625688205535632, 55)]);
        assert_eq!(replaced_by(&r, 55), vec![3845625688205535632, 7908574412884635865]);
        assert_eq!(replaced_by(&r, 7908574412884635865), Vec::<u64>::new());
        // (a loop in a broken log ends)
        assert_eq!(replaced_by(&[(1, 2), (2, 1)], 1), vec![2]);
    }
}
