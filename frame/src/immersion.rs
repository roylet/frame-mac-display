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

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::catalog;
use crate::gpu::{Gpu, Job, Painter, SURROUND_FRAG, SlotSize, Staged};
use crate::layout::Placement;
use crate::openvr::{OverlayHandle, Vr, sys, sys::HmdMatrix34_t};

/// Half the box's size, metres: far enough that the sky barely moves as you lean.
const R: f32 = 10.0;
/// Pixels per eye along a face's edge (each face's texture is twice as wide: two eyes).
const PX: u32 = 2048;
/// Pixels per eye along a window's side (see `Window`): its overlay is twice as wide.
const WINDOW_PX: u32 = 1024;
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

// ---------------------------------------------------------------------------------------------
// Every look: the drawn ones and built-in photos (`LOOKS`), then the downloadable photos
// (`catalog::ENTRIES`), numbered in that order. Grouped into tabs for the menu.

/// The tabs before the catalog's: the drawn looks, the built-in photos.
const OWN_TABS: [&str; 2] = ["Drawn", "Featured"];

pub fn look_count() -> usize {
    LOOKS.len() + catalog::ENTRIES.len()
}

pub fn look_name(i: usize) -> &'static str {
    let i = i.min(look_count() - 1);
    LOOKS
        .get(i)
        .copied()
        .unwrap_or_else(|| catalog::ENTRIES[i - LOOKS.len()].name)
}

pub fn tab_count() -> usize {
    OWN_TABS.len() + catalog::TABS.len()
}

pub fn tab_name(t: usize) -> &'static str {
    OWN_TABS
        .get(t)
        .copied()
        .unwrap_or_else(|| catalog::TABS[(t - OWN_TABS.len()).min(catalog::TABS.len() - 1)])
}

/// The tab look `i` is in.
pub fn look_tab(i: usize) -> usize {
    let i = i.min(look_count() - 1);
    if i < FIRST_PHOTO {
        0
    } else if i < LOOKS.len() {
        1
    } else {
        OWN_TABS.len() + catalog::ENTRIES[i - LOOKS.len()].tab
    }
}

/// The looks in tab `t`, in order.
pub fn tab_looks(t: usize) -> Vec<usize> {
    (0..look_count()).filter(|&i| look_tab(i) == t).collect()
}

/// The size (MB) of look `i`'s download, if it's one that isn't downloaded yet.
pub fn download_mb(i: usize) -> Option<u32> {
    let e = catalog::ENTRIES.get(i.checked_sub(LOOKS.len())?)?;
    let have = downloaded().lock().ok()?.get(i - LOOKS.len()).copied()?;
    (!have).then_some((e.bytes as f32 / 1e6).round().max(1.0) as u32)
}

/// Where downloaded photos are kept.
fn panorama_dir() -> std::path::PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    std::path::PathBuf::from(home).join(".local/share/frame-mac-display/panoramas")
}

fn panorama_path(id: &str) -> std::path::PathBuf {
    panorama_dir().join(format!("{id}.jpg"))
}

/// Which of the catalog's photos are downloaded (looked up once; kept up to date).
fn downloaded() -> &'static std::sync::Mutex<Vec<bool>> {
    static HAVE: std::sync::OnceLock<std::sync::Mutex<Vec<bool>>> = std::sync::OnceLock::new();
    HAVE.get_or_init(|| {
        // downloads cut short last time
        if let Ok(dir) = std::fs::read_dir(panorama_dir()) {
            for e in dir.flatten() {
                if e.file_name().to_string_lossy().contains(".part") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        std::sync::Mutex::new(
            catalog::ENTRIES
                .iter()
                .map(|e| panorama_path(e.id).exists())
                .collect(),
        )
    })
}

/// Downloads catalog photo `n` (into `part`, then its own name) unless it's here already, and
/// returns its JPEG.
fn fetch(n: usize, part: &std::path::Path) -> Result<Vec<u8>> {
    let e = &catalog::ENTRIES[n];
    let path = panorama_path(e.id);
    if !path.exists() {
        std::fs::create_dir_all(panorama_dir())?;
        let out = std::process::Command::new("curl")
            .args(["-fsSL", "--retry", "2", "--connect-timeout", "15"])
            .args(["-A", "frame-display"])
            .arg("-o")
            .arg(part)
            .arg(catalog::url(e.id))
            .output()
            .context("curl")?;
        if !out.status.success() {
            let _ = std::fs::remove_file(part);
            anyhow::bail!(
                "{}",
                String::from_utf8_lossy(&out.stderr)
                    .trim()
                    .trim_start_matches("curl: ")
            );
        }
        let head = std::fs::read(part).map(|b| b.get(..2) == Some(&[0xff, 0xd8][..]))?;
        if !head {
            let _ = std::fs::remove_file(part);
            anyhow::bail!("the download isn't a JPEG");
        }
        std::fs::rename(part, &path)?;
        if let Ok(mut have) = downloaded().lock() {
            have[n] = true;
        }
        info!("full immersion: downloaded \"{}\"", e.name);
    }
    Ok(std::fs::read(&path)?)
}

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

/// `v` turned about the vertical by `a` radians, from ahead (-Z) towards the right (+X): the
/// same turn as the shader's `turned`.
fn turned(v: V3, a: f32) -> V3 {
    let (s, c) = a.sin_cos();
    [v[0] * c - v[2] * s, v[1], v[2] * c + v[0] * s]
}

/// A photo look's own turn (its best view ahead); 0 for the drawn looks.
fn own_turn(look: usize) -> f32 {
    look.checked_sub(FIRST_PHOTO)
        .and_then(|i| PHOTOS.get(i))
        .map_or(0.0, |p| p.turn)
}

/// A turned look is drawn again with its new turn once it has stayed put this long (until
/// then the faces themselves are turned: instant, but only while there are no holes).
const TURN_SETTLE: Duration = Duration::from_millis(250);

/// The laser on the surround (while it can be turned: see `set_grabbable`).
#[derive(Debug, PartialEq)]
pub enum Grab {
    /// The trigger pressed with this controller, and let go.
    Down(u32),
    Up,
    /// The thumbstick pushed sideways (right is positive).
    Stick(f32),
}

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

/// A square drawn on the box: a face, or a window on one (see `Window`). `c` its centre, `x`
/// `y` its right and up directions, `n` outward, `half` its half side (metres), `px` pixels
/// per eye along a side.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Plane {
    c: V3,
    x: V3,
    y: V3,
    n: V3,
    half: f32,
    px: u32,
}

