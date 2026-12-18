//! Where each screen sits in the room, remembered between sessions.
//!
//! Saved to `~/.config/frame-mac-display/layout.json`, keyed by Mac name + display name, in
//! SteamVR's standing space (which the Frame keeps fixed to your room).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::openvr::sys::HmdMatrix34_t;
use crate::space::{self, Shift, Space};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// Centre of the screen (metres, standing space).
    pub pos: [f32; 3],
    /// Rotation about the vertical axis; the screen's front faces +Z rotated by this.
    pub yaw: f32,
    pub width_m: f32,
    /// 0 = flat. OpenVR curvature (fraction of a circle the overlay spans).
    pub curvature: f32,
    /// Tilt: positive turns the screen's face downwards (for a screen above you). Screens never
    /// roll: their top edge stays level.
    #[serde(default)]
    pub pitch: f32,
    /// The display's width / height when this was saved (0 = unknown). When a display comes
    /// back turned (portrait ↔ landscape), the screen is resized to match.
    #[serde(default)]
    pub aspect: f32,
}

/// Sizes the + / − buttons step through (diagonal, inches): common monitor and TV sizes.
pub const STANDARD_SIZES_IN: [f32; 24] = [
    15.0, 17.0, 20.0, 22.0, 24.0, 27.0, 30.0, 32.0, 34.0, 38.0, 40.0, 43.0, 49.0, 55.0, 60.0, 65.0,
    70.0, 75.0, 85.0, 98.0, 110.0, 120.0, 140.0, 160.0,
];

pub type Mat3 = [[f32; 3]; 3];

pub fn mat_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut m = [[0.0; 3]; 3];
    for (r, row) in m.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    m
}

pub fn transpose(a: &Mat3) -> Mat3 {
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| a[c][r]))
}

/// The rotation part of an OpenVR pose.
pub fn rotation_of(m: &HmdMatrix34_t) -> Mat3 {
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| m.m[r][c]))
}

impl Placement {
    pub fn new(pos: [f32; 3], width_m: f32) -> Self {
        Placement {
            pos,
            yaw: 0.0,
            width_m,
            curvature: 0.0,
            pitch: 0.0,
            aspect: 0.0,
        }
    }

    /// Yaw about +Y, then pitch about the screen's own X axis.
    pub fn rotation(&self) -> Mat3 {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        [
            [cy, sy * sp, sy * cp],
            [0.0, cp, -sp],
            [-sy, cy * sp, cy * cp],
        ]
    }

    /// Take yaw and pitch from any rotation (e.g. the controller's while dragging); its roll
    /// is dropped so the screen stays level.
    pub fn set_rotation(&mut self, r: &Mat3) {
        let n = [r[0][2], r[1][2], r[2][2]]; // where the screen faces
        self.pitch = (-n[1]).clamp(-1.0, 1.0).asin().clamp(-1.4, 1.4);
        if n[0].hypot(n[2]) > 1e-4 {
            self.yaw = n[0].atan2(n[2]);
        }
    }

    /// A point on (or in front of) the screen, in the screen's own frame, as a pose.
    pub fn pose(&self, local: [f32; 3]) -> HmdMatrix34_t {
        let r = self.rotation();
        let t = [0, 1, 2].map(|i| self.pos[i] + (0..3).map(|k| r[i][k] * local[k]).sum::<f32>());
        HmdMatrix34_t {
            m: [0, 1, 2].map(|i| [r[i][0], r[i][1], r[i][2], t[i]]),
        }
    }

    pub fn transform(&self) -> HmdMatrix34_t {
        self.pose([0.0; 3])
    }

    /// The number badge shown while arranging: in the middle of the screen, just in front.
    pub fn badge_transform(&self) -> HmdMatrix34_t {
        self.pose([0.0, 0.0, 0.03])
    }

    /// The same screen's bar: centred just under the bottom edge, slightly in front.
    pub fn bar_transform(&self, screen_height_m: f32, bar_height_m: f32) -> HmdMatrix34_t {
        self.pose([
            0.0,
            -(screen_height_m / 2.0 + 0.02 + bar_height_m / 2.0),
            0.01,
        ])
    }

    /// Screen height in metres (16:9 assumed until the display's shape is known).
    pub fn height_m(&self) -> f32 {
        self.width_m
            / if self.aspect > 0.0 {
                self.aspect
            } else {
                16.0 / 9.0
            }
    }

    /// Fit a display whose shape is `aspect` (width / height). If it was saved the other way
    /// round (the display was turned), the long edge swaps: same physical screen, on its side.
    /// Screen size as a monitor would be sold: the diagonal in inches.
    pub fn diagonal_in(&self) -> f32 {
        self.width_m.hypot(self.height_m()) / 0.0254
    }

    /// Resize to a diagonal (whole inches), keeping the shape.
    pub fn set_diagonal_in(&mut self, inches: f32) {
        let k = self.width_m / self.width_m.hypot(self.height_m());
        self.width_m = (inches.round() * 0.0254 * k).clamp(0.3, 4.0);
    }

    /// The next standard monitor size up or down, so screens are easy to make the same size.
    pub fn step_size(&mut self, up: bool) {
        let now = self.diagonal_in().round();
        let next = if up {
            STANDARD_SIZES_IN.iter().copied().find(|&s| s > now + 0.5)
        } else {
            STANDARD_SIZES_IN
                .iter()
                .rev()
                .copied()
                .find(|&s| s < now - 0.5)
        };
        if let Some(s) = next {
            self.set_diagonal_in(s);
        }
    }

