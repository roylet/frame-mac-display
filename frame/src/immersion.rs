//! Full immersion: Room View stays on, and a box of six overlays around you hides the room
//! except through your peek zones, which become windows to the real desk (keyboard, mouse,
//! hands) in SteamVR's own colour passthrough. Everywhere else shows a look: a sky, space, a
//! grid world… (all drawn procedurally).
//!
//! Each face is a side-by-side stereo overlay drawn on the GPU (shaders/surround.frag): for each
//! eye, a pixel is see-through where the line from that eye to it passes through a zone, so the
//! holes line up with the zones in 3D. Faces are redrawn only when something changes: the zones,
//! the look, or (for faces with a hole on them) your eyes moving.

use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use crate::gpu::{Gpu, Job, Painter, SURROUND_FRAG};
use crate::layout::Placement;
use crate::openvr::{OverlayHandle, Vr, sys::HmdMatrix34_t};

/// Half the box's size, metres: far enough that the sky barely moves as you lean.
const R: f32 = 10.0;
/// Pixels per eye along a face's edge (each face's texture is twice as wide: two eyes).
const PX: u32 = 1024;
/// The holes' soft inner edge, metres.
const FEATHER_M: f32 = 0.012;
/// At most this many zones get holes (the shader's push constants hold four).
pub const MAX_ZONES: usize = 4;
/// Eyes moving less than this don't redraw the holes.
const EYE_EPS_M: f32 = 0.0005;
/// At most one hole redraw this often (about the display's rate).
const MIN_REPAINT: Duration = Duration::from_millis(8);
/// Holes are drawn for where your eyes will be when the compositor shows them: about three
/// frames from now (drawn without waiting, handed over on the next pass, then the
/// compositor's own frame).
const PREDICT_S: f32 = 0.034;
/// Moving this far from the box's centre moves the box.
const RECENTRE_M: f32 = 1.0;
/// The looks, in the order the menu shows them (the shader's numbering: keep in step with
/// surround.frag).
pub const LOOKS: [&str; 9] = [
    "Night sky",
    "Daylight",
    "Sunset",
    "Aurora",
    "Deep space",
    "Synthwave",
    "Ocean",
    "Studio",
    "Void",
];

