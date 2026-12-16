//! Full immersion: Room View stays on, and a box of six overlays around you hides the room
//! except through your peek zones, which become windows to the real desk (keyboard, mouse,
//! hands) in SteamVR's own colour passthrough. Everywhere else shows a sky, or your own 360°
//! picture (`~/Pictures/frame-surround.jpg` or `.png`, equirectangular).
//!
//! Each face is a side-by-side stereo overlay drawn on the GPU (shaders/surround.frag): for each
//! eye, a pixel is see-through where the line from that eye to it passes through a zone, so the
//! holes line up with the zones in 3D. Faces are redrawn only when something changes: the zones,
//! the theme, the picture, or (for faces with a hole on them) your eyes moving.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use tracing::{info, warn};

use crate::gpu::{Gpu, Painter, SURROUND_FRAG};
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
/// Holes are drawn for where your eyes will be when the compositor shows them: about two
/// frames from now (paint, hand over, then the compositor's own frame).
const PREDICT_S: f32 = 0.028;
/// Moving this far from the box's centre moves the box.
const RECENTRE_M: f32 = 1.0;
/// The looks, in the order the menu shows them (the shader's numbering: keep in step with
/// surround.frag). The last is your own picture.
pub const LOOKS: [&str; 10] = [
    "Night sky",
    "Daylight",
    "Sunset",
    "Aurora",
    "Deep space",
    "Synthwave",
    "Ocean",
    "Studio",
    "Void",
    "My picture",
];
pub const PICTURE: usize = LOOKS.len() - 1;
/// Where your own picture goes.
pub const PICTURE_NAMES: [&str; 3] = ["frame-surround.jpg", "frame-surround.jpeg", "frame-surround.png"];
/// Pictures are scaled down to this width (equirectangular: height is half).
const PICTURE_MAX_W: u32 = 4096;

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

enum PictureMsg {
    Loaded(PathBuf, SystemTime, Vec<u8>, u32, u32),
    Failed(PathBuf, SystemTime, String),
}

pub struct Immersion {
    painter: Painter,
    overlays: [OverlayHandle; 6],
    centre: V3,
    shown: bool,
    /// What the faces were last drawn for.
    drawn_for: Option<(Vec<[V3; 3]>, usize, bool)>,
    drawn_eyes: [V3; 2],
    hole_faces: [bool; 6],
    painted_at: Instant,
    eye_offsets: [V3; 2],
    offsets_at: Instant,
    /// Your picture: the file shown (and its time), a load under way, the last problem.
    picture: Option<(PathBuf, SystemTime)>,
    picture_rx: Option<Receiver<PictureMsg>>,
    picture_checked: Instant,
    problem: Option<String>,
    warned_zones: bool,
    /// Redraws, total and longest milliseconds, since `stats_at` (logged every 5 s).
    stats: (u32, f32, f32),
    stats_at: Instant,
}