    pub fn fit_aspect(&mut self, aspect: f32) {
        if self.aspect > 0.0 && (self.aspect > 1.0) != (aspect > 1.0) {
            self.width_m = (self.width_m / self.aspect).clamp(0.3, 4.0); // = the old height
        }
        self.aspect = aspect;
    }

    /// Turn to face a point (the headset), upright.
    pub fn face(&mut self, eye: [f32; 3]) {
        let (dx, dz) = (eye[0] - self.pos[0], eye[2] - self.pos[2]);
        if dx.hypot(dz) > 0.05 {
            self.yaw = dx.atan2(dz);
        }
        self.pitch = 0.0;
    }

    /// The next spot to the viewer's right of this screen, at the same distance and height,
    /// for a new screen of width `w`.
    pub fn beside(&self, eye: [f32; 3], w: f32) -> Placement {
        let (dx, dz) = (self.pos[0] - eye[0], self.pos[2] - eye[2]);
        let dist = dx.hypot(dz).max(0.3);
        let a = dx.atan2(dz) - (self.width_m / 2.0 + 0.05 + w / 2.0) / dist;
        let mut p = Placement::new(
            [
                eye[0] + a.sin() * dist,
                self.pos[1],
                eye[2] + a.cos() * dist,
            ],
            w,
        );
        p.face(eye);
        p
    }
}

/// Where the viewer is and which way they face (yaw about +Y, 0 = looking down +Z).
pub fn viewer(hmd: Option<&HmdMatrix34_t>) -> ([f32; 3], f32) {
    match hmd {
        Some(m) => {
            let m = &m.m;
            let (fx, fz) = (-m[0][2], -m[2][2]);
            ([m[0][3], m[1][3], m[2][3]], fx.atan2(fz))
        }
        None => ([0.0, 1.4, 0.0], std::f32::consts::PI), // looking down -Z
    }
}

/// How far left of straight ahead a point is, in radians (positive = to the left).
pub fn bearing(eye: [f32; 3], fwd_yaw: f32, pos: [f32; 3]) -> f32 {
    let a = (pos[0] - eye[0]).atan2(pos[2] - eye[2]) - fwd_yaw;
    (a + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI
}

/// Screens side by side in one curved row centred on where the viewer looks, all at the same
/// height and distance. `widths` are in left-to-right order.
pub fn arrange_row(
    hmd: Option<&HmdMatrix34_t>,
    widths: &[f32],
    dist: f32,
    curvature: &[f32],
) -> Vec<Placement> {
    let (eye, fwd_yaw) = viewer(hmd);
    let gap = 0.05;
    let total: f32 = widths.iter().sum::<f32>() + gap * widths.len().saturating_sub(1) as f32;
    let mut x = -total / 2.0;
    widths
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            let offset = x + w / 2.0;
            x += w + gap;
            let a = fwd_yaw - offset / dist;
            let mut p = Placement {
                pos: [
                    eye[0] + a.sin() * dist,
                    eye[1] - 0.08,
                    eye[2] + a.cos() * dist,
                ],
                yaw: 0.0,
                width_m: w,
                curvature: curvature.get(i).copied().unwrap_or(0.0),
                pitch: 0.0,
                aspect: 0.0,
            };
            p.face(eye);
            p
        })
        .collect()
}

/// Ready-made arrangements. Each works for any number of screens; the first screen given (the
/// Mac's own display, else the lowest number) is the main one and goes in the middle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    /// One curved row, every screen facing you.
    Wrap,
    /// One straight wall, all screens facing the same way.
    Wall,
    /// Two curved rows, the main screen bottom centre.
    TwoRows,
    /// The main screen in front; the others stacked in columns either side.
    Sides,
    /// The main screen in front; the others in a row above it, tilted down.
    Overhead,
}

impl Preset {
    pub const ALL: [Preset; 5] = [
        Preset::Wrap,
        Preset::Wall,
        Preset::TwoRows,
        Preset::Sides,
        Preset::Overhead,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Preset::Wrap => "Wrap around",
            Preset::Wall => "Flat wall",
            Preset::TwoRows => "Two rows",
            Preset::Sides => "Side stacks",
            Preset::Overhead => "Overhead",
        }
    }
}

/// Middle-out order for a row: the main screen (0) in the centre, then alternately right and
/// left. Returns indices left to right.
fn middle_out(n: usize) -> Vec<usize> {
    let mut row = std::collections::VecDeque::new();
    for i in 0..n {
        if i % 2 == 1 {
            row.push_back(i); // right
        } else if i == 0 {
            row.push_back(0);
        } else {
            row.push_front(i); // left
        }
    }
    row.into()
}

