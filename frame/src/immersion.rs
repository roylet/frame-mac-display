//! Full immersion: Room View stays on, and a box of six overlays around you hides the room
//! except through your peek zones, which become windows to the real desk (keyboard, mouse,
//! hands) in SteamVR's own colour passthrough. Everywhere else shows a look: a sky, space, a
//! grid world… (drawn procedurally), or a 360° photo (`PHOTOS`, built in: see
//! assets/panoramas/README.md).
//!
//! Each face is a side-by-side stereo overlay drawn on the GPU (shaders/surround.frag): for each
//! eye, a pixel is see-through where the line from that eye to it passes through a zone, so the
//! holes line up with the zones in 3D. Faces are redrawn only when something changes: the zones,
//! the look, or (for faces with a hole on them) your eyes moving.

use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use crate::gpu::{Gpu, Job, Painter, SURROUND_FRAG, Staged};
use crate::layout::Placement;
use crate::openvr::{OverlayHandle, Vr, sys::HmdMatrix34_t};

/// Half the box's size, metres: far enough that the sky barely moves as you lean.
const R: f32 = 10.0;
/// Pixels per eye along a face's edge (each face's texture is twice as wide: two eyes).
const PX: u32 = 2048;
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
pub const LOOKS: [&str; 14] = [
    "Night sky",
    "Daylight",
    "Sunset",
    "Aurora",
    "Deep space",
    "Synthwave",
    "Ocean",
    "Studio",
    "Void",
    "Beach",
    "Alpine meadow",
    "Venice sunset",
    "Shanghai night",
    "Milky Way",
];
/// The first photo look: looks from here on are `PHOTOS`, in order.
pub const FIRST_PHOTO: usize = 9;
/// The look shown while a photo is still loading (or if it can't be): Void.
const FALLBACK: usize = 8;

/// A built-in 360° photo: equirectangular JPEG, and the fraction of a turn (to the left) that
/// brings its best view to the image's centre.
struct Photo {
    jpeg: &'static [u8],
    turn: f32,
}

/// The photo looks' pictures (Poly Haven, CC0; NASA SVS), in `LOOKS` order from `FIRST_PHOTO`.
const PHOTOS: [Photo; 5] = [
    Photo {
        jpeg: include_bytes!("../assets/panoramas/spiaggia_di_mondello.jpg"),
        turn: 0.0,
    },
    Photo {
        jpeg: include_bytes!("../assets/panoramas/alps_field.jpg"),
        turn: 0.0,
    },
    Photo {
        jpeg: include_bytes!("../assets/panoramas/venice_sunset.jpg"),
        turn: 0.0,
    },
    Photo {
        jpeg: include_bytes!("../assets/panoramas/shanghai_bund.jpg"),
        turn: 0.12,
    },
    Photo {
        jpeg: include_bytes!("../assets/panoramas/nasa_starmap_2020.jpg"),
        turn: 0.0,
    },
];

/// A decoded photo: width, height, RGBA.
type Decoded = (u32, u32, Vec<u8>);

fn decode(jpeg: &[u8]) -> Result<Decoded> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(16384)
        .set_max_height(16384);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(jpeg), opts);
    let rgba = dec
        .decode()
        .map_err(|e| anyhow::anyhow!("decoding a photo: {e:?}"))?;
    let (w, h) = dec
        .dimensions()
        .ok_or_else(|| anyhow::anyhow!("a photo without a size"))?;
    anyhow::ensure!(rgba.len() == w * h * 4, "a photo decoded to the wrong size");
    Ok((w as u32, h as u32, rgba))
}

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