/// Face `k` of the box around `centre`.
fn face_plane(centre: V3, k: usize) -> Plane {
    let (off, x, y, _) = face_axes(k);
    Plane {
        c: add(centre, off),
        x,
        y,
        n: FACES[k].0,
        half: R,
        px: PX,
    }
}

/// A square part of a face that holds holes: its left and top edge and its side, in the
/// face's pixels (one eye's). The face is drawn with it cut out, and a small overlay of its
/// own covers it, drawn with the holes: as you move, only that is drawn again and handed to
/// SteamVR (which copies every texture it's given: a whole face is 32 MB).
type Window = [u32; 3];

/// What a face is cut for its window `w` (both eyes' halves): a little inside the window, so
/// the window's overlay covers the cut's edge, except along the face's own edge, where the
/// holes go on onto the next face (there a strip left in would show the look in the hole).
fn window_cut(w: Window) -> Vec<[u32; 4]> {
    const INSET: u32 = 3;
    let [x, y, s] = w;
    let lo = |a: u32| if a == 0 { 0 } else { a + INSET };
    let hi = |a: u32| if a + s >= PX { PX } else { a + s - INSET };
    let (x0, y0, x1, y1) = (lo(x), lo(y), hi(x), hi(y));
    let (cw, ch) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    vec![[x0, y0, cw, ch], [x0 + PX, y0, cw, ch]]
}

/// The plane of `w` on face `f`, drawn at `WINDOW_PX` a side.
fn window_plane(f: &Plane, w: Window) -> Plane {
    let px = f.px as f32;
    let mid = |a: u32| (a as f32 + w[2] as f32 / 2.0) / px * 2.0 - 1.0;
    let (u, v) = (mid(w[0]), -mid(w[1]));
    Plane {
        c: add(f.c, add(scale(f.x, u * f.half), scale(f.y, v * f.half))),
        half: w[2] as f32 / px * f.half,
        px: WINDOW_PX,
        ..*f
    }
}

/// Where the holes can be on `plane`, in its output's pixels (both eyes side by side): each
/// zone's outline seen from each eye, clipped to what's ahead and projected onto the plane,
/// and the box around that.
fn hole_rects(plane: &Plane, eyes: &[V3; 2], zv: &[[V3; 3]]) -> Vec<[u32; 4]> {
    const PAD: f32 = 3.0; // pixels: the edge's antialiasing, and rounding
    let Plane { c: fc, x, y, n, half, px: side } = *plane;
    let px = side as f32;
    let mut rects = Vec::new();
    for (i, &e) in eyes.iter().enumerate() {
        let x_eye = i as u32 * side;
        for &[c, hx, hy] in zv {
            // the zone's outline (from the eye), clipped to what's ahead towards the plane
            let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
                .map(|(a, b)| sub(add(c, add(scale(hx, a), scale(hy, b))), e));
            const NEAR: f32 = 1e-3;
            let mut poly: Vec<V3> = Vec::new();
            for m in 0..4 {
                let (a, b) = (corners[m], corners[(m + 1) % 4]);
                let (da, db) = (dot(a, n) - NEAR, dot(b, n) - NEAR);
                if da >= 0.0 {
                    poly.push(a);
                }
                if (da >= 0.0) != (db >= 0.0) {
                    poly.push(add(a, scale(sub(b, a), da / (da - db))));
                }
            }
            if poly.is_empty() {
                continue; // the zone isn't towards this plane from this eye
            }
            let mut lo = [f32::MAX; 2];
            let mut hi = [f32::MIN; 2];
            for d in poly {
                let dn = dot(d, n).max(NEAR);
                let p = add(e, scale(d, dot(sub(fc, e), n) / dn));
                let q = sub(p, fc);
                // (clamped: a point nearly beside the eye lands very far out on the plane)
                let (u, v) = (
                    (dot(q, x) / half).clamp(-2.0, 2.0),
                    (dot(q, y) / half).clamp(-2.0, 2.0),
                );
                let (fx, fy) = ((u + 1.0) / 2.0 * px, (1.0 - v) / 2.0 * px);
                lo = [lo[0].min(fx), lo[1].min(fy)];
                hi = [hi[0].max(fx), hi[1].max(fy)];
            }
            let x0 = (lo[0] - PAD).clamp(0.0, px);
            let y0 = (lo[1] - PAD).clamp(0.0, px);
            let x1 = (hi[0] + PAD).clamp(0.0, px);
            let y1 = (hi[1] + PAD).clamp(0.0, px);
            if x1 > x0 && y1 > y0 {
                let (x0, y0) = (x0.floor() as u32, y0.floor() as u32);
                let (x1, y1) = (x1.ceil() as u32, y1.ceil() as u32);
                rects.push([x_eye + x0, y0, x1 - x0, y1 - y0]);
            }
        }
    }
    rects
}