/// Arrange `screens` (current placements, main first) as `preset` around the viewer, `dist`
/// metres away. Sizes, shapes and curves are kept.
pub fn arrange_preset(
    preset: Preset,
    hmd: Option<&HmdMatrix34_t>,
    screens: &[Placement],
    dist: f32,
) -> Vec<Placement> {
    const GAP: f32 = 0.04;
    let (eye, fwd) = viewer(hmd);
    let n = screens.len();
    let mut out = screens.to_vec();
    if n == 0 {
        return out;
    }
    // a screen centred `x` metres along an arc at distance `d` (right is +), `y` above the eyes
    let on_arc = |p: &mut Placement, x: f32, y: f32, d: f32| {
        let a = fwd - x / d;
        p.pos = [eye[0] + a.sin() * d, eye[1] + y, eye[2] + a.cos() * d];
        p.face(eye);
        // tilt to face the eyes when well above or below them
        p.pitch = (y / d).atan();
    };
    // a row of screens (indices, left to right) centred ahead: their centre offsets
    let row = |idx: &[usize]| -> Vec<(usize, f32)> {
        let total: f32 = idx.iter().map(|&i| screens[i].width_m).sum::<f32>()
            + GAP * idx.len().saturating_sub(1) as f32;
        let mut x = -total / 2.0;
        idx.iter()
            .map(|&i| {
                let c = x + screens[i].width_m / 2.0;
                x += screens[i].width_m + GAP;
                (i, c)
            })
            .collect()
    };
    let main_h = screens[0].height_m();
    let base_y = -0.08; // the main screen's centre, a little below the eyes
    match preset {
        Preset::Wrap => {
            for (i, x) in row(&middle_out(n)) {
                on_arc(&mut out[i], x, base_y, dist);
                out[i].pitch = 0.0;
            }
        }
        Preset::Wall => {
            let (fx, fz) = (fwd.sin(), fwd.cos());
            let (rx, rz) = (-fz, fx); // to the right
            for (i, x) in row(&middle_out(n)) {
                let p = &mut out[i];
                p.pos = [
                    eye[0] + fx * dist + rx * x,
                    eye[1] + base_y,
                    eye[2] + fz * dist + rz * x,
                ];
                p.yaw = (-fx).atan2(-fz);
                p.pitch = 0.0;
            }
        }
        Preset::TwoRows => {
            // bottom row: the main screen and every other one after it; top row: the rest
            let bottom: Vec<usize> = (0..n).filter(|i| i % 2 == 0).collect();
            let top: Vec<usize> = (0..n).filter(|i| i % 2 == 1).collect();
            let order = |v: &[usize]| -> Vec<usize> {
                middle_out(v.len()).into_iter().map(|k| v[k]).collect()
            };
            let bottom_h = bottom
                .iter()
                .map(|&i| screens[i].height_m())
                .fold(0.0, f32::max);
            for (i, x) in row(&order(&bottom)) {
                on_arc(&mut out[i], x, base_y - 0.1, dist);
                out[i].pitch = 0.0;
            }
            for (i, x) in row(&order(&top)) {
                let y = base_y - 0.1 + bottom_h / 2.0 + GAP + screens[i].height_m() / 2.0;
                on_arc(&mut out[i], x, y, dist);
            }
        }
        Preset::Sides => {
            on_arc(&mut out[0], 0.0, base_y, dist);
            out[0].pitch = 0.0;
            // others alternate right and left, stacking upward from the main screen's bottom
            let mut stacks: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
            for i in 1..n {
                stacks[(i - 1) % 2].push(i);
            }
            for (side, stack) in stacks.iter().enumerate() {
                let sign = if side == 0 { 1.0 } else { -1.0 };
                let w = stack
                    .iter()
                    .map(|&i| screens[i].width_m)
                    .fold(0.0, f32::max);
                let x = sign * (screens[0].width_m / 2.0 + GAP + w / 2.0);
                let total: f32 = stack.iter().map(|&i| screens[i].height_m()).sum::<f32>()
                    + GAP * stack.len().saturating_sub(1) as f32;
                // centred on the main screen's height
                let mut y = base_y + total / 2.0;
                for &i in stack {
                    let h = screens[i].height_m();
                    on_arc(&mut out[i], x, y - h / 2.0, dist);
                    y -= h + GAP;
                }
            }
        }
        Preset::Overhead => {
            on_arc(&mut out[0], 0.0, base_y, dist);
            out[0].pitch = 0.0;
            let rest: Vec<usize> = (1..n).collect();
            let order: Vec<usize> = middle_out(rest.len())
                .into_iter()
                .map(|k| rest[k])
                .collect();
            for (i, x) in row(&order) {
                let y = base_y + main_h / 2.0 + GAP + screens[i].height_m() / 2.0;
                on_arc(&mut out[i], x, y, dist);
            }
        }
    }
    out
}

/// Default arrangement: a gentle arc around the viewer, the first screen straight ahead and the
/// others alternating right and left of it.
pub fn default_placements(
    hmd: Option<&HmdMatrix34_t>,
    widths: &[f32],
    dist: f32,
) -> Vec<Placement> {
    let (eye, fwd_yaw) = viewer(hmd);
    let gap = 0.05;
    let mut out = Vec::new();
    let (mut right_edge, mut left_edge) = (0.0f32, 0.0f32);
    for (i, &w) in widths.iter().enumerate() {
        // Arc length along a circle of radius `dist` → angle from straight ahead.
        let offset = if i == 0 {
            right_edge = w / 2.0;
            left_edge = -w / 2.0;
            0.0
        } else if i % 2 == 1 {
            let o = right_edge + gap + w / 2.0;
            right_edge = o + w / 2.0;
            o
        } else {
            let o = left_edge - gap - w / 2.0;
            left_edge = o - w / 2.0;
            o
        };
        // Positive offset = to the viewer's right = clockwise seen from above.
        let a = fwd_yaw - offset / dist;
        let pos = [
            eye[0] + a.sin() * dist,
            eye[1] - 0.08,
            eye[2] + a.cos() * dist,
        ];
        let mut p = Placement {
            pos,
            yaw: 0.0,
            width_m: w,
            curvature: 0.0,
            pitch: 0.0,
            aspect: 0.0,
        };
        p.face(eye);
        out.push(p);
    }
    out
}