/// The shader's push constants for face `k` of the box around `centre` (see surround.frag).
/// `turn`: a photo look's turn.
fn push_constants(
    centre: V3,
    k: usize,
    eyes: &[V3; 2],
    zv: &[[V3; 3]],
    look: usize,
    mode: f32,
    turn: f32,
) -> Vec<u8> {
    let (off, x, y, _) = face_axes(k);
    let fc = add(centre, off);
    let mut f = [0f32; 60];
    let mut put = |i: usize, v: V3, w: f32| {
        f[i * 4..i * 4 + 3].copy_from_slice(&v);
        f[i * 4 + 3] = w;
    };
    put(0, fc, zv.len() as f32);
    put(1, scale(x, R), FEATHER_M);
    put(2, scale(y, R), look as f32);
    put(3, eyes[0], turn);
    put(4, eyes[1], 0.0);
    put(5, centre, mode);
    for (i, z) in zv.iter().enumerate() {
        for (j, v) in z.iter().enumerate() {
            f[24 + i * 9 + j * 3..24 + i * 9 + j * 3 + 3].copy_from_slice(v);
        }
    }
    f.iter().flat_map(|v| v.to_ne_bytes()).collect()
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
    /// The photo look in the painter's panorama, and its turn (the photo's own, plus where you
    /// faced when it was picked: it opens with its best view ahead of you).
    photo: Option<(usize, f32)>,
    /// A photo being decoded (off the main loop: about a tenth of a second).
    loading: Option<(usize, JoinHandle<Result<Staged>>)>,
    /// Photo looks that couldn't be loaded (shown as `FALLBACK`; not tried again).
    broken: Vec<usize>,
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
            photo: None,
            loading: None,
            broken: Vec::new(),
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
        let Some(hmd) = vr.hmd_pose_at(PREDICT_S) else {
            return Ok(());
        };
        let look = self.photo_look(look.min(LOOKS.len() - 1), gpu, &hmd);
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

    /// The look to draw for `look`: itself, once a photo look's picture is in the painter;
    /// until then what's already shown (or `FALLBACK`), while it decodes in the background.
    /// Call only while the painter isn't busy.
    fn photo_look(&mut self, look: usize, gpu: &Gpu, hmd: &HmdMatrix34_t) -> usize {
        let shown = self.base_for.map_or(FALLBACK, |(l, _)| l);
        if look < FIRST_PHOTO || self.photo.is_some_and(|(l, _)| l == look) {
            return look;
        }
        if self.broken.contains(&look) {
            return FALLBACK;
        }
        match self.loading.take() {
            Some((l, job)) if l == look => {
                if !job.is_finished() {
                    self.loading = Some((l, job));
                    return shown;
                }
                let decoded = job
                    .join()
                    .map_err(|_| anyhow::anyhow!("the photo decoder panicked"))
                    .and_then(|r| r);
                let started = Instant::now();
                match decoded.and_then(|staged| {
                    let size = (staged.width, staged.height);
                    self.painter.set_panorama(gpu, staged)?;
                    Ok(size)
                }) {
                    Ok((w, h)) => {
                        // ahead of you: the forward direction is the pose's -Z column
                        let f = [-hmd.m[0][2], -hmd.m[2][2]];
                        let facing = f[0].atan2(-f[1]) / std::f32::consts::TAU;
                        let turn = PHOTOS[look - FIRST_PHOTO].turn - facing;
                        self.photo = Some((look, turn));
                        info!(
                            "full immersion: photo \"{}\" ({w}x{h}) in {:.0} ms",
                            LOOKS[look],
                            started.elapsed().as_secs_f32() * 1000.0
                        );
                        look
                    }
                    Err(e) => {
                        warn!("full immersion: no photo for \"{}\": {e:#}", LOOKS[look]);
                        self.broken.push(look);
                        FALLBACK
                    }
                }
            }
            // nothing (or another photo) loading: start this one (one that was loading
            // finishes on its own and is dropped)
            _ => {
                // decoded and staged for the GPU off the main loop (an 8K photo is 128 MB)
                let jpeg = PHOTOS[look - FIRST_PHOTO].jpeg;
                let stager = gpu.stager();
                let job = std::thread::spawn(move || {
                    let (w, h, rgba) = decode(jpeg)?;
                    stager.stage(w, h, &rgba)
                });
                self.loading = Some((look, job));
                shown
            }
        }
    }

    /// `mode`: 0 the face's look (its base), 1 what's shown (the base with the holes).
    fn push(&self, k: usize, eyes: &[V3; 2], zv: &[[V3; 3]], look: usize, mode: f32) -> Vec<u8> {
        let turn = match self.photo {
            Some((l, t)) if l == look => t,
            _ => 0.0,
        };
        push_constants(self.centre, k, eyes, zv, look, mode, turn)
    }

    pub fn destroy(self, vr: &Vr, gpu: &Gpu) {
        for h in self.overlays {
            vr.destroy_overlay(h);
        }
        // a photo still loading holds GPU memory: let it finish and free it while the GPU is here
        if let Some((_, job)) = self.loading {
            let _ = job.join();
        }
        self.painter.destroy(gpu);
        info!("full immersion: off");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_photo_decodes() {
        assert_eq!(FIRST_PHOTO + PHOTOS.len(), LOOKS.len());
        for (i, p) in PHOTOS.iter().enumerate() {
            let (w, h, rgba) = decode(p.jpeg).unwrap();
            assert_eq!((w, h), (8192, 4096), "{}", LOOKS[FIRST_PHOTO + i]);
            assert_eq!(rgba.len(), (w * h * 4) as usize);
            assert!(rgba.chunks(4).all(|px| px[3] == 255));
        }
    }

    /// How long the surround takes on the GPU at full size (needs Vulkan, so not run by
    /// default): drawing the look into all six faces (when it changes) and the frequent redraw
    /// as your head moves, the faces with a peek-zone hole. Redraws come at most every
    /// MIN_REPAINT, so they must take well under that.
    #[test]
    #[ignore = "needs a Vulkan GPU"]
    fn full_size_draw_time() {
        let gpu = Gpu::new(&[], |_| Vec::new()).unwrap();
        let mut painter = Painter::new(&gpu, PX * 2, PX, PX, 6, SURROUND_FRAG, 240).unwrap();
        let (w, h, rgba) = decode(PHOTOS[0].jpeg).unwrap();
        painter.set_panorama(&gpu, gpu.stager().stage(w, h, &rgba).unwrap()).unwrap();
        let eyes = [[-0.03, 1.6, 0.0], [0.03, 1.6, 0.0]];
        let zone = Placement {
            pos: [0.0, 0.8, -0.5],
            yaw: 0.0,
            width_m: 0.5,
            curvature: 0.0,
            pitch: 0.6,
            aspect: 1.6,
        };
        let zv = [zone_vectors(&zone)];
        let look = FIRST_PHOTO;
        let mut run = |jobs: &[Job]| {
            let t = Instant::now();
            painter.submit(&gpu, jobs).unwrap();
            while painter.poll(&gpu).unwrap().is_none() {
                std::thread::yield_now();
            }
            t.elapsed()
        };
        let base: Vec<Vec<u8>> = (0..6)
            .map(|k| push_constants([0.0, 1.6, 0.0], k, &eyes, &zv, look, 0.0, 0.0))
            .collect();
        let jobs: Vec<Job> = base.iter().enumerate().map(|(k, b)| Job::Base(k, b)).collect();
        let first = run(&jobs); // with the panorama copy
        let again = run(&jobs);
        let out: Vec<Vec<u8>> = (0..6)
            .map(|k| push_constants([0.0, 1.6, 0.0], k, &eyes, &zv, look, 1.0, 0.0))
            .collect();
        let all: Vec<Job> = out.iter().enumerate().map(|(k, o)| Job::Out(k, o)).collect();
        let six = (0..10).map(|_| run(&all)).min().unwrap();
        let one = (0..10).map(|_| run(&all[..1])).min().unwrap();
        let two = (0..10).map(|_| run(&all[..2])).min().unwrap();
        eprintln!(
            "PX {PX}: photo into 6 faces {first:?} (first, with the copy) / {again:?}; \
             shown faces: 6 {six:?}, 2 {two:?}, 1 {one:?}"
        );
        assert!(two < MIN_REPAINT, "redrawing two faces takes {two:?}");
        std::mem::forget(gpu); // (see photo_faces_draw)
    }

    /// Draws every face of each photo look on the GPU (needs Vulkan, so not run by default):
    /// they're opaque, and the faces meet without a seam. With FACES_PPM=prefix it writes each
    /// look as an unfolded box (prefix.<look>.ppm: left eye's half of each face).
    #[test]
    #[ignore = "needs a Vulkan GPU"]
    fn photo_faces_draw() {
        let gpu = Gpu::new(&[], |_| Vec::new()).unwrap();
        let px = 256u32;
        let mut painter = Painter::new(&gpu, px * 2, px, px, 6, SURROUND_FRAG, 240).unwrap();
        let eyes = [[-0.03, 0.0, 0.0], [0.03, 0.0, 0.0]];
        for (i, p) in PHOTOS.iter().enumerate() {
            let look = FIRST_PHOTO + i;
            let t0 = Instant::now();
            let (w, h, rgba) = decode(p.jpeg).unwrap();
            let staged = gpu.stager().stage(w, h, &rgba).unwrap();
            let t1 = Instant::now();
            painter.set_panorama(&gpu, staged).unwrap();
            eprintln!(
                "{}: decoded in {:?}, uploaded in {:?}",
                LOOKS[look],
                t1 - t0,
                t1.elapsed()
            );
            let base: Vec<Vec<u8>> = (0..6)
                .map(|k| push_constants([0.0; 3], k, &eyes, &[], look, 0.0, p.turn))
                .collect();
            let out: Vec<Vec<u8>> = (0..6)
                .map(|k| push_constants([0.0; 3], k, &eyes, &[], look, 1.0, p.turn))
                .collect();
            let mut jobs: Vec<Job> = base
                .iter()
                .enumerate()
                .map(|(k, b)| Job::Base(k, b))
                .collect();
            jobs.extend(out.iter().enumerate().map(|(k, o)| Job::Out(k, o)));
            painter.submit(&gpu, &jobs).unwrap();
            let done = loop {
                if let Some(d) = painter.poll(&gpu).unwrap() {
                    break d;
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            let faces: Vec<Vec<u8>> = done
                .iter()
                .map(|(_, t)| painter.read_back(&gpu, t.m_nImage).unwrap())
                .collect();
            let at = |k: usize, x: u32, y: u32| {
                let o = ((y * px * 2 + x) * 4) as usize;
                [0, 1, 2].map(|c| faces[k][o + c] as i32)
            };
            for f in &faces {
                assert!(f.chunks(4).all(|p| p[3] == 255), "{}: see-through", LOOKS[look]);
            }
            // ahead (0) and right (2) share an edge: ahead's right column, right's left column
            let diff: i32 = (0..px)
                .map(|y| {
                    let (a, b) = (at(0, px - 1, y), at(2, 0, y));
                    (0..3).map(|c| (a[c] - b[c]).abs()).sum::<i32>()
                })
                .sum::<i32>()
                / px as i32;
            assert!(diff < 40, "{}: seam between faces ({diff})", LOOKS[look]);
            if let Ok(prefix) = std::env::var("FACES_PPM") {
                // unfolded: up above ahead; left, ahead, right, behind; down below ahead
                let (cw, ch) = (px * 4, px * 3);
                let mut img = vec![40u8; (cw * ch * 3) as usize];
                for (k, (cx, cy)) in [(1, 1), (3, 1), (2, 1), (0, 1), (1, 0), (1, 2)]
                    .into_iter()
                    .enumerate()
                {
                    for y in 0..px {
                        for x in 0..px {
                            let o = (((cy * px + y) * cw + cx * px + x) * 3) as usize;
                            img[o..o + 3].copy_from_slice(&at(k, x, y).map(|v| v as u8));
                        }
                    }
                }
                let mut ppm = format!("P6\n{cw} {ch}\n255\n").into_bytes();
                ppm.extend(img);
                std::fs::write(format!("{prefix}.{look}.ppm"), ppm).unwrap();
            }
        }
        painter.destroy(&gpu);
        // not dropped: unloading the driver on a test thread crashes the thread's exit
        std::mem::forget(gpu);
    }
}