impl Immersion {
    pub fn new(vr: &Vr, gpu: &Gpu) -> Result<Self> {
        let painter = Painter::new(gpu, PX * 2, PX, 6, SURROUND_FRAG, 240)?;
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
            drawn_for: None,
            drawn_eyes: [[f32::MAX; 3]; 2],
            hole_faces: [false; 6],
            painted_at: Instant::now() - Duration::from_secs(1),
            eye_offsets: vr.eye_offsets(),
            offsets_at: Instant::now(),
            picture: None,
            picture_rx: None,
            picture_checked: Instant::now() - Duration::from_secs(60),
            problem: None,
            warned_zones: false,
            stats: (0, 0.0, 0.0),
            stats_at: Instant::now(),
        })
    }

    /// Why your picture isn't shown, for the menu.
    pub fn problem(&self) -> Option<String> {
        self.problem.clone()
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

    /// Look for your picture now and then, and load it on a thread of its own.
    fn check_picture(&mut self, gpu: &Gpu, want: bool) {
        if let Some(rx) = &self.picture_rx {
            match rx.try_recv() {
                Ok(PictureMsg::Loaded(path, mtime, rgba, w, h)) => {
                    self.picture_rx = None;
                    match self.painter.set_picture(gpu, &rgba, w, h) {
                        Ok(()) => {
                            info!("full immersion: picture {} ({w}x{h})", path.display());
                            self.picture = Some((path, mtime));
                            self.problem = None;
                            self.drawn_for = None;
                        }
                        Err(e) => self.problem = Some(format!("Couldn't use the picture: {e:#}")),
                    }
                }
                Ok(PictureMsg::Failed(path, mtime, e)) => {
                    self.picture_rx = None;
                    warn!("full immersion: {}: {e}", path.display());
                    self.picture = Some((path, mtime)); // don't retry until it changes
                    self.problem = Some(format!("Couldn't read the picture: {e}"));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.picture_rx = None,
            }
            return;
        }
        if !want || self.picture_checked.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.picture_checked = Instant::now();
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("Pictures");
        let found = PICTURE_NAMES.iter().map(|n| dir.join(n)).find_map(|p| {
            let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            Some((p, t))
        });
        let Some((path, mtime)) = found else {
            self.problem = Some("No picture: put one at ~/Pictures/frame-surround.jpg".into());
            return;
        };
        if self.picture.as_ref() == Some(&(path.clone(), mtime)) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.picture_rx = Some(rx);
        let _ = std::thread::Builder::new()
            .name("surround-picture".into())
            .spawn(move || {
                let msg = match load_picture(&path) {
                    Ok((rgba, w, h)) => PictureMsg::Loaded(path, mtime, rgba, w, h),
                    Err(e) => PictureMsg::Failed(path, mtime, format!("{e:#}")),
                };
                let _ = tx.send(msg);
            });
    }

    /// Keep the faces up to date. `zones`: the active session's peek zones.
    pub fn tick(
        &mut self,
        vr: &Vr,
        gpu: &Gpu,
        zones: &[Placement],
        look: usize,
    ) -> Result<()> {
        let look = look.min(PICTURE);
        let use_picture = look == PICTURE;
        self.check_picture(gpu, use_picture);
        if !use_picture {
            self.problem = None;
        }
        let picture = use_picture && self.picture.is_some() && self.problem.is_none();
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
        let mut all = !self.shown;
        if !self.shown || len(sub(head, self.centre)) > RECENTRE_M {
            self.centre = head;
            self.place_faces(vr);
            all = true;
        }
        if zones.len() > MAX_ZONES && !self.warned_zones {
            warn!("full immersion: only the first {MAX_ZONES} zones get holes");
            self.warned_zones = true;
        }
        let zv: Vec<[V3; 3]> = zones.iter().take(MAX_ZONES).map(zone_vectors).collect();
        // no picture yet (or it failed): night sky meanwhile
        let look = if use_picture && !picture { 0 } else { look };
        let key = (zv.clone(), look, picture);
        if self.drawn_for.as_ref() != Some(&key) {
            all = true;
        }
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
        let pushes: Vec<Vec<u8>> = faces
            .iter()
            .map(|&k| self.push(k, &eyes, &zv, look))
            .collect();
        let jobs: Vec<(usize, &[u8])> = faces
            .iter()
            .zip(&pushes)
            .map(|(&k, p)| (k, p.as_slice()))
            .collect();
        let t0 = Instant::now();
        let mut textures = self.painter.paint(gpu, &jobs)?;
        let ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.stats.0 += 1;
        self.stats.1 += ms;
        self.stats.2 = self.stats.2.max(ms);
        if self.stats_at.elapsed() > Duration::from_secs(5) {
            let (n, sum, max) = self.stats;
            info!(
                "full immersion: {:.0} redraws/s, {:.1} ms each (max {:.1})",
                n as f32 / self.stats_at.elapsed().as_secs_f32(),
                sum / n.max(1) as f32,
                max
            );
            (self.stats, self.stats_at) = ((0, 0.0, 0.0), Instant::now());
        }
        for (&k, tex) in faces.iter().zip(textures.iter_mut()) {
            vr.set_texture_vulkan(self.overlays[k], tex)?;
        }
        if !self.shown {
            for &h in &self.overlays {
                let _ = vr.show(h);
            }
            self.shown = true;
        }
        self.drawn_for = Some(key);
        self.drawn_eyes = eyes;
        self.hole_faces = holes;
        self.painted_at = Instant::now();
        Ok(())
    }

    fn push(&self, k: usize, eyes: &[V3; 2], zv: &[[V3; 3]], look: usize) -> Vec<u8> {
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
        put(5, self.centre, 0.0);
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

/// Decode a picture to RGBA, at most PICTURE_MAX_W wide.
fn load_picture(path: &std::path::Path) -> Result<(Vec<u8>, u32, u32)> {
    let img = image::open(path)?;
    let img = if img.width() > PICTURE_MAX_W {
        let h = (img.height() as u64 * PICTURE_MAX_W as u64 / img.width() as u64) as u32;
        img.resize_exact(PICTURE_MAX_W, h.max(1), image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((rgba.into_raw(), w, h))
}