/// A saved setup, picked from the headset's menu: where each screen goes, and which virtual
/// displays the Mac should have (None until first connected with it).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub name: String,
    #[serde(default)]
    pub screens: HashMap<String, Placement>,
    #[serde(default)]
    pub slots: Option<Vec<u32>>,
    #[serde(default)]
    pub portrait: Vec<u32>,
    /// Seconds since 1970, for "most recent first".
    #[serde(default)]
    pub last_used: u64,
    /// Arranged by a preset (kept arranged as screens come and go), or by hand.
    #[serde(default)]
    pub preset: Option<Preset>,
    /// The preset last picked (the bars' reset button uses it after hand arranging).
    #[serde(default)]
    pub last_preset: Option<Preset>,
    /// Where the menu was left in this session (it goes there once connected).
    #[serde(default)]
    pub menu: Option<Placement>,
    /// Peek zones: looking at one shows the real room (Room View) there.
    #[serde(default)]
    pub zones: Vec<Placement>,
    /// Full immersion, and its look (index into `immersion::LOOKS`): new sessions start
    /// without it.
    #[serde(default)]
    pub immersion: bool,
    #[serde(default)]
    pub look: usize,
    /// Starred: the play space this session belongs to. It opens when you enter that space,
    /// with everything where it was in the real room.
    #[serde(default)]
    pub space: Option<SpaceLink>,
}

/// A starred session's play space.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpaceLink {
    /// Its number in the menu ("Play space 1": SteamVR has no names for them).
    pub n: u32,
    /// The space, its corners in the same raw coordinates as the session's placements.
    pub space: Space,
}

#[derive(Serialize, Deserialize)]
pub struct Layouts {
    /// "Mac name/display name" → placement.
    pub screens: HashMap<String, Placement>,
    /// Last Mac connected to (for automatic reconnection).
    #[serde(default)]
    pub last_host: Option<String>,
    /// Its address then: tried when network discovery doesn't find it (see client.rs).
    #[serde(default)]
    pub last_addr: Option<std::net::SocketAddr>,
    /// Which tracking space the placements are in: "room" (raw, unaffected by recentring).
    /// Older files are in SteamVR's standing space and are converted once.
    #[serde(default)]
    pub space: String,
    /// Control bars always shown (true) or faded out until you point at their screen.
    #[serde(default)]
    pub bars_pinned: bool,
    /// Menus fade while the laser isn't on them (on by default).
    #[serde(default = "yes")]
    pub menu_fade: bool,
    /// Full immersion: how each look is turned to face your room (fractions of a turn to the
    /// right, by look name); a look not in it opens with its best view ahead of you.
    #[serde(default)]
    pub look_turns: HashMap<String, f32>,
    /// All screens tucked away (the tuck-away button); `stash` is where their
    /// restore icon was left.
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub stash: Option<[f32; 3]>,
    /// Where you were (eye, heading) when the screens were tucked away: they come back
    /// arranged the same way around wherever you are when you restore them.
    #[serde(default)]
    pub stash_view: Option<([f32; 3], f32)>,
    /// Saved sessions; `screens` above is the active one's working copy.
    #[serde(default)]
    pub sessions: Vec<Session>,
    #[serde(default)]
    pub active: Option<usize>,
    /// Where the menu panel was left.
    #[serde(default)]
    pub menu: Option<Placement>,
    /// The active session's preset (None: arranged by hand).
    #[serde(default)]
    pub preset: Option<Preset>,
    /// The active session's last picked preset.
    #[serde(default)]
    pub last_preset: Option<Preset>,
    /// "auto" (the Mac's, else the headset's, else the time of day), "light" or "dark".
    #[serde(default = "auto")]
    pub theme: String,
    /// The active session's peek zones (working copy, like `screens`).
    #[serde(default)]
    pub zones: Vec<Placement>,
    /// Peek zones switch Room View when looked at (off: they're hidden and do nothing).
    #[serde(default = "yes")]
    pub peek: bool,
    /// Zones show a faint outline when you're not working on them (off: invisible).
    #[serde(default = "yes")]
    pub zone_outlines: bool,
    /// Taking the headset off for a while disconnects (the Mac's virtual displays go); putting
    /// it on again reconnects.
    #[serde(default = "yes")]
    pub off_when_removed: bool,
    /// Zones are Room View peeks (look at one and Room View turns on) instead of live camera
    /// windows, the default.
    #[serde(default)]
    pub zone_peek: bool,
    /// Full immersion: Room View stays on and Frame Display hides the room except through the
    /// peek zones, which become windows to the real desk (immersion.rs). The active session's
    /// (see `Session`), and only while connected.
    #[serde(default)]
    pub immersion: bool,
    /// Full immersion's look: an index into `immersion::LOOKS`.
    #[serde(default)]
    pub look: usize,
    /// The play space you're in (None: none, or SteamVR hasn't recognised it yet).
    #[serde(skip)]
    pub here: Option<Space>,
    /// Out of the space, over its boundary (SteamVR may still be tracking in it).
    #[serde(skip)]
    pub out: bool,
}

fn yes() -> bool {
    true
}

fn auto() -> String {
    "auto".into()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| "/tmp".into());
    base.join("frame-mac-display")
}

impl Default for Layouts {
    fn default() -> Self {
        Layouts {
            screens: HashMap::new(),
            last_host: None,
            last_addr: None,
            space: "room".into(),
            bars_pinned: false,
            menu_fade: true,
            look_turns: HashMap::new(),
            hidden: false,
            stash: None,
            stash_view: None,
            sessions: Vec::new(),
            active: None,
            menu: None,
            theme: auto(),
            preset: None,
            last_preset: None,
            zones: Vec::new(),
            peek: true,
            zone_outlines: true,
            off_when_removed: true,
            zone_peek: false,
            immersion: false,
            look: 0,
            here: None,
            out: false,
        }
    }
}