/// The window face `f` needs for these hole rectangles (its `hole_rects`), keeping `now` if it
/// still fits them well: a new one is a whole face drawn again, so it's roomy (the holes move
/// as you lean) and kept until they leave it, or it's far too big for them.
fn window_for(f: &Plane, rects: &[[u32; 4]], now: Option<Window>) -> Option<Window> {
    let side = f.px;
    let mut lo = [u32::MAX; 2];
    let mut hi = [0u32; 2];
    for &[x, y, w, h] in rects {
        let x = x % side; // both eyes on the face's own pixels
        lo = [lo[0].min(x), lo[1].min(y)];
        hi = [hi[0].max((x + w).min(side)), hi[1].max(y + h)];
    }
    if rects.is_empty() {
        return None;
    }
    let need = (hi[0] - lo[0]).max(hi[1] - lo[1]);
    if let Some(w) = now {
        const KEEP: u32 = 4; // pixels inside its edge
        // (no margin needed along the face's own edge: the holes go on onto the next face)
        let (end_x, end_y) = (w[0] + w[2], w[1] + w[2]);
        let fits = (lo[0] >= w[0] + KEEP || w[0] == 0)
            && (lo[1] >= w[1] + KEEP || w[1] == 0)
            && (hi[0] + KEEP <= end_x || end_x == side)
            && (hi[1] + KEEP <= end_y || end_y == side);
        if fits && w[2] <= need * 3 + 512 {
            return Some(w);
        }
    }
    let size = ((need as f32 * 1.6) as u32 + 256).div_ceil(64) * 64;
    let size = size.min(side);
    let centre = [(lo[0] + hi[0]) / 2, (lo[1] + hi[1]) / 2];
    let at = |c: u32| c.saturating_sub(size / 2).min(side - size);
    Some([at(centre[0]), at(centre[1]), size])
}

/// The shader's push constants for face `k` of the box around `centre` (see surround.frag).
/// `turn`: a photo look's turn.
#[cfg(test)]
fn push_constants(
    centre: V3,
    k: usize,
    eyes: &[V3; 2],
    zv: &[[V3; 3]],
    look: usize,
    mode: f32,
    turn: f32,
) -> Vec<u8> {
    plane_push(&face_plane(centre, k), centre, eyes, zv, look, mode, turn)
}

/// The same for any plane (a face or a window on one).
fn plane_push(
    pl: &Plane,
    centre: V3,
    eyes: &[V3; 2],
    zv: &[[V3; 3]],
    look: usize,
    mode: f32,
    turn: f32,
) -> Vec<u8> {
    let mut f = [0f32; 60];
    let mut put = |i: usize, v: V3, w: f32| {
        f[i * 4..i * 4 + 3].copy_from_slice(&v);
        f[i * 4 + 3] = w;
    };
    put(0, pl.c, zv.len() as f32);
    put(1, scale(pl.x, pl.half), FEATHER_M);
    put(2, scale(pl.y, pl.half), look as f32);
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
    /// Slots 0..6 the faces, 6..12 their windows (`Window`).
    painter: Painter,
    overlays: [OverlayHandle; 6],
    /// The windows' overlays, over the faces (sort order 1).
    window_overlays: [OverlayHandle; 6],
    centre: V3,
    shown: bool,
    /// What the faces' looks (bases) were last drawn for: the look and the box's centre; and
    /// the zones the holes were last drawn for.
    base_for: Option<(usize, V3)>,
    holes_for: Option<Vec<[V3; 3]>>,
    /// Each face's window, as drawn (what the faces are cut for), and since when a face's
    /// window has had no holes (it goes after a moment).
    windows: [Option<Window>; 6],
    empty_since: [Option<Instant>; 6],
    /// Handed over with the drawing under way: the box's centre moves, and the windows'
    /// overlays go to these windows (shown or hidden).
    place_pending: bool,
    windows_pending: Option<[Option<Window>; 6]>,
    /// When the drawing under way started (for the stats).
    submitted_at: Instant,
    drawn_eyes: [V3; 2],
    painted_at: Instant,
    eye_offsets: [V3; 2],
    offsets_at: Instant,
    warned_zones: bool,
    /// Redraws, total and longest milliseconds, and faces drawn whole, since `stats_at`
    /// (logged every 5 s).
    stats: (u32, f32, f32, u32),
    stats_at: Instant,
    /// The photo look in the painter's panorama, and its turn (the photo's own, plus where you
    /// faced when it was picked: it opens with its best view ahead of you).
    photo: Option<(usize, f32)>,
    /// A photo being downloaded or decoded (off the main loop), and the file a download is
    /// going into (for its progress).
    loading: Option<(usize, JoinHandle<Result<Staged>>)>,
    loading_part: Option<(std::path::PathBuf, u64)>,
    /// Photo looks that couldn't be loaded (shown as `FALLBACK`): built-in ones aren't tried
    /// again; a download is, after a while (or when picked again).
    broken: Vec<usize>,
    failed: Option<(usize, Instant, String)>,
    /// Turning the look (fractions of a turn): what the faces on show were drawn with, what
    /// the drawing under way is drawn with (None: no new looks in it), what the last looks
    /// asked for were drawn with, and the turn wanted now (and since when).
    turn_shown: f32,
    turn_pending: Option<f32>,
    turn_req: f32,
    want_turn: f32,
    turn_moved: Instant,
    /// The faces' own turn (radians), making up for `want_turn` − `turn_shown`, and the
    /// windows on show (turned with them).
    spin: f32,
    windows_shown: [Option<Window>; 6],
}