/// The six faces: (outward direction, the face's "up").
const FACES: [([f32; 3], [f32; 3]); 6] = [
    ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
    ([0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
    ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    ([-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    ([0.0, 1.0, 0.0], [0.0, 0.0, -1.0]),
    ([0.0, -1.0, 0.0], [0.0, 0.0, -1.0]),
];

type V3 = [f32; 3];

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale(a: V3, k: f32) -> V3 {
    [a[0] * k, a[1] * k, a[2] * k]
}
fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn len(a: V3) -> f32 {
    dot(a, a).sqrt()
}

/// A face's frame: (centre offset from the box's centre, right, up, towards you).
fn face_axes(k: usize) -> (V3, V3, V3, V3) {
    let (n, up) = FACES[k];
    let z = scale(n, -1.0);
    let y = up;
    let x = cross(y, z);
    (scale(n, R), x, y, z)
}

/// A zone as the shader takes it: centre, half width vector, half height vector.
fn zone_vectors(p: &Placement) -> [V3; 3] {
    let r = p.rotation();
    let col = |i: usize| [r[0][i], r[1][i], r[2][i]];
    [
        p.pos,
        scale(col(0), p.width_m / 2.0),
        scale(col(1), p.height_m() / 2.0),
    ]
}

/// Which face the line from `eye` through `point` leaves the box by.
fn exit_face(centre: V3, eye: V3, point: V3) -> Option<usize> {
    let d = sub(point, eye);
    let o = sub(eye, centre);
    let mut best: Option<(f32, usize)> = None;
    for (k, (n, _)) in FACES.iter().enumerate() {
        let dn = dot(d, *n);
        if dn <= 1e-6 {
            continue;
        }
        let t = (R - dot(o, *n)) / dn;
        if t > 0.0 && best.is_none_or(|(bt, _)| t < bt) {
            best = Some((t, k));
        }
    }
    best.map(|(_, k)| k)
}

pub struct Immersion {
    painter: Painter,
    overlays: [OverlayHandle; 6],
    centre: V3,
    shown: bool,
    /// What the faces' looks (bases) were last drawn for: the look and the box's centre; and
    /// the zones the holes were last cut for.
    base_for: Option<(usize, V3)>,
    holes_for: Option<Vec<[V3; 3]>>,
    /// The faces move to the new centre when the drawing for it is handed over.
    place_pending: bool,
    /// When the drawing under way started (for the stats).
    submitted_at: Instant,
    drawn_eyes: [V3; 2],
    hole_faces: [bool; 6],
    painted_at: Instant,
    eye_offsets: [V3; 2],
    offsets_at: Instant,
    warned_zones: bool,
    /// Redraws, total and longest milliseconds, since `stats_at` (logged every 5 s).
    stats: (u32, f32, f32),
    stats_at: Instant,
}

impl Immersion {
    pub fn new(vr: &Vr, gpu: &Gpu) -> Result<Self> {
        let painter = Painter::new(gpu, PX * 2, PX, PX, 6, SURROUND_FRAG, 240)?;
        let mut overlays = [0; 6];
        for (k, h) in overlays.iter_mut().enumerate() {
            *h = vr.create_overlay(
                &format!("frame-mac-display.surround.{k}"),
                &format!("Full immersion {k}"),
            )?;
            vr.set_side_by_side(*h, true)?;
            vr.set_sort_order(*h, 0);
            vr.set_width(*h, 2.0 * R)?;
        }
        info!("full immersion: on");
        Ok(Immersion {
            painter,
            overlays,
            centre: [0.0; 3],
            shown: false,
            base_for: None,
            holes_for: None,
            place_pending: false,
            submitted_at: Instant::now(),
            drawn_eyes: [[f32::MAX; 3]; 2],
            hole_faces: [false; 6],
            painted_at: Instant::now() - Duration::from_secs(1),
            eye_offsets: vr.eye_offsets(),
            offsets_at: Instant::now(),
            warned_zones: false,
            stats: (0, 0.0, 0.0),
            stats_at: Instant::now(),
        })
    }

    fn place_faces(&self, vr: &Vr) {
        for (k, &h) in self.overlays.iter().enumerate() {
            let (off, x, y, z) = face_axes(k);
            let c = add(self.centre, off);
            let m = HmdMatrix34_t {
                m: [0, 1, 2].map(|i| [x[i], y[i], z[i], c[i]]),
            };
            let _ = vr.set_transform(h, &m);
        }
    }

    /// Keep the faces up to date (never waits for the GPU). `zones`: the active session's
    /// peek zones.
    pub fn tick(
        &mut self,
        vr: &Vr,
        gpu: &Gpu,
        zones: &[Placement],
        look: usize,
    ) -> Result<()> {
        // hand over what's finished
        if let Some(done) = self.painter.poll(gpu)? {
            if self.place_pending {
                self.place_faces(vr);
                self.place_pending = false;
            }
            for (k, mut tex) in done {
                vr.set_texture_vulkan(self.overlays[k], &mut tex)?;
            }
            if !self.shown {
                for &h in &self.overlays {
                    let _ = vr.show(h);
                }
                self.shown = true;
            }
            let ms = self.submitted_at.elapsed().as_secs_f32() * 1000.0;
            self.stats.0 += 1;
            self.stats.1 += ms;
            self.stats.2 = self.stats.2.max(ms);
            if self.stats_at.elapsed() > Duration::from_secs(5) {
                let (n, sum, max) = self.stats;
                info!(
                    "full immersion: {:.0} redraws/s, {:.1} ms to draw (max {:.1})",
                    n as f32 / self.stats_at.elapsed().as_secs_f32(),
                    sum / n.max(1) as f32,
                    max
                );
                (self.stats, self.stats_at) = ((0, 0.0, 0.0), Instant::now());
            }
        }
        if self.painter.busy() {
            return Ok(());
        }
        let look = look.min(LOOKS.len() - 1);
        let Some(hmd) = vr.hmd_pose_at(PREDICT_S) else {
            return Ok(());
        };
        if self.offsets_at.elapsed() > Duration::from_secs(2) {
            self.eye_offsets = vr.eye_offsets(); // the lens spacing can change
            self.offsets_at = Instant::now();
        }
        let head = [hmd.m[0][3], hmd.m[1][3], hmd.m[2][3]];
        let eyes = self.eye_offsets.map(|o| {
            [0, 1, 2].map(|i| head[i] + (0..3).map(|k| hmd.m[i][k] * o[k]).sum::<f32>())
        });
        if self.base_for.is_none() || len(sub(head, self.centre)) > RECENTRE_M {
            self.centre = head;
            self.place_pending = true;
        }
        if zones.len() > MAX_ZONES && !self.warned_zones {
            warn!("full immersion: only the first {MAX_ZONES} zones get holes");
            self.warned_zones = true;
        }
        let zv: Vec<[V3; 3]> = zones.iter().take(MAX_ZONES).map(zone_vectors).collect();
        // the looks: drawn again only for a new look or a new centre (the costly part)
        let bases = self.base_for != Some((look, self.centre));
        let all = bases || self.holes_for.as_ref() != Some(&zv);
        // faces a hole falls on, for either eye
        let mut holes = [false; 6];
        for z in &zv {
            let [c, hx, hy] = *z;
            for e in eyes {
                for (a, b) in [
                    (0.0, 0.0),
                    (-1.0, -1.0),
                    (1.0, -1.0),
                    (-1.0, 1.0),
                    (1.0, 1.0),
                    (0.0, -1.0),
                    (0.0, 1.0),
                    (-1.0, 0.0),
                    (1.0, 0.0),
                ] {
                    let p = add(c, add(scale(hx, a), scale(hy, b)));
                    if let Some(k) = exit_face(self.centre, e, p) {
                        holes[k] = true;
                    }
                }
            }
        }
        let moved = (0..2).any(|i| len(sub(eyes[i], self.drawn_eyes[i])) > EYE_EPS_M);
        let due = self.painted_at.elapsed() >= MIN_REPAINT;
        let faces: Vec<usize> = (0..6)
            .filter(|&k| all || (moved && due && (holes[k] || self.hole_faces[k])))
            .collect();
        if faces.is_empty() {
            return Ok(());
        }
        let base_push: Vec<Vec<u8>> = if bases {
            (0..6).map(|k| self.push(k, &eyes, &zv, look, 0.0)).collect()
        } else {
            Vec::new()
        };
        let out_push: Vec<Vec<u8>> = faces
            .iter()
            .map(|&k| self.push(k, &eyes, &zv, look, 1.0))
            .collect();
        let mut jobs: Vec<Job> = base_push
            .iter()
            .enumerate()
            .map(|(k, p)| Job::Base(k, p))
            .collect();
        jobs.extend(faces.iter().zip(&out_push).map(|(&k, p)| Job::Out(k, p)));
        self.painter.submit(gpu, &jobs)?;
        self.submitted_at = Instant::now();
        self.base_for = Some((look, self.centre));
        self.holes_for = Some(zv);
        self.drawn_eyes = eyes;
        self.hole_faces = holes;
        self.painted_at = Instant::now();
        Ok(())
    }

    /// `mode`: 0 the face's look (its base), 1 what's shown (the base with the holes).
    fn push(&self, k: usize, eyes: &[V3; 2], zv: &[[V3; 3]], look: usize, mode: f32) -> Vec<u8> {
        let (off, x, y, _) = face_axes(k);
        let fc = add(self.centre, off);
        let mut f = [0f32; 60];
        let mut put = |i: usize, v: V3, w: f32| {
            f[i * 4..i * 4 + 3].copy_from_slice(&v);
            f[i * 4 + 3] = w;
        };
        put(0, fc, zv.len() as f32);
        put(1, scale(x, R), FEATHER_M);
        put(2, scale(y, R), look as f32);
        put(3, eyes[0], 0.0);
        put(4, eyes[1], 0.0);
        put(5, self.centre, mode);
        for (i, z) in zv.iter().enumerate() {
            for (j, v) in z.iter().enumerate() {
                f[24 + i * 9 + j * 3..24 + i * 9 + j * 3 + 3].copy_from_slice(v);
            }
        }
        f.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    pub fn destroy(self, vr: &Vr, gpu: &Gpu) {
        for h in self.overlays {
            vr.destroy_overlay(h);
        }
        self.painter.destroy(gpu);
        info!("full immersion: off");
    }
}