impl Layouts {
    /// Move placements saved in standing space into the room space, given the room → standing
    /// transform (OpenVR's raw-zero-pose-to-standing pose).
    pub fn convert_from_standing(&mut self, raw_to_standing: &HmdMatrix34_t) {
        let r = rotation_of(raw_to_standing);
        let rt = transpose(&r);
        let t = [0, 1, 2].map(|i| raw_to_standing.m[i][3]);
        for p in self.screens.values_mut() {
            let d = [0, 1, 2].map(|i| p.pos[i] - t[i]);
            p.pos = [0, 1, 2].map(|i| (0..3).map(|k| rt[i][k] * d[k]).sum());
            let rot = mat_mul(&rt, &p.rotation());
            p.set_rotation(&rot);
        }
        self.space = "room".into();
    }

    fn path() -> PathBuf {
        config_dir().join("layout.json")
    }

    pub fn load() -> Self {
        let mut l: Self = std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        l.migrate();
        l
    }

    /// Files from before sessions: the screens become "Session 1".
    fn migrate(&mut self) {
        if self.sessions.is_empty() && !self.screens.is_empty() {
            self.sessions.push(Session {
                name: "Session 1".into(),
                screens: self.screens.clone(),
                last_used: now_secs(),
                ..Default::default()
            });
            self.active = Some(0);
        }
        if self.active.is_some_and(|i| i >= self.sessions.len()) {
            self.active = None;
        }
        // (what was saved while away from its play space isn't the session's)
        if let Some(i) = self.active
            && self.sessions[i].space.is_some()
        {
            self.load_places(i);
        }
    }

    /// The active session belongs to a play space you're not (known to be) in. Where things
    /// are then is only for now: its own arrangement stays as it is in that space.
    pub fn adrift(&self) -> bool {
        self.active
            .and_then(|i| self.sessions[i].space.as_ref())
            .is_some_and(|l| {
                self.out || self.here.as_ref().is_none_or(|h| h.id != l.space.id)
            })
    }

    /// The active session belongs to the play space you're in.
    pub fn at_home(&self) -> bool {
        self.active.is_some_and(|i| self.sessions[i].space.is_some()) && !self.adrift()
    }