/// The painter's slot for face `k`'s window.
const fn window_slot(k: usize) -> usize {
    6 + k
}

impl Immersion {
    pub fn new(vr: &Vr, gpu: &Gpu) -> Result<Self> {
        let face = SlotSize {
            width: PX * 2,
            height: PX,
            base_px: PX,
        };
        let window = SlotSize {
            width: WINDOW_PX * 2,
            height: WINDOW_PX,
            base_px: WINDOW_PX,
        };
        let sizes: Vec<SlotSize> = [face; 6].into_iter().chain([window; 6]).collect();
        let painter = Painter::new(gpu, &sizes, SURROUND_FRAG, 240)?;
        let mut overlays = [0; 6];
        let mut window_overlays = [0; 6];
        for k in 0..6 {
            let h = vr.create_overlay(
                &format!("frame-mac-display.surround.{k}"),
                &format!("Full immersion {k}"),
            )?;
            vr.set_side_by_side(h, true)?;
            vr.set_sort_order(h, 0);
            vr.set_width(h, 2.0 * R)?;
            overlays[k] = h;
            let w = vr.create_overlay(
                &format!("frame-mac-display.surround.window.{k}"),
                &format!("Full immersion window {k}"),
            )?;
            vr.set_side_by_side(w, true)?;
            vr.set_sort_order(w, 1); // over the faces, under everything else (2 and up)
            window_overlays[k] = w;
        }
        info!("full immersion: on");
        Ok(Immersion {
            painter,
            overlays,
            window_overlays,
            centre: [0.0; 3],
            shown: false,
            base_for: None,
            holes_for: None,
            windows: [None; 6],
            empty_since: [None; 6],
            place_pending: false,
            windows_pending: None,
            submitted_at: Instant::now(),
            drawn_eyes: [[f32::MAX; 3]; 2],
            painted_at: Instant::now() - Duration::from_secs(1),
            eye_offsets: vr.eye_offsets(),
            offsets_at: Instant::now(),
            warned_zones: false,
            stats: (0, 0.0, 0.0, 0),
            stats_at: Instant::now(),
            photo: None,
            loading: None,
            loading_part: None,
            broken: Vec::new(),
            failed: None,
            turn_shown: 0.0,
            turn_pending: None,
            turn_req: 0.0,
            want_turn: 0.0,
            turn_moved: Instant::now(),
            spin: 0.0,
            windows_shown: [None; 6],
        })
    }

    /// Open up to the real room (Room View stays on behind it): everything hidden until the
    /// next `tick`, which draws it all afresh around you.
    pub fn open(&mut self, vr: &Vr) {
        for &h in self.overlays.iter().chain(&self.window_overlays) {
            vr.hide(h);
        }
        self.shown = false;
        self.base_for = None;
    }

    /// A direction on the box as shown: turned the other way to `spin` (so the look on it
    /// turns by `spin`).
    fn spun(&self, v: V3) -> V3 {
        turned(v, -self.spin)
    }

    fn place_faces(&self, vr: &Vr) {
        for (k, &h) in self.overlays.iter().enumerate() {
            let (off, x, y, z) = face_axes(k);
            let (off, x, y, z) = (self.spun(off), self.spun(x), self.spun(y), self.spun(z));
            let c = add(self.centre, off);
            let m = HmdMatrix34_t {
                m: [0, 1, 2].map(|i| [x[i], y[i], z[i], c[i]]),
            };
            let _ = vr.set_transform(h, &m);
        }
    }