    /// The session starred in play space `id`.
    pub fn starred_in(&self, id: u64) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| s.space.as_ref().is_some_and(|l| l.space.id == id))
    }

    /// SteamVR recognised a play space, moved it (raw coordinates shift as its tracking is
    /// corrected), or lost it. If the active session belongs to it, everything in the session
    /// goes back to where it is in the real room; how that moved it, if it did.
    pub fn set_here(&mut self, here: Option<Space>) -> Option<Shift> {
        self.store_active();
        self.here = here;
        self.settle()
    }

    /// Stepped out of the space, or back in (see `adrift`): then the active session goes back
    /// to its own arrangement, if it belongs there.
    pub fn set_out(&mut self, out: bool) -> Option<Shift> {
        self.store_active();
        self.out = out;
        self.settle()
    }

    fn settle(&mut self) -> Option<Shift> {
        let i = self.active?;
        if !self.at_home() {
            return None;
        }
        // (drawn again: what you see now is all there is to go by)
        let shift = self.align(i)?;
        self.load_places(i);
        Some(shift)
    }

    /// Move session `i`'s placements along with its play space, if that's where you are.
    fn align(&mut self, i: usize) -> Option<Shift> {
        let here = self.here.as_ref()?;
        let s = &mut self.sessions[i];
        let link = s.space.as_mut().filter(|l| l.space.id == here.id)?;
        let shift = space::fit(&link.space.corners, &here.corners);
        link.space = here.clone();
        let Some(shift) = shift else {
            tracing::warn!(
                "the boundary of play space {} was drawn again: \"{}\" can't be lined up with it; \
                 left where it was",
                link.n,
                s.name
            );
            return None;
        };
        for p in s.screens.values_mut().chain(&mut s.zones).chain(&mut s.menu) {
            shift.place(p);
        }
        Some(shift)
    }

    /// Star session `i`: it belongs to the play space you're in now (instead of the one that
    /// did). False: you aren't in one.
    pub fn star(&mut self, i: usize) -> bool {
        self.store_active();
        let Some(here) = self.here.clone() else {
            return false;
        };
        let before = self.starred_in(here.id);
        let n = match before.and_then(|b| self.sessions[b].space.take()) {
            Some(l) => l.n,
            None => {
                let used: Vec<u32> = self
                    .sessions
                    .iter()
                    .enumerate()
                    .filter(|(k, _)| *k != i)
                    .filter_map(|(_, s)| Some(s.space.as_ref()?.n))
                    .collect();
                (1..).find(|n| !used.contains(n)).unwrap()
            }
        };
        self.sessions[i].space = Some(SpaceLink { n, space: here });
        true
    }

    /// SteamVR replaced a starred session's play space with `here` (its boundary was drawn
    /// again: see `space::redraws`): the session belongs to `here` now, under the same number.
    /// Its placements stay as they are. The session's name, if one moved.
    pub fn follow_redraw(&mut self, replaced: &[u64]) -> Option<String> {
        let here = self.here.clone()?;
        if self.starred_in(here.id).is_some() {
            return None;
        }
        let i = replaced.iter().find_map(|old| self.starred_in(*old))?;
        self.store_active();
        if let Some(l) = self.sessions[i].space.as_mut() {
            l.space = here;
        }
        Some(self.sessions[i].name.clone())
    }

    /// Session `i` belongs to no play space any more. (The active one keeps things where
    /// they are now.)
    pub fn unstar(&mut self, i: usize) {
        self.store_active();
        self.sessions[i].space = None;
    }

    /// The working placements, from session `i`.
    fn load_places(&mut self, i: usize) {
        let s = &self.sessions[i];
        self.screens = s.screens.clone();
        self.zones = s.zones.clone();
        self.preset = s.preset;
        self.last_preset = s.last_preset;
        self.menu = s.menu.or(self.menu);
    }

    /// Copy the working screens back into the active session.
    fn store_active(&mut self) {
        if let Some(i) = self.active {
            if !self.adrift() {
                self.sessions[i].screens = self.screens.clone();
                self.sessions[i].preset = self.preset;
                self.sessions[i].last_preset = self.last_preset;
                self.sessions[i].menu = self.menu;
                self.sessions[i].zones = self.zones.clone();
            }
            self.sessions[i].immersion = self.immersion;
            self.sessions[i].look = self.look;
        }
    }

    /// Switch to session `i` (saving the current one first).
    pub fn activate(&mut self, i: usize) {
        self.store_active();
        self.active = Some(i);
        self.align(i);
        self.load_places(i);
        self.immersion = self.sessions[i].immersion;
        self.look = self.sessions[i].look;
        self.sessions[i].last_used = now_secs();
    }

    /// A new, empty session ("Session N"), made active. Returns its index.
    pub fn new_session(&mut self) -> usize {
        // the lowest number not in use, so removed sessions' numbers come round again
        let used: Vec<u32> = self
            .sessions
            .iter()
            .filter_map(|s| s.name.strip_prefix("Session ")?.parse::<u32>().ok())
            .collect();
        let n = (1..).find(|n| !used.contains(n)).unwrap();
        self.sessions.push(Session {
            name: format!("Session {n}"),
            ..Default::default()
        });
        let i = self.sessions.len() - 1;
        self.activate(i);
        i
    }

    pub fn delete_session(&mut self, i: usize) {
        self.store_active();
        self.sessions.remove(i);
        self.active = match self.active {
            Some(a) if a == i => {
                self.screens.clear();
                self.zones.clear();
                self.immersion = false;
                None
            }
            Some(a) if a > i => Some(a - 1),
            a => a,
        };
    }

    /// Sessions, most recently used first (indices into `sessions`).
    pub fn recent(&self) -> Vec<usize> {
        let mut v: Vec<usize> = (0..self.sessions.len()).collect();
        v.sort_by_key(|&i| std::cmp::Reverse(self.sessions[i].last_used));
        v
    }

    pub fn save(&mut self) {
        self.store_active();
        let _ = std::fs::create_dir_all(config_dir());
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            let tmp = Self::path().with_extension("tmp");
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(tmp, Self::path());
            }
        }
    }

    pub fn key(host: &str, display: &str) -> String {
        format!("{host}/{display}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_arc_faces_viewer() {
        let ps = default_placements(None, &[1.6, 1.6, 1.6], 1.4);
        assert_eq!(ps.len(), 3);
        // first screen straight ahead (-Z), others to the right then the left
        assert!(ps[0].pos[2] < -1.3 && ps[0].pos[0].abs() < 1e-4);
        assert!(ps[1].pos[0] > 0.5 && ps[2].pos[0] < -0.5);
        for p in &ps {
            // facing the origin: +Z of the screen points back at the eye
            let t = p.transform().m;
            let to_eye = [-p.pos[0], 0.0, -p.pos[2]];
            let dot = t[0][2] * to_eye[0] + t[2][2] * to_eye[2];
            assert!(dot > 0.0);
        }
    }

    #[test]
    fn arrange_row_left_to_right_level() {
        let ps = arrange_row(None, &[0.9, 0.9, 0.9], 1.1, &[]);
        let (eye, fwd) = viewer(None);
        let b: Vec<f32> = ps.iter().map(|p| bearing(eye, fwd, p.pos)).collect();
        assert!(b[0] > b[1] && b[1] > b[2], "{b:?}");
        assert!(b[1].abs() < 1e-4);
        assert!(ps.iter().all(|p| (p.pos[1] - ps[0].pos[1]).abs() < 1e-6));
    }

    #[test]
    fn presets_place_every_screen_apart() {
        for n in 1..=7 {
            let screens: Vec<Placement> = (0..n)
                .map(|_| {
                    let mut p = Placement::new([0.0, 1.3, -1.2], 0.6);
                    p.aspect = 16.0 / 9.0;
                    p
                })
                .collect();
            for preset in Preset::ALL {
                let out = arrange_preset(preset, None, &screens, 1.2);
                assert_eq!(out.len(), n);
                for i in 0..n {
                    for j in i + 1..n {
                        let d: f32 = (0..3)
                            .map(|k| (out[i].pos[k] - out[j].pos[k]).powi(2))
                            .sum::<f32>()
                            .sqrt();
                        assert!(
                            d > 0.3,
                            "{preset:?} with {n}: screens {i} and {j} overlap ({d})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_starred_session_goes_back_to_its_space() {
        use crate::space::tests::space;
        let mut l = Layouts::default();
        let office = l.new_session();
        l.screens
            .insert("Mac/A".into(), Placement::new([0.5, 1.2, -0.8], 1.0));
        l.zones.push(Placement::new([0.4, 0.8, -0.3], 0.3));
        assert!(!l.star(office), "not in a play space");
        l.set_here(Some(space(7, 0.0, [0.0; 3])));
        assert!(l.star(office));
        assert_eq!(l.sessions[office].space.as_ref().unwrap().n, 1);
        assert!(l.at_home());
        // the headset slept: raw space starts afresh. What's moved meanwhile isn't kept.
        assert_eq!(l.set_here(None), None);
        assert!(l.adrift());
        l.screens
            .insert("Mac/A".into(), Placement::new([9.0, 9.0, 9.0], 2.0));
        l.immersion = true;
        // recognised again, turned a quarter and moved
        let q = std::f32::consts::FRAC_PI_2;
        assert!(l.set_here(Some(space(7, q, [3.0, -1.0, 0.0]))).is_some());
        let p = l.screens["Mac/A"];
        // (x, z) = (0.5, -0.8) turned by 90° is (-0.8, -0.5)
        for (a, b) in p.pos.iter().zip([2.2, 0.2, -0.5]) {
            assert!((a - b).abs() < 1e-3, "{:?}", p.pos);
        }
        assert!((p.yaw - q).abs() < 1e-3 && p.width_m == 1.0);
        assert!((l.zones[0].pos[1] + 0.2).abs() < 1e-3, "zones too");
        assert!(l.immersion, "what isn't a place is kept");
        // its boundary drawn again while away: where things are now is kept
        l.set_here(None);
        l.screens.get_mut("Mac/A").unwrap().pos = [1.0, 1.0, 1.0];
        let mut drawn = space(7, 0.0, [0.0; 3]);
        drawn.corners.pop();
        assert_eq!(l.set_here(Some(drawn)), None);
        l.store_active();
        assert_eq!(l.sessions[office].screens["Mac/A"].pos, [1.0; 3]);
        l.set_here(Some(space(7, 0.0, [0.0; 3])));
        l.screens.get_mut("Mac/A").unwrap().pos = [0.5, 1.2, -0.8];
        // brought along out of the space: not kept, also if raw space moves meanwhile
        l.store_active();
        assert_eq!(l.set_out(true), None);
        l.screens.get_mut("Mac/A").unwrap().pos = [4.0, 1.0, 4.0];
        assert_eq!(l.set_here(Some(space(7, 0.0, [1.0, 0.0, 0.0]))), None);
        assert!(l.set_out(false).is_some());
        assert!((l.screens["Mac/A"].pos[0] - 1.5).abs() < 1e-3);
        l.set_here(Some(space(7, 0.0, [0.0; 3])));
        // the space drawn again: the session goes with it
        l.store_active();
        let redrawn = space(11, 0.0, [5.0, 0.0, 0.0]);
        l.set_here(Some(redrawn.clone()));
        assert_eq!(l.follow_redraw(&[99]), None, "not the one it replaced");
        assert_eq!(l.follow_redraw(&[7]).as_deref(), Some(l.sessions[office].name.as_str()));
        assert_eq!(l.starred_in(11), Some(office));
        assert_eq!(l.sessions[office].space.as_ref().unwrap().n, 1);
        assert_eq!(l.follow_redraw(&[7]), None, "only once");
        l.set_here(Some(space(7, 0.0, [0.0; 3])));
        l.sessions[office].space.as_mut().unwrap().space = space(7, 0.0, [0.0; 3]);
        // another space, with its own session
        l.set_here(Some(space(8, 0.0, [0.0; 3])));
        let couch = l.new_session();
        assert!(l.star(couch));
        assert_eq!(l.sessions[couch].space.as_ref().unwrap().n, 2);
        assert_eq!((l.starred_in(7), l.starred_in(8)), (Some(office), Some(couch)));
        // back to the first: lined up as it's picked
        l.set_here(Some(space(7, 0.0, [0.0; 3])));
        l.activate(office);
        assert!((l.screens["Mac/A"].pos[0] - 0.5).abs() < 1e-3);
        // one star per space: it moves, and keeps the space's number
        l.unstar(couch);
        assert!(l.star(couch));
        assert_eq!(l.sessions[office].space, None);
        assert_eq!(l.sessions[couch].space.as_ref().unwrap().n, 1);
    }

    #[test]
    fn a_saved_star_loads() {
        use crate::space::tests::space;
        let mut l = Layouts::default();
        l.new_session();
        l.screens
            .insert("Mac/A".into(), Placement::new([0.5, 1.2, -0.8], 1.0));
        l.set_here(Some(space(u64::MAX - 1, 0.0, [0.0; 3])));
        l.star(0);
        l.store_active();
        l.screens.clear(); // (as if saved while away)
        let json = serde_json::to_vec(&l).unwrap();
        let mut back: Layouts = serde_json::from_slice(&json).unwrap();
        back.migrate();
        assert_eq!(back.sessions[0].space, l.sessions[0].space);
        assert!(back.here.is_none() && back.adrift());
        assert_eq!(back.screens.len(), 1, "the session's own arrangement");
    }

    #[test]
    fn new_sessions_take_the_lowest_free_number() {
        let mut l = Layouts::default();
        for _ in 0..3 {
            l.new_session();
        }
        let names = |l: &Layouts| {
            l.sessions
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&l), ["Session 1", "Session 2", "Session 3"]);
        l.delete_session(1);
        let i = l.new_session();
        assert_eq!(
            l.sessions[i].name, "Session 2",
            "a removed number comes round again"
        );
        let i = l.new_session();
        assert_eq!(l.sessions[i].name, "Session 4");
    }

    #[test]
    fn sessions_keep_their_own_screens() {
        let mut l = Layouts::default();
        l.screens
            .insert("Mac/A".into(), Placement::new([0.0, 1.0, -1.0], 1.0));
        l.migrate();
        assert_eq!(l.sessions.len(), 1);
        assert_eq!(l.active, Some(0));
        let b = l.new_session();
        assert_eq!(l.sessions[b].name, "Session 2");
        assert!(l.screens.is_empty(), "a new session starts empty");
        l.screens
            .insert("Mac/B".into(), Placement::new([1.0, 1.0, -1.0], 1.0));
        l.zones.push(Placement::new([0.0, 0.8, -0.5], 0.4));
        l.activate(0);
        assert!(l.zones.is_empty(), "zones belong to their session");
        assert!(l.screens.contains_key("Mac/A") && !l.screens.contains_key("Mac/B"));
        l.activate(b);
        assert!(
            l.screens.contains_key("Mac/B"),
            "switching back keeps its screens"
        );
        assert_eq!(l.zones.len(), 1, "and its zones");
        l.immersion = true;
        l.look = 3;
        l.activate(0);
        assert!(!l.immersion, "immersion belongs to its session; new ones start without");
        l.activate(b);
        assert!(l.immersion && l.look == 3, "and comes back with it");
        l.delete_session(0);
        assert_eq!(l.active, Some(0));
        assert_eq!(l.sessions[0].name, "Session 2");
        l.delete_session(0);
        assert_eq!(l.active, None);
        assert!(l.screens.is_empty());
    }

    #[test]
    fn sizes_step_through_standard_diagonals() {
        let mut p = Placement::new([0.0, 1.3, -1.2], 0.95);
        p.aspect = 16.0 / 9.0;
        p.step_size(true);
        assert!((p.diagonal_in() - 49.0).abs() < 0.01, "{}", p.diagonal_in()); // 43″ → 49″
        p.step_size(false);
        p.step_size(false);
        assert!((p.diagonal_in() - 40.0).abs() < 0.01);
        // a portrait screen at the same size has the same diagonal (and the same height as
        // the landscape one's width)
        let mut q = p;
        q.fit_aspect(9.0 / 16.0);
        assert!((q.diagonal_in() - 40.0).abs() < 0.01);
        // never past the ends
        for _ in 0..40 {
            p.step_size(true);
        }
        assert!(p.width_m <= 4.0);
    }

    #[test]
    fn rotation_roundtrip_and_old_files() {
        let mut p = Placement::new([0.0, 1.0, -1.0], 1.0);
        p.yaw = 0.7;
        p.pitch = -0.3;
        let r = p.rotation();
        let mut q = Placement::new([0.0; 3], 1.0);
        q.set_rotation(&r);
        assert!((q.yaw - 0.7).abs() < 1e-5 && (q.pitch + 0.3).abs() < 1e-5);
        // orthonormal
        let i = mat_mul(&r, &transpose(&r));
        assert!((0..3).all(|k| (i[k][k] - 1.0).abs() < 1e-5));
        // files written before pitch existed still load
        let old: Placement =
            serde_json::from_str(r#"{"pos":[0,1,2],"yaw":0.5,"width_m":1.0,"curvature":0.0}"#)
                .unwrap();
        assert_eq!(old.pitch, 0.0);
    }

    #[test]
    fn convert_from_standing_undoes_the_offset() {
        // standing = raw turned 90° and shifted
        let (sn, cs) = 1.0f32.sin_cos();
        let m = HmdMatrix34_t {
            m: [
                [cs, 0.0, sn, 1.0],
                [0.0, 1.0, 0.0, 0.5],
                [-sn, 0.0, cs, -2.0],
            ],
        };
        let mut raw = Placement::new([0.3, 1.2, -1.0], 1.0);
        raw.yaw = 0.2;
        // the same placement expressed in standing space
        let r = rotation_of(&m);
        let mut std_p = raw;
        std_p.pos =
            [0, 1, 2].map(|i| (0..3).map(|k| r[i][k] * raw.pos[k]).sum::<f32>() + m.m[i][3]);
        std_p.set_rotation(&mat_mul(&r, &raw.rotation()));
        let mut l = Layouts::default();
        l.screens.insert("a".into(), std_p);
        l.convert_from_standing(&m);
        let back = l.screens["a"];
        assert!(
            (0..3).all(|i| (back.pos[i] - raw.pos[i]).abs() < 1e-5),
            "{back:?}"
        );
        assert!((back.yaw - raw.yaw).abs() < 1e-5);
        assert_eq!(l.space, "room");
    }

    #[test]
    fn turning_a_display_keeps_its_size() {
        let mut p = Placement::new([0.0; 3], 0.96);
        p.fit_aspect(16.0 / 9.0);
        assert_eq!(p.width_m, 0.96);
        p.fit_aspect(16.0 / 9.0); // same shape again: unchanged
        assert_eq!(p.width_m, 0.96);
        p.fit_aspect(9.0 / 16.0); // now portrait: width = old height
        assert!((p.width_m - 0.54).abs() < 1e-4);
        p.fit_aspect(16.0 / 9.0); // and back
        assert!((p.width_m - 0.96).abs() < 1e-4);
    }

    #[test]
    fn layout_roundtrip() {
        let mut l = Layouts::default();
        l.screens.insert(
            Layouts::key("Mac", "Main"),
            Placement {
                pos: [1.0, 2.0, 3.0],
                yaw: 0.5,
                width_m: 1.2,
                curvature: 0.1,
                pitch: 0.0,
                aspect: 0.0,
            },
        );
        let b = serde_json::to_vec(&l).unwrap();
        let back: Layouts = serde_json::from_slice(&b).unwrap();
        assert_eq!(back.screens[&Layouts::key("Mac", "Main")].width_m, 1.2);
    }
}