    /// Put the windows' overlays where `windows` says (on the box as it is now).
    fn place_windows(&self, vr: &Vr, windows: &[Option<Window>; 6]) {
        for (k, w) in windows.iter().enumerate() {
            let h = self.window_overlays[k];
            let Some(w) = *w else {
                vr.hide(h);
                continue;
            };
            let f = face_plane(self.centre, k);
            let p = window_plane(&f, w);
            let (_, x, y, z) = face_axes(k);
            let (x, y, z) = (self.spun(x), self.spun(y), self.spun(z));
            let c = add(self.centre, self.spun(sub(p.c, self.centre)));
            let m = HmdMatrix34_t {
                m: [0, 1, 2].map(|i| [x[i], y[i], z[i], c[i]]),
            };
            let _ = vr.set_transform(h, &m);
            let _ = vr.set_width(h, 2.0 * p.half);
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
        user_turn: Option<f32>,
    ) -> Result<()> {
        // hand over what's finished: faces, windows and where they go, all at once
        if let Some(done) = self.painter.poll(gpu)? {
            // new looks: drawn with their turn, the faces no longer need turning for it
            let turned_now = if let Some(t) = self.turn_pending.take() {
                self.turn_shown = t;
                self.spin = (self.want_turn - t) * std::f32::consts::TAU;
                true
            } else {
                false
            };
            if self.place_pending || turned_now {
                self.place_faces(vr);
                self.place_pending = false;
            }
            let windows = self.windows_pending.take();
            if let Some(w) = &windows {
                self.windows_shown = *w;
                self.place_windows(vr, w);
            } else if turned_now {
                let w = self.windows_shown;
                self.place_windows(vr, &w);
            }
            for (slot, mut tex) in done {
                let h = if slot < 6 {
                    self.overlays[slot]
                } else {
                    self.window_overlays[slot - 6]
                };
                vr.set_texture_vulkan(h, &mut tex)?;
            }
            if let Some(w) = windows {
                for (k, w) in w.iter().enumerate() {
                    if w.is_some() {
                        let _ = vr.show(self.window_overlays[k]);
                    }
                }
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
                let (n, sum, max, whole) = self.stats;
                info!(
                    "full immersion: {:.0} redraws/s, {:.1} ms to draw (max {:.1}), {whole} \
                     faces drawn whole",
                    n as f32 / self.stats_at.elapsed().as_secs_f32(),
                    sum / n.max(1) as f32,
                    max
                );
                (self.stats, self.stats_at) = ((0, 0.0, 0.0, 0), Instant::now());
            }
        }
        // the look being turned: the faces turn at once (no drawing), between drawings of it
        if let Some((shown, _)) = self.base_for {
            let want = self.turn_of(shown, user_turn);
            if want != self.want_turn {
                self.want_turn = want;
                self.turn_moved = Instant::now();
            }
            let spin = (want - self.turn_shown) * std::f32::consts::TAU;
            if self.turn_pending.is_none() && (spin - self.spin).abs() > 1e-5 {
                self.spin = spin;
                self.place_faces(vr);
                let w = self.windows_shown;
                self.place_windows(vr, &w);
            }
        }
        if self.painter.busy() {
            return Ok(());
        }
        let Some(hmd) = vr.hmd_pose_at(PREDICT_S) else {
            return Ok(());
        };
        let look = self.photo_look(look.min(look_count() - 1), gpu, &hmd);
        if self.offsets_at.elapsed() > Duration::from_secs(2) {
            self.eye_offsets = vr.eye_offsets(); // the lens spacing can change
            self.offsets_at = Instant::now();
        }
        let head = [hmd.m[0][3], hmd.m[1][3], hmd.m[2][3]];
        let eyes = self.eye_offsets.map(|o| {
            [0, 1, 2].map(|i| head[i] + (0..3).map(|k| hmd.m[i][k] * o[k]).sum::<f32>())
        });
        let mut centre = self.centre;
        if self.base_for.is_none() || len(sub(head, self.centre)) > RECENTRE_M {
            centre = head;
        }
        if zones.len() > MAX_ZONES && !self.warned_zones {
            warn!("full immersion: only the first {MAX_ZONES} zones get holes");
            self.warned_zones = true;
        }
        let zv: Vec<[V3; 3]> = zones.iter().take(MAX_ZONES).map(zone_vectors).collect();
        // the looks: drawn again only for a new look or a new centre (the costly part)
        let turn = self.turn_of(look, user_turn);
        let turn_due = turn != self.turn_req && self.turn_moved.elapsed() >= TURN_SETTLE;
        let bases = self.base_for != Some((look, centre)) || turn_due;
        let zones_changed = self.holes_for.as_ref() != Some(&zv);
        let moved = (0..2).any(|i| len(sub(eyes[i], self.drawn_eyes[i])) > EYE_EPS_M);
        let due = self.painted_at.elapsed() >= MIN_REPAINT;
        if !bases && !zones_changed && !(moved && due) {
            return Ok(());
        }
        // where the holes are now, and the windows they need (a face's window stays a moment
        // after its holes leave it, so one crossing an edge doesn't redraw faces back and forth)
        let mut windows = self.windows;
        for (k, win) in windows.iter_mut().enumerate() {
            let f = face_plane(centre, k);
            let now = if bases { None } else { *win };
            match window_for(&f, &hole_rects(&f, &eyes, &zv), now) {
                Some(w) => {
                    *win = Some(w);
                    self.empty_since[k] = None;
                }
                None if win.is_some() => {
                    let t = *self.empty_since[k].get_or_insert(Instant::now());
                    if t.elapsed() > Duration::from_secs(1) || zv.is_empty() {
                        *win = None;
                        self.empty_since[k] = None;
                    }
                }
                None => {}
            }
        }
        let new_windows = windows != self.windows;
        // (slot, kind, push constants, rectangles to cut)
        type Planned = (usize, u8, Vec<u8>, Vec<[u32; 4]>);
        const BASE: u8 = 0;
        const CUT: u8 = 1;
        const OUT: u8 = 2;
        let mut jobs_push: Vec<Planned> = Vec::new();
        for k in 0..6 {
            let f = face_plane(centre, k);
            if bases {
                jobs_push.push((k, BASE, plane_push(&f, centre, &eyes, &[], look, 0.0, turn), Vec::new()));
            }
            if bases || windows[k] != self.windows[k] {
                // the face: its look, cut where its window goes (a little inside it, so the
                // window's overlay covers the cut's edge)
                let cut: Vec<[u32; 4]> = windows[k].map(window_cut).unwrap_or_default();
                jobs_push.push((k, CUT, plane_push(&f, centre, &eyes, &[], look, 1.0, turn), cut));
            }
            if let Some(w) = windows[k] {
                let wp = window_plane(&f, w);
                if bases || windows[k] != self.windows[k] {
                    jobs_push.push((window_slot(k), BASE, plane_push(&wp, centre, &eyes, &[], look, 0.0, turn), Vec::new()));
                }
                jobs_push.push((window_slot(k), OUT, plane_push(&wp, centre, &eyes, &zv, look, 1.0, turn), Vec::new()));
            }
        }
        if jobs_push.is_empty() {
            // nothing on screen changes (no holes, nothing new)
            self.drawn_eyes = eyes;
            self.holes_for = Some(zv);
            return Ok(());
        }
        let jobs: Vec<Job> = jobs_push
            .iter()
            .map(|(slot, kind, push, rects)| match *kind {
                BASE => Job::Base(*slot, push),
                CUT => Job::Cut(*slot, push, rects),
                _ => Job::Out(*slot, push),
            })
            .collect();
        self.painter.submit(gpu, &jobs)?;
        self.stats.3 += jobs_push.iter().filter(|j| j.1 == CUT).count() as u32;
        self.submitted_at = Instant::now();
        if centre != self.centre {
            self.centre = centre;
            self.place_pending = true;
        }
        if new_windows || bases || self.windows_pending.is_none() {
            self.windows_pending = Some(windows);
        }
        self.windows = windows;
        self.base_for = Some((look, centre));
        if bases {
            self.turn_req = turn;
            self.turn_pending = Some(turn);
        }
        self.holes_for = Some(zv);
        self.drawn_eyes = eyes;
        self.painted_at = Instant::now();
        Ok(())
    }

    /// The turn to draw `look` with: its own plus the one you gave it (`user`), or by default
    /// its own plus where you faced when it was picked (photos) or none (drawn looks).
    fn turn_of(&self, look: usize, user: Option<f32>) -> f32 {
        match user {
            Some(u) => own_turn(look) + u,
            None => self.turn(look),
        }
    }

    /// The turn you'd give `look` to see it as it is now (where turning it starts from).
    pub fn turn_now(&self, look: usize) -> f32 {
        self.turn(look) - own_turn(look)
    }

    /// Let the laser grab the surround (to turn it: see `grabs`), or pass through it.
    pub fn set_grabbable(&self, vr: &Vr, on: bool) {
        for &h in &self.overlays {
            if on {
                if let Err(e) = vr.enable_mouse(h, 1.0, 1.0) {
                    warn!("full immersion: can't grab the surround: {e:#}");
                }
            } else {
                vr.disable_mouse(h);
            }
        }
    }

    /// What the laser did on the surround since last time.
    pub fn grabs(&self, vr: &Vr) -> Vec<Grab> {
        let mut out = Vec::new();
        for &h in &self.overlays {
            while let Some(ev) = vr.poll_overlay_event(h) {
                let t = ev.eventType;
                if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                    out.push(Grab::Down(ev.trackedDeviceIndex));
                } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp {
                    out.push(Grab::Up);
                } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth {
                    out.push(Grab::Stick(unsafe { ev.data.scroll }.xdelta));
                }
            }
        }
        out
    }

    /// A photo look's turn (0 for the drawn looks).
    fn turn(&self, look: usize) -> f32 {
        match self.photo {
            Some((l, t)) if l == look => t,
            _ => 0.0,
        }
    }

    /// The look to draw for `look`: itself, once a photo look's picture is in the painter;
    /// until then what's already shown (or `FALLBACK`), while it downloads (the first time)
    /// and decodes in the background. Call only while the painter isn't busy.
    fn photo_look(&mut self, look: usize, gpu: &Gpu, hmd: &HmdMatrix34_t) -> usize {
        let shown = self.base_for.map_or(FALLBACK, |(l, _)| l);
        if look < FIRST_PHOTO || self.photo.is_some_and(|(l, _)| l == look) {
            return look;
        }
        if self.broken.contains(&look) {
            return FALLBACK;
        }
        match &self.failed {
            // a failed download: tried again after a while
            Some((l, t, _)) if *l == look && t.elapsed() < Duration::from_secs(30) => {
                return FALLBACK;
            }
            Some((l, _, _)) if *l != look => self.failed = None,
            _ => {}
        }
        match self.loading.take() {
            Some((l, job)) if l == look => {
                if !job.is_finished() {
                    self.loading = Some((l, job));
                    return shown;
                }
                self.loading_part = None;
                let loaded = job
                    .join()
                    .map_err(|_| anyhow::anyhow!("the photo loader panicked"))
                    .and_then(|r| r);
                let started = Instant::now();
                match loaded.and_then(|staged| {
                    let size = (staged.width, staged.height);
                    self.painter.set_panorama(gpu, staged)?;
                    Ok(size)
                }) {
                    Ok((w, h)) => {
                        // ahead of you: the forward direction is the pose's -Z column
                        let f = [-hmd.m[0][2], -hmd.m[2][2]];
                        let facing = f[0].atan2(-f[1]) / std::f32::consts::TAU;
                        self.photo = Some((look, own_turn(look) - facing));
                        self.failed = None;
                        info!(
                            "full immersion: photo \"{}\" ({w}x{h}) in {:.0} ms",
                            look_name(look),
                            started.elapsed().as_secs_f32() * 1000.0
                        );
                        look
                    }
                    Err(e) => {
                        warn!("full immersion: no photo for \"{}\": {e:#}", look_name(look));
                        if look < LOOKS.len() {
                            self.broken.push(look);
                        } else {
                            self.failed = Some((look, Instant::now(), format!("{e:#}")));
                        }
                        FALLBACK
                    }
                }
            }
            // nothing (or another photo) loading: start this one (one that was loading
            // finishes on its own: a download is kept, the picture dropped)
            _ => {
                // downloaded (the first time), decoded and staged for the GPU off the main loop
                // (an 8K photo is 128 MB)
                let stager = gpu.stager();
                static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let job = if let Some(p) = PHOTOS.get(look - FIRST_PHOTO) {
                    self.loading_part = None;
                    let jpeg = p.jpeg;
                    std::thread::spawn(move || {
                        let (w, h, rgba) = decode(jpeg)?;
                        stager.stage(w, h, &rgba)
                    })
                } else {
                    let n = look - LOOKS.len();
                    let part = panorama_dir().join(format!(
                        "{}.jpg.part{}",
                        catalog::ENTRIES[n].id,
                        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    ));
                    self.loading_part = Some((part.clone(), catalog::ENTRIES[n].bytes));
                    std::thread::spawn(move || {
                        let jpeg = fetch(n, &part)?;
                        let (w, h, rgba) = decode(&jpeg)?;
                        stager.stage(w, h, &rgba)
                    })
                };
                self.loading = Some((look, job));
                shown
            }
        }
    }

    /// What the menu says about the look being loaded: a download's progress, or why it
    /// couldn't be had.
    pub fn status(&self) -> Option<String> {
        if let Some((l, _)) = &self.loading {
            let name = look_name(*l);
            if let Some((part, bytes)) = &self.loading_part {
                let got = std::fs::metadata(part).map_or(0, |m| m.len());
                if got > 0 || !panorama_path(catalog::ENTRIES[*l - LOOKS.len()].id).exists() {
                    let pct = (got * 100 / (*bytes).max(1)).min(99);
                    return Some(format!(
                        "Downloading {name}: {pct}% of {} MB",
                        (*bytes as f32 / 1e6).round().max(1.0)
                    ));
                }
            }
            return Some(format!("Loading {name}…"));
        }
        self.failed
            .as_ref()
            .map(|(l, _, e)| format!("Couldn't download {}: {e}", look_name(*l)))
    }

    pub fn destroy(self, vr: &Vr, gpu: &Gpu) {
        for h in self.overlays.into_iter().chain(self.window_overlays) {
            vr.destroy_overlay(h);
        }
        // a photo still loading: if it's done, free it now; otherwise it finishes on its own
        // (a download is kept) and drops its picture (the GPU outlives immersion)
        if let Some((_, job)) = self.loading
            && job.is_finished()
        {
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
    fn turning_goes_right_like_the_shader() {
        // ahead (-Z) turned a quarter turn faces right (+X), as surround.frag's turned()
        let q = std::f32::consts::FRAC_PI_2;
        let v = turned([0.0, 0.0, -1.0], q);
        assert!((v[0] - 1.0).abs() < 1e-6 && v[2].abs() < 1e-6, "{v:?}");
        // and back again
        let b = turned(v, -q);
        assert!((b[2] + 1.0).abs() < 1e-6 && b[0].abs() < 1e-6, "{b:?}");
        assert_eq!(own_turn(0), 0.0);
    }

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
    fn windows_stay_while_holes_move_inside() {
        let f = face_plane([0.0; 3], 0);
        // holes in the middle, then a little to the side: the same window
        let w = window_for(&f, &[[900, 900, 200, 100]], None).unwrap();
        assert_eq!(window_for(&f, &[[960, 930, 200, 100]], Some(w)), Some(w));
        // holes against the face's edge (going on to the next face): kept as they move
        let e = window_for(&f, &[[0, 900, 300, 100]], None).unwrap();
        assert_eq!(e[0], 0);
        assert_eq!(window_for(&f, &[[0, 920, 320, 100]], Some(e)), Some(e));
        // and the right eye's rectangles count on the face's own pixels
        assert_eq!(window_for(&f, &[[PX + 960, 930, 200, 100]], Some(w)), Some(w));
        // out of it: a new one
        assert_ne!(window_for(&f, &[[1700, 1700, 200, 100]], Some(w)), Some(w));
        // none: no window
        assert_eq!(window_for(&f, &[], Some(w)), None);
    }

    #[test]
    fn cuts_reach_the_face_edge() {
        // inside the face: 3 px in from the window's edge
        assert_eq!(window_cut([100, 200, 512])[0], [103, 203, 506, 506]);
        // against the left and bottom edges: all the way to them
        assert_eq!(window_cut([0, PX - 512, 512])[0], [0, PX - 509, 509, 509]);
        // the whole face
        assert_eq!(window_cut([0, 0, PX]), vec![[0, 0, PX, PX], [PX, 0, PX, PX]]);
    }

    /// The surround at full size on the GPU (needs Vulkan, so not run by default): how long
    /// a new look takes, and the frequent redraw as you move (only the windows); and a
    /// window's drawing is exactly what the whole face shows there, holes and all.
    #[test]
    #[ignore = "needs a Vulkan GPU"]
    fn windows_draw_like_faces() {
        let gpu = Gpu::new(&[], |_| Vec::new()).unwrap();
        let face = SlotSize {
            width: PX * 2,
            height: PX,
            base_px: PX,
        };
        let win = SlotSize {
            width: WINDOW_PX * 2,
            height: WINDOW_PX,
            base_px: WINDOW_PX,
        };
        let sizes: Vec<SlotSize> = [face; 6].into_iter().chain([win; 6]).collect();
        let mut painter = Painter::new(&gpu, &sizes, SURROUND_FRAG, 240).unwrap();
        let (w, h, rgba) = decode(PHOTOS[0].jpeg).unwrap();
        painter.set_panorama(&gpu, gpu.stager().stage(w, h, &rgba).unwrap()).unwrap();
        let centre = [0.0, 1.6, 0.0];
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
        let run = |painter: &mut Painter, jobs: &[Job]| {
            let t = Instant::now();
            painter.submit(&gpu, jobs).unwrap();
            loop {
                if let Some(d) = painter.poll(&gpu).unwrap() {
                    break (t.elapsed(), d);
                }
                std::thread::yield_now();
            }
        };
        // the face the zone's holes are on, and a window there drawn 1:1 (WINDOW_PX a side)
        let (k, rects) = (0..6)
            .map(|k| (k, hole_rects(&face_plane(centre, k), &eyes, &zv)))
            .find(|(_, r)| !r.is_empty())
            .unwrap();
        let f = face_plane(centre, k);
        let auto = window_for(&f, &rects, None).unwrap();
        let hole = |x: u32| x.saturating_sub(WINDOW_PX / 2).min(PX - WINDOW_PX);
        let mid = rects.iter().map(|r| (r[0] % PX + r[2] / 2, r[1] + r[3] / 2)).next().unwrap();
        let wdw: Window = [hole(mid.0), hole(mid.1), WINDOW_PX];
        let wp = window_plane(&f, wdw);
        let fb = plane_push(&f, centre, &eyes, &[], look, 0.0, 0.0);
        let fo = plane_push(&f, centre, &eyes, &zv, look, 1.0, 0.0);
        let fc = plane_push(&f, centre, &eyes, &[], look, 1.0, 0.0);
        let wb = plane_push(&wp, centre, &eyes, &[], look, 0.0, 0.0);
        let wo = plane_push(&wp, centre, &eyes, &zv, look, 1.0, 0.0);
        // a new look: six faces' bases and cut outputs, and the window
        let base6: Vec<Vec<u8>> = (0..6)
            .map(|k| plane_push(&face_plane(centre, k), centre, &eyes, &[], look, 0.0, 0.0))
            .collect();
        let mut jobs: Vec<Job> = base6.iter().enumerate().map(|(k, b)| Job::Base(k, b)).collect();
        let cut = [[wdw[0] + 3, wdw[1] + 3, wdw[2] - 6, wdw[2] - 6]];
        jobs.extend((0..6).map(|k| Job::Cut(k, &base6[k], &cut[..0])));
        jobs.push(Job::Base(window_slot(k), &wb));
        jobs.push(Job::Out(window_slot(k), &wo));
        let (new_look, _) = run(&mut painter, &jobs);
        // as you move: the window alone
        let moving = (0..10)
            .map(|_| run(&mut painter, &[Job::Out(window_slot(k), &wo)]).0)
            .min()
            .unwrap();
        // what used to be drawn as you move: the whole face
        let _ = run(&mut painter, &[Job::Base(k, &fb)]);
        let whole_face = (0..10).map(|_| run(&mut painter, &[Job::Out(k, &fo)]).0).min().unwrap();
        eprintln!(
            "new look {new_look:?}; as you move: window {moving:?} (a whole face was \
             {whole_face:?}); auto window {auto:?}, test window {wdw:?}"
        );
        assert!(moving < MIN_REPAINT, "the window takes {moving:?}");
        // the window, 1:1, against the whole face drawn with the holes
        let (_, d) = run(&mut painter, &[Job::Out(k, &fo)]);
        let whole = painter.read_back(&gpu, d[0].1.m_nImage).unwrap();
        let (_, d) = run(&mut painter, &[Job::Out(window_slot(k), &wo)]);
        let part = painter.read_back(&gpu, d[0].1.m_nImage).unwrap();
        let (mut worst, mut holes) = (0u8, 0);
        for eye in 0..2u32 {
            for y in 0..WINDOW_PX {
                for x in 0..WINDOW_PX {
                    let a = (((wdw[1] + y) * PX * 2 + eye * PX + wdw[0] + x) * 4) as usize;
                    let b = ((y * WINDOW_PX * 2 + eye * WINDOW_PX + x) * 4) as usize;
                    for c in 0..4 {
                        worst = worst.max(whole[a + c].abs_diff(part[b + c]));
                    }
                    holes += (part[b + 3] < 255) as u32;
                }
            }
        }
        eprintln!("face {k}: {holes} hole pixels in the window, worst difference {worst}");
        assert!(holes > 0, "no hole in the window");
        assert!(worst <= 2, "the window differs from the face by {worst}");
        // and the face cut for it: transparent inside, the look outside
        let (_, d) = run(&mut painter, &[Job::Cut(k, &fc, &[cut[0], [cut[0][0] + PX, cut[0][1], cut[0][2], cut[0][3]]])]);
        let cutf = painter.read_back(&gpu, d[0].1.m_nImage).unwrap();
        let at = |x: u32, y: u32| cutf[((y * PX * 2 + x) * 4 + 3) as usize];
        assert_eq!(at(wdw[0] + 10, wdw[1] + 10), 0);
        assert_eq!(at(PX + wdw[0] + 10, wdw[1] + 10), 0);
        assert_eq!(at(wdw[0] + 1, wdw[1] + 1), 255);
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
        let size = SlotSize {
            width: px * 2,
            height: px,
            base_px: px,
        };
        let mut painter = Painter::new(&gpu, &[size; 6], SURROUND_FRAG, 240).unwrap();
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
