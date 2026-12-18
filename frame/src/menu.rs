//! The floating menu: pick a computer and a session (or start a new one), connect and
//! disconnect. Drag its header (the grip dots) to park it anywhere. It opens while the laser
//! is on it and folds down to one line when you point away.
//!
//! The panel is one raw image, redrawn only when what it shows changes (raw uploads are costly
//! for the compositor) and at most a few times a second.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;

use proto::HostSettings;

use crate::art::{self, Chip, INK, LAVENDER, WHITE};
use crate::layout::{self, Mat3, Placement};
use crate::openvr::{OverlayHandle, Vr, sys};

pub const MENU_W_PX: u32 = 640;
pub const MENU_W_M: f32 = 0.30;
/// Menus fading (the setting): how faded, how long the fade takes, and how long they stay
/// solid after the laser leaves them (or after they appear).
const MENU_FADED: f32 = 0.25;
const MENU_FADE_S: f32 = 0.3;
const MENU_LINGER: Duration = Duration::from_millis(2000);
const PAD: f32 = 22.0;
const ROW_H: f32 = 58.0;
const ROW_GAP: f32 = 10.0;
const HEADER_H: f32 = 74.0;
const SKY: [f32; 3] = [159.0, 216.0, 255.0];
const MINT: [f32; 3] = [158.0, 230.0, 196.0];
const PINK: [f32; 3] = [255.0, 179.0, 209.0];
const GOLD: [f32; 3] = [255.0, 214.0, 120.0];
const CORAL: [f32; 3] = [255.0, 128.0, 128.0];
use art::CARD;
const GREY: [f32; 3] = [110.0, 110.0, 120.0];

static FONT_BYTES: &[u8] = include_bytes!("../assets/NotoSans-Bold.ttf");

/// Text drawing with the bundled Noto Sans Bold.
pub struct Text {
    font: fontdue::Font,
}

impl Text {
    pub fn new() -> Self {
        let font = fontdue::Font::from_bytes(FONT_BYTES, fontdue::FontSettings::default())
            .expect("bundled font");
        Text { font }
    }

    pub fn width(&self, s: &str, px: f32) -> f32 {
        s.chars()
            .map(|c| self.font.metrics(c, px).advance_width)
            .sum()
    }

    /// `s` shortened with "…" to fit `max` pixels.
    pub fn fit(&self, s: &str, px: f32, max: f32) -> String {
        if self.width(s, px) <= max {
            return s.to_string();
        }
        let mut out: String = s.to_string();
        while !out.is_empty() && self.width(&format!("{out}…"), px) > max {
            out.pop();
        }
        format!("{}…", out.trim_end())
    }

    /// Draw `s` with its baseline at `baseline`, starting at `x`, into an RGBA image `w` wide.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        img: &mut [u8],
        w: u32,
        x: f32,
        baseline: f32,
        s: &str,
        px: f32,
        col: [f32; 3],
    ) {
        let h = img.len() as i32 / (w as i32 * 4);
        let mut pen = x;
        for c in s.chars() {
            let (m, bmp) = self.font.rasterize(c, px);
            let gx = (pen + m.xmin as f32).round() as i32;
            let gy = (baseline - m.height as f32 - m.ymin as f32).round() as i32;
            for row in 0..m.height as i32 {
                for colx in 0..m.width as i32 {
                    let (x, y) = (gx + colx, gy + row);
                    if x < 0 || y < 0 || x >= w as i32 || y >= h {
                        continue;
                    }
                    let k = bmp[(row * m.width as i32 + colx) as usize] as f32 / 255.0;
                    if k == 0.0 {
                        continue;
                    }
                    let o = ((y * w as i32 + x) * 4) as usize;
                    for i in 0..3 {
                        img[o + i] = (img[o + i] as f32 * (1.0 - k) + col[i] * k) as u8;
                    }
                    img[o + 3] = img[o + 3].max((k * 255.0) as u8);
                }
            }
            pen += m.advance_width;
        }
    }
}

/// The connection as the menu shows it.
#[derive(Clone, Debug, PartialEq)]
pub enum Conn {
    Idle,
    Connecting(String),
    Connected(String),
    /// Trying again after a failure (the reason).
    Retrying(String, String),
}

/// Which play space a session belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Star {
    None,
    /// The space you're in (its number).
    Here(u32),
    /// Another one.
    Elsewhere(u32),
}

/// A session as the menu lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRow {
    /// Its index in the saved sessions.
    pub i: usize,
    pub name: String,
    /// When it was last used.
    pub detail: String,
    pub star: Star,
}

/// The longest name the keyboard takes.
const NAME_MAX: usize = 24;

/// A session's new name, being typed.
#[derive(Clone, Debug, PartialEq)]
pub struct Typing {
    pub session: usize,
    pub text: String,
    pub shift: bool,
}

impl Typing {
    pub fn new(session: usize, name: &str) -> Self {
        Typing {
            session,
            text: name.into(),
            shift: name.is_empty(),
        }
    }

    /// A key tapped. A capital starts each word by itself.
    pub fn key(&mut self, c: char) {
        if self.text.chars().count() < NAME_MAX && !(c == ' ' && self.text.is_empty()) {
            self.text.push(if self.shift { c.to_ascii_uppercase() } else { c });
        }
        self.shift = self.text.is_empty() || self.text.ends_with(' ');
    }

    pub fn delete(&mut self) {
        self.text.pop();
        self.shift = self.text.is_empty() || self.text.ends_with(' ');
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.shift = true;
    }

    /// The name, if it is one.
    pub fn name(&self) -> Option<String> {
        let n = self.text.trim();
        (!n.is_empty()).then(|| n.to_string())
    }
}

/// A play area SteamVR keeps, as the play areas page shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct AreaRow {
    pub id: u64,
    /// "Play space 2" (a session is starred in it) or "Set up 18 Dec 10:58".
    pub name: String,
    /// "“Room” · 2.4 × 3.1 m".
    pub detail: String,
    /// The session starred in it.
    pub session: Option<String>,
    /// You're in it (it can't be removed).
    pub here: bool,
}

/// What the menu shows.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub hosts: Vec<String>,
    pub host: Option<String>,
    /// Every session, most recent first.
    pub sessions: Vec<SessionRow>,
    /// The sessions page (every session) instead of the main one.
    pub sessions_page: bool,
    /// Standing inside a play space SteamVR knows (only then can a session be starred).
    pub in_space: bool,
    /// The session already starred in the space you're in, if any.
    pub starred_here: Option<usize>,
    /// The laser is on this session's star: its tip shows.
    pub star_tip: Option<usize>,
    /// The page that asks before a star moves from one session to another (this one).
    pub confirm_star: Option<usize>,
    /// The play space you're in, in words.
    pub space: String,
    /// What starring a session just did, or why it couldn't.
    pub space_note: Option<String>,
    /// The page that asks before deleting a session that belongs to a play space.
    pub confirm_delete: Option<usize>,
    /// The rename page.
    pub typing: Option<Typing>,
    /// The highlighted session (None: "New session").
    pub session: Option<usize>,
    /// The session in use while connected (it can't be deleted then).
    pub active: Option<usize>,
    pub conn: Conn,
    pub collapsed: bool,
    pub armed_delete: Option<usize>,
    /// The settings page instead of the main one.
    pub settings: bool,
    /// The presets page.
    pub presets: bool,
    /// The preset in use (index into `layout::Preset::ALL`), None: arranged by hand.
    pub preset: Option<usize>,
    /// The Mac's settings (while connected).
    pub mac: Option<HostSettings>,
    pub bars_pinned: bool,
    /// None: unknown.
    pub autostart: Option<bool>,
    /// Drawn dark (also makes the panel redraw when it flips).
    pub dark: bool,
    /// The Mac's own screens are dark (its display is in the headset).
    pub headset_only: bool,
    /// The theme setting as shown ("Auto (dark)", "Light"…).
    pub theme: String,
    /// The headset's battery: percent, and whether it's charging (shown when folded).
    pub battery: Option<(u8, bool)>,
    /// The peek zones page.
    pub peek_page: bool,
    /// Peek zones on, and how many the session has.
    pub peek: bool,
    pub zones: usize,
    /// Zones are camera windows (else Room View peeks).
    pub zone_windows: bool,
    /// Full immersion on; its look (see `immersion::look_name`); why it can't be shown.
    /// Manage zones is on.
    pub managing: bool,
    pub immersion: bool,
    pub look: usize,
    /// The immersion panel's tab of looks (`immersion::tab_name`); what's happening with the
    /// look being loaded (a download's progress…).
    pub look_tab: usize,
    pub immersion_status: Option<String>,
    pub immersion_problem: Option<String>,
    pub window_problem: Option<String>,
    /// Why Room View can't be switched (Steam's debug port, the dashboard), if it can't.
    pub peek_problem: Option<String>,
    /// The update row's words ("Up to date", "Update to v0.5.1"…), and whether one is ready.
    pub update: String,
    pub update_ready: bool,
    /// Disconnect while the headset is off.
    pub off_when_removed: bool,
    /// Menus fade while the laser isn't on them.
    pub menu_fade: bool,
    /// Turning Full immersion's view (the panel shows only that), and whether this look has
    /// been turned (it can be reset).
    pub orienting: bool,
    pub look_turned: bool,
    /// The play areas page: SteamVR's play areas; the one asked about before removing it;
    /// whether the last one removed can be put back; what removing one did.
    pub areas_page: bool,
    pub areas: Vec<AreaRow>,
    pub confirm_area: Option<u64>,
    pub area_removed: bool,
    pub area_note: Option<String>,
}

/// Something on the panel that can be tapped.
#[derive(Clone, Debug, PartialEq)]
pub enum Hit {
    Header,
    /// Turn the app off (until it's started again from the dashboard or SteamVR restarts).
    Close,
    Host(String),
    Session(usize),
    NewSession,
    Delete(usize),
    /// Link a session to the play space you're in, or unlink it.
    Star(usize),
    /// The sessions page.
    SessionsPage,
    /// The star page's answers: move the star to this session, or leave it.
    ConfirmStar(usize),
    KeepStar,
    /// The delete page's answers.
    ConfirmDelete(usize),
    KeepSession,
    /// The rename page: open it for a session; its keys.
    Rename(usize),
    Key(char),
    Shift,
    Backspace,
    ClearName,
    SaveName,
    CancelRename,
    /// Bring every screen back around you (when they're lost or far away).
    Recenter,
    /// Held: everything (screens, peek zones, this menu) moves with the controller, as with a
    /// screen's move-all button.
    MoveAll,
    /// Arrange everything around you: the screens by the preset (the main one straight ahead),
    /// the peek zones and this menu, all facing you. Same as the screen bar's reset button.
    Arrange,
    Main,
    /// Open the settings page / back to the main page.
    Settings,
    Back,
    Mirror,
    VirtualMinus,
    VirtualPlus,
    Resolution,
    Quality,
    Bars,
    Autostart,
    Theme,
    /// Open the presets page; pick one (index into `layout::Preset::ALL`); arrange by hand.
    Presets,
    Preset(usize),
    PresetOff,
    /// Open the peek zones page; switch them on/off; add one; bring them all in front of you.
    PeekPage,
    PeekToggle,
    /// Full immersion on/off (also in the folded header); pick a look; a tab of looks (the
    /// looks are in the immersion panel).
    ImmersionToggle,
    Look(usize),
    LookTab(usize),
    AddZone,
    ZonesToMe,
    /// Manage zones on/off: zones show their frames and controls only then.
    ManageZones,
    /// The version row: install the newer release, or check again.
    Update,
    /// Menus fade, or are always solid.
    MenuFade,
    /// Turn Full immersion's view (everything else hides; drag the view or push the
    /// thumbstick); finished; back to how the look opens by itself.
    Orient,
    OrientDone,
    OrientReset,
    /// The play areas page; remove one (asks first); the answers; put back the last removed.
    AreasPage,
    ForgetArea(u64),
    ConfirmForget(u64),
    KeepArea,
    PutBackArea,
    /// Disconnect while the headset is off, or not.
    RemovedToggle,
}

type Rect = (f32, f32, f32, f32);

/// Draw the panel: RGBA image, its height, and the tappable areas.
pub fn render(text: &Text, v: &View) -> (Vec<u8>, u32, Vec<(Rect, Hit)>) {
    let w = MENU_W_PX as f32;
    let shadow = 8.0;
    let inner = (PAD, w - PAD - shadow);
    let mut hits: Vec<(Rect, Hit)> = Vec::new();
    let mut chips: Vec<Chip> = Vec::new();
    let mut labels: Vec<(f32, f32, String, f32, [f32; 3])> = Vec::new(); // x, baseline, text, px, colour
    let mut y = PAD;
    let mut segs: Vec<art::Seg> = Vec::new();
    // tooltips: drawn over everything else (rect, lines)
    let mut tips: Vec<(Rect, Vec<String>)> = Vec::new();

    // header: title (or, folded, where you are), and a fold mark
    let status = match &v.conn {
        Conn::Idle => "Not connected".to_string(),
        Conn::Connecting(h) => format!("Connecting to {h}…"),
        Conn::Connected(h) => {
            let s = v
                .active
                .and_then(|a| v.sessions.iter().find(|s| s.i == a))
                .map(|s| s.name.clone());
            match s {
                Some(s) => format!("{h} · {s}"),
                None => h.clone(),
            }
        }
        Conn::Retrying(h, _) => format!("Reaching {h}…"),
    };
    let title = if v.collapsed {
        status.clone()
    } else {
        "Frame Display".to_string()
    };
    chips.push((inner.0, y, inner.1, y + HEADER_H, 22.0, LAVENDER));
    let dot = match v.conn {
        Conn::Connected(_) => MINT,
        Conn::Idle => WHITE,
        _ => [255.0, 214.0, 170.0],
    };
    chips.push((
        inner.0 + 18.0,
        y + HEADER_H / 2.0 - 10.0,
        inner.0 + 38.0,
        y + HEADER_H / 2.0 + 10.0,
        10.0,
        dot,
    ));
    // folded: the headset's battery, before the grip dots
    let mut right_edge = inner.1 - 66.0;
    if v.collapsed
        && let Some((pct, charging)) = v.battery
    {
        let s = format!("{}{pct}%", if charging { "+" } else { "" });
        let bw = text.width(&s, 26.0);
        let col = if pct <= 15 && !charging {
            [200.0, 60.0, 70.0]
        } else {
            INK
        };
        labels.push((inner.1 - 72.0 - bw, y + HEADER_H / 2.0 + 10.0, s, 26.0, col));
        right_edge = inner.1 - 72.0 - bw - 14.0;
    }
    // the quick toggle for Full immersion (only while connected: otherwise, Connect)
    let (qs, qfill, qhit) = match &v.conn {
        Conn::Connected(_) => (
            "Immerse",
            if v.immersion { MINT } else { WHITE },
            Some(Hit::ImmersionToggle),
        ),
        Conn::Idle => ("Connect", SKY, Some(Hit::Main)),
        _ => ("Connecting…", WHITE, None),
    };
    let qw = text.width(qs, 22.0) + 32.0;
    let q = (right_edge - qw, y + 14.0, right_edge, y + HEADER_H - 14.0);
    chips.push((q.0, q.1, q.2, q.3, 18.0, qfill));
    labels.push((q.0 + 16.0, q.3 - 15.0, qs.into(), 22.0, INK));
    if let Some(h) = qhit {
        hits.push((q, h));
    }
    labels.push((
        inner.0 + 54.0,
        y + HEADER_H / 2.0 + 11.0,
        text.fit(&title, 30.0, q.0 - inner.0 - 66.0),
        30.0,
        INK,
    ));
    // grip: six dots, "drag me"
    let cy = y + HEADER_H / 2.0;
    for gx in [inner.1 - 50.0, inner.1 - 34.0] {
        for gy in [cy - 13.0, cy, cy + 13.0] {
            segs.push((gx, gy, gx, gy, 4.0));
        }
    }
    hits.push(((inner.0, y, inner.1, y + HEADER_H), Hit::Header));
    // folded, nothing follows the header: no gap under it
    y += HEADER_H + if v.collapsed { 0.0 } else { 22.0 };

    let named = |i: usize| v.sessions.iter().find(|s| s.i == i);
    if !v.collapsed && let Some(t) = &v.typing {
        rename_page(text, t, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed && let Some(s) = v.confirm_delete.and_then(named) {
        delete_page(text, s, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed
        && let Some(s) = v.confirm_star.and_then(named)
        && let Some(o) = v.starred_here.and_then(named)
    {
        star_page(text, s, o, v, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed && v.sessions_page {
        let tip = sessions_page(
            text, v, inner, &mut y, &mut chips, &mut hits, &mut labels, &mut segs,
        );
        if let Some(t) = tip {
            tips.push(t);
        }
    } else if !v.collapsed
        && let Some(a) = v.confirm_area.and_then(|id| v.areas.iter().find(|a| a.id == id))
    {
        forget_area_page(text, a, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed && v.areas_page {
        areas_page(text, v, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed && v.peek_page {
        peek_page(text, v, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed && v.presets {
        presets_page(text, v, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed && v.settings {
        settings_page(text, v, inner, &mut y, &mut chips, &mut hits, &mut labels);
    } else if !v.collapsed {
        let section = |labels: &mut Vec<_>, y: &mut f32, s: &str| {
            labels.push((inner.0 + 6.0, *y + 22.0, s.to_string(), 20.0, GREY));
            *y += 36.0;
        };
        let row = |chips: &mut Vec<Chip>,
                   hits: &mut Vec<(Rect, Hit)>,
                   y: &mut f32,
                   x1: f32,
                   fill,
                   hit| {
            chips.push((inner.0, *y, x1, *y + ROW_H, 14.0, fill));
            hits.push(((inner.0, *y, x1, *y + ROW_H), hit));
        };
        // computers
        section(&mut labels, &mut y, "COMPUTER");
        if v.hosts.is_empty() {
            labels.push((
                inner.0 + 6.0,
                y + 26.0,
                "Looking for your Mac…".into(),
                26.0,
                INK,
            ));
            labels.push((
                inner.0 + 6.0,
                y + 56.0,
                "Open Frame Display on it (same network).".into(),
                20.0,
                GREY,
            ));
            y += 72.0;
        }
        for h in &v.hosts {
            let on = v.host.as_deref() == Some(h);
            row(
                &mut chips,
                &mut hits,
                &mut y,
                inner.1,
                if on { SKY } else { WHITE },
                Hit::Host(h.clone()),
            );
            let connected = matches!(&v.conn, Conn::Connected(c) if c == h);
            let name = text.fit(h, 26.0, inner.1 - inner.0 - 150.0);
            labels.push((inner.0 + 20.0, y + 39.0, name, 26.0, INK));
            if connected {
                labels.push((inner.1 - 140.0, y + 37.0, "connected".into(), 20.0, INK));
            }
            y += ROW_H + ROW_GAP;
        }
        y += 12.0;
        // sessions: the one picked, and the way to all of them
        section(&mut labels, &mut y, "SESSION");
        row(&mut chips, &mut hits, &mut y, inner.1, WHITE, Hit::SessionsPage);
        let picked = v.session.and_then(named);
        let name = picked.map_or("New session".to_string(), |s| s.name.clone());
        let mark = matches!(picked.map(|s| s.star), Some(Star::Here(_)));
        let x = inner.0 + 20.0;
        if mark {
            star_glyph(&mut segs, x + 14.0, y + ROW_H / 2.0 + 1.0, true);
        }
        let x = if mark { x + 40.0 } else { x };
        let dw = text.width(&v.space, 20.0);
        let name = text.fit(&name, 26.0, inner.1 - 56.0 - dw - 20.0 - x);
        labels.push((x, y + 39.0, name, 26.0, INK));
        labels.push((inner.1 - 56.0 - dw, y + 37.0, v.space.clone(), 20.0, GREY));
        labels.push((inner.1 - 44.0, y + 39.0, "›".into(), 30.0, INK));
        y += ROW_H + ROW_GAP;
        if let Some(note) = &v.space_note {
            for line in wrap(text, note, 20.0, inner.1 - inner.0 - 12.0) {
                labels.push((inner.0 + 6.0, y + 20.0, line, 20.0, INK));
                y += 28.0;
            }
            y += 6.0;
        }
        y += 14.0;
        // presets
        chips.push((inner.0, y, inner.1, y + ROW_H, 14.0, WHITE));
        hits.push(((inner.0, y, inner.1, y + ROW_H), Hit::Presets));
        labels.push((inner.0 + 20.0, y + 39.0, "Presets".into(), 26.0, INK));
        let cur = v
            .preset
            .map_or("By hand", |i| crate::layout::Preset::ALL[i].name());
        let cw = text.width(cur, 20.0);
        labels.push((inner.1 - 56.0 - cw, y + 37.0, cur.into(), 20.0, GREY));
        labels.push((inner.1 - 44.0, y + 39.0, "›".into(), 30.0, INK));
        y += ROW_H + ROW_GAP;
        // Full immersion on/off (part of the session: connect first); its looks and peek
        // zones are in its panel
        let (cur, fill, live) = match &v.conn {
            Conn::Connected(_) if v.immersion => ("On", MINT, true),
            Conn::Connected(_) => ("Off", WHITE, true),
            Conn::Idle => ("Connect first", WHITE, false),
            _ => ("…", WHITE, false),
        };
        chips.push((inner.0, y, inner.1, y + ROW_H, 14.0, fill));
        if live {
            hits.push(((inner.0, y, inner.1, y + ROW_H), Hit::ImmersionToggle));
        }
        labels.push((inner.0 + 20.0, y + 39.0, "Full immersion".into(), 26.0, INK));
        let cw = text.width(cur, 22.0);
        let col = if live { INK } else { GREY };
        labels.push((inner.1 - 20.0 - cw, y + 37.0, cur.into(), 22.0, col));
        y += ROW_H + ROW_GAP;
        // settings
        chips.push((
            inner.0,
            y,
            inner.1,
            y + ROW_H,
            14.0,
            if v.update_ready { MINT } else { WHITE },
        ));
        hits.push(((inner.0, y, inner.1, y + ROW_H), Hit::Settings));
        labels.push((inner.0 + 20.0, y + 39.0, "Settings".into(), 26.0, INK));
        if v.update_ready {
            let s = "Update available";
            let sw = text.width(s, 20.0);
            labels.push((inner.1 - 56.0 - sw, y + 37.0, s.into(), 20.0, INK));
        }
        labels.push((inner.1 - 44.0, y + 39.0, "›".into(), 30.0, INK));
        y += ROW_H + ROW_GAP + 14.0;

        // what is happening, and the main button
        let (line, button, fill) = match &v.conn {
            Conn::Idle => (
                if v.hosts.is_empty() {
                    String::new()
                } else {
                    "Pick a computer and a session.".into()
                },
                "Connect",
                SKY,
            ),
            Conn::Connecting(h) => (format!("Connecting to {h}…"), "Cancel", PINK),
            Conn::Connected(h) if v.headset_only => (
                format!("Headset only: {h}'s screens are off."),
                "Disconnect",
                PINK,
            ),
            Conn::Connected(h) => (format!("Connected to {h}."), "Disconnect", PINK),
            Conn::Retrying(h, why) => (format!("Can't reach {h}: {why}"), "Cancel", PINK),
        };
        if !line.is_empty() {
            labels.push((
                inner.0 + 6.0,
                y + 24.0,
                text.fit(&line, 22.0, inner.1 - inner.0 - 12.0),
                22.0,
                INK,
            ));
            y += 44.0;
        }
        let bh = 74.0;
        if matches!(v.conn, Conn::Connected(_)) {
            // quick buttons: bring the screens back as they are, arrange everything, or hold
            // and drag to move it all
            let a = inner.0 + (inner.1 - inner.0) * 0.44;
            let b = inner.0 + (inner.1 - inner.0) * 0.72;
            for (x0, x1, s, hit) in [
                (inner.0, a - 6.0, "Bring to me", Hit::Recenter),
                (a + 6.0, b - 6.0, "Arrange", Hit::Arrange),
                (b + 6.0, inner.1, "Move all", Hit::MoveAll),
            ] {
                chips.push((x0, y, x1, y + bh, 20.0, SKY));
                hits.push(((x0, y, x1, y + bh), hit));
                let s = text.fit(s, 26.0, x1 - x0 - 24.0);
                let rw = text.width(&s, 26.0);
                labels.push(((x0 + x1) / 2.0 - rw / 2.0, y + 46.0, s, 26.0, INK));
            }
            y += bh + 14.0;
        }
        // Connect / Disconnect, and beside it × to turn the app off
        let right = inner.1 - bh - 12.0;
        chips.push((inner.0, y, right, y + bh, 20.0, fill));
        hits.push(((inner.0, y, right, y + bh), Hit::Main));
        chips.push((
            right + 12.0,
            y,
            inner.1,
            y + bh,
            20.0,
            [255.0, 196.0, 210.0],
        ));
        hits.push(((right + 12.0, y, inner.1, y + bh), Hit::Close));
        let (mx, my, d) = ((right + 12.0 + inner.1) / 2.0, y + bh / 2.0, 12.0);
        segs.push((mx - d, my - d, mx + d, my + d, 4.0));
        segs.push((mx - d, my + d, mx + d, my - d, 4.0));
        let bw = text.width(button, 32.0);
        labels.push((
            (inner.0 + right) / 2.0 - bw / 2.0,
            y + 49.0,
            button.into(),
            32.0,
            INK,
        ));
        y += bh + 6.0;
    }
    // tooltips cover what's under them
    for ((x0, y0, x1, y1), lines) in tips {
        let inside =
            |x: f32, yy: f32| x >= x0 - 4.0 && x <= x1 + 4.0 && yy >= y0 - 4.0 && yy <= y1 + 30.0;
        labels.retain(|(x, base, ..)| !inside(*x + 4.0, *base));
        segs.retain(|(ax, ay, bx, by, _)| !inside(*ax, *ay) && !inside(*bx, *by));
        chips.push((x0, y0, x1, y1, 14.0, GOLD));
        let top = y0 + ((y1 - y0) - lines.len() as f32 * 28.0) / 2.0;
        for (k, line) in lines.into_iter().enumerate() {
            labels.push((x0 + 18.0, top + 22.0 + k as f32 * 28.0, line, 21.0, INK));
        }
    }
    let (img, h_px) = paint_card(text, chips, &segs, labels, y);
    (img, h_px, hits)
}

/// Every session: the ones of the play space you're in first, then the ones of none, then the
/// other spaces'. Star, name, rename, delete. A tooltip for the star the laser is on.
#[allow(clippy::too_many_arguments)]
fn sessions_page(
    text: &Text,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
    segs: &mut Vec<art::Seg>,
) -> Option<(Rect, Vec<String>)> {
    labels.push((inner.0 + 6.0, *y + 22.0, "SESSIONS".into(), 20.0, GREY));
    let sw = text.width(&v.space, 20.0);
    labels.push((inner.1 - 6.0 - sw, *y + 22.0, v.space.clone(), 20.0, GREY));
    *y += 36.0;
    let mut list: Vec<&SessionRow> = v.sessions.iter().collect();
    // (stable: most recent first within each)
    list.sort_by_key(|s| match s.star {
        Star::Here(_) => (0, 0),
        Star::None => (1, 0),
        Star::Elsewhere(n) => (2, n),
    });
    let b = ROW_H; // the buttons are square
    let gap = 8.0;
    let mut tip = None;
    for s in list {
        let (i, on) = (s.i, v.session == Some(s.i));
        let deletable = v.active != Some(i) || v.conn == Conn::Idle;
        // [ star ][ name … when ][ rename ][ × ]
        let starred = s.star != Star::None;
        let here = matches!(s.star, Star::Here(_));
        // starring needs a play space; unstarring doesn't
        let can = starred || v.in_space;
        let star = (inner.0, *y, inner.0 + b, *y + b);
        let fill = if here {
            GOLD
        } else if can {
            WHITE
        } else {
            art::CARD
        };
        chips.push((star.0, star.1, star.2, star.3, 14.0, fill));
        hits.push((star, Hit::Star(i)));
        star_glyph(segs, star.0 + b / 2.0, *y + b / 2.0 + 1.0, starred);
        if v.star_tip == Some(i) {
            let words = star_tip(s, v, &|k| {
                v.sessions.iter().find(|r| r.i == k).map(|r| r.name.clone())
            });
            let lines = wrap(text, &words, 21.0, inner.1 - inner.0 - 40.0);
            // (at least a row: it covers the row under it whole)
            let h = (18.0 + lines.len() as f32 * 28.0).max(ROW_H);
            let top = *y + b + ROW_GAP / 2.0;
            tip = Some(((inner.0, top, inner.1, top + h), lines));
        }
        let x0 = star.2 + gap;
        let pen = inner.1 - b - if deletable { b + gap } else { 0.0 };
        let x1 = pen - gap;
        chips.push((x0, *y, x1, *y + b, 14.0, if on { MINT } else { WHITE }));
        hits.push(((x0, *y, x1, *y + b), Hit::Session(i)));
        let detail = match s.star {
            Star::Elsewhere(n) => format!("space {n}"),
            Star::Here(n) => format!("space {n} · here"),
            Star::None => s.detail.clone(),
        };
        let dw = text.width(&detail, 18.0);
        let name = text.fit(&s.name, 26.0, x1 - x0 - dw - 46.0);
        labels.push((x0 + 16.0, *y + 39.0, name, 26.0, INK));
        labels.push((x1 - 14.0 - dw, *y + 37.0, detail, 18.0, GREY));
        chips.push((pen, *y, pen + b, *y + b, 14.0, WHITE));
        hits.push(((pen, *y, pen + b, *y + b), Hit::Rename(i)));
        pencil_glyph(segs, pen + b / 2.0, *y + b / 2.0);
        if deletable {
            let armed = v.armed_delete == Some(i);
            let x = inner.1 - b;
            chips.push((x, *y, x + b, *y + b, 14.0, if armed { CORAL } else { PINK }));
            hits.push(((x, *y, x + b, *y + b), Hit::Delete(i)));
            let mark = if armed { "?" } else { "×" };
            let mw = text.width(mark, 30.0);
            labels.push((x + b / 2.0 - mw / 2.0, *y + 40.0, mark.into(), 30.0, INK));
        }
        *y += ROW_H + ROW_GAP;
    }
    let on = v.session.is_none();
    chips.push((inner.0, *y, inner.1, *y + ROW_H, 14.0, if on { MINT } else { WHITE }));
    hits.push(((inner.0, *y, inner.1, *y + ROW_H), Hit::NewSession));
    labels.push((inner.0 + 20.0, *y + 39.0, "+  New session".into(), 26.0, INK));
    *y += ROW_H + ROW_GAP;
    if let Some(note) = &v.space_note {
        for line in wrap(text, note, 20.0, inner.1 - inner.0 - 12.0) {
            labels.push((inner.0 + 6.0, *y + 20.0, line, 20.0, INK));
            *y += 28.0;
        }
        *y += 6.0;
    }
    // room for a tip under the last row
    *y += 10.0;
    let bh = 64.0;
    button(
        text,
        ((inner.0, *y, inner.1, *y + bh), "Back", 28.0, LAVENDER, Hit::Back),
        chips,
        hits,
        labels,
    );
    *y += bh + 6.0;
    tip
}

/// What tapping a session's star does, in words.
fn star_tip(s: &SessionRow, v: &View, name: &dyn Fn(usize) -> Option<String>) -> String {
    match s.star {
        Star::Here(n) => format!("Unstar: stop opening it when you enter play space {n} (the one you're in)."),
        Star::Elsewhere(n) => format!("Starred in play space {n}. Tap to unstar it."),
        Star::None if !v.in_space => {
            "Stand inside a play space to star a session: it then opens whenever you enter that space."
                .into()
        }
        Star::None => match v.starred_here.and_then(name) {
            Some(o) => format!("Star: open this session here instead of “{o}”."),
            None => "Star: open this session whenever you enter this play space.".into(),
        },
    }
}

/// Moving a play space's star from one session to another: ask first.
#[allow(clippy::too_many_arguments)]
fn star_page(
    text: &Text,
    s: &SessionRow,
    other: &SessionRow,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "STAR SESSION".into(), 20.0, GREY));
    *y += 40.0;
    let max = inner.1 - inner.0 - 12.0;
    let _ = v;
    let space = match other.star {
        Star::Here(n) => format!("play space {n}, the one you're in"),
        _ => "the play space you're in".into(),
    };
    let words = format!(
        "“{}” opens in {space}. Switch it to “{}”? “{}” then no longer opens here by itself.",
        other.name, s.name, other.name
    );
    for line in wrap(text, &words, 24.0, max) {
        labels.push((inner.0 + 6.0, *y + 24.0, line, 24.0, INK));
        *y += 34.0;
    }
    *y += 16.0;
    let (bh, mid) = (74.0, (inner.0 + inner.1) / 2.0);
    for (x0, x1, word, fill, hit) in [
        (inner.0, mid - 6.0, "Cancel", LAVENDER, Hit::KeepStar),
        (mid + 6.0, inner.1, "Switch", GOLD, Hit::ConfirmStar(s.i)),
    ] {
        let b = ((x0, *y, x1, *y + bh), word, 30.0, fill, hit);
        button(text, b, chips, hits, labels);
    }
    *y += bh + 6.0;
}

/// The card behind it all, the chips, and the words on them: the image and its height.
fn paint_card(
    text: &Text,
    chips: Vec<Chip>,
    segs: &[art::Seg],
    labels: Vec<Label>,
    y: f32,
) -> (Vec<u8>, u32) {
    let w = MENU_W_PX as f32;
    let (shadow, border) = (8.0, 5.0);
    let h_px = (y + PAD + shadow).ceil() as u32;
    let mut all: Vec<Chip> = vec![(
        6.0,
        6.0,
        w - shadow - 2.0,
        h_px as f32 - shadow - 2.0,
        28.0,
        CARD,
    )];
    all.extend(chips);
    let mut img = art::paint(MENU_W_PX, h_px, &all, segs, 6.0, border);
    for (x, base, s, px, col) in labels {
        // black and grey text follow the theme of what they sit on (pastels keep black)
        let under = art::fill_at(&all[1..], x + 2.0, base - px * 0.3);
        let col = if col == INK {
            art::ink_on(under)
        } else if col == GREY {
            art::grey_on(under)
        } else {
            col
        };
        text.draw(&mut img, MENU_W_PX, x, base, &s, px, col);
    }
    (img, h_px)
}

type Label = (f32, f32, String, f32, [f32; 3]);

/// A five-pointed star: an outline, or filled.
fn star_glyph(segs: &mut Vec<art::Seg>, cx: f32, cy: f32, filled: bool) {
    let pt = |k: usize, r: f32| {
        let a = std::f32::consts::PI * (k as f32 / 5.0 - 0.5);
        (cx + r * a.cos(), cy + r * a.sin())
    };
    let corner = |k: usize| pt(k, if k.is_multiple_of(2) { 17.0 } else { 7.5 });
    for k in 0..10 {
        let (a, b) = (corner(k), corner(k + 1));
        segs.push((a.0, a.1, b.0, b.1, 2.0));
        if filled {
            // thick spokes to the points fill it
            let half = ((cx + a.0) / 2.0, (cy + a.1) / 2.0);
            segs.push((cx, cy, half.0, half.1, 5.0));
            segs.push((cx, cy, a.0, a.1, 2.5));
        }
    }
}

/// A pencil: rename.
fn pencil_glyph(segs: &mut Vec<art::Seg>, cx: f32, cy: f32) {
    // along the diagonal: a (across), l (from the tip up to the end)
    let p = |a: f32, l: f32| {
        let d = std::f32::consts::FRAC_1_SQRT_2;
        (cx - 12.0 + (l + a) * d, cy + 12.0 - (l - a) * d)
    };
    for (a, b) in [
        (p(0.0, 0.0), p(-5.0, 9.0)),
        (p(0.0, 0.0), p(5.0, 9.0)),
        (p(-5.0, 9.0), p(5.0, 9.0)),
        (p(-5.0, 9.0), p(-5.0, 34.0)),
        (p(5.0, 9.0), p(5.0, 34.0)),
        (p(-5.0, 34.0), p(5.0, 34.0)),
        (p(-5.0, 27.0), p(5.0, 27.0)),
    ] {
        segs.push((a.0, a.1, b.0, b.1, 1.8));
    }
}

/// `s` in lines of at most `max` pixels, broken between words.
fn wrap(text: &Text, s: &str, px: f32, max: f32) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in s.split(' ') {
        let line = lines.last_mut().unwrap();
        let longer = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if line.is_empty() || text.width(&longer, px) <= max {
            *line = longer;
        } else {
            lines.push(word.to_string());
        }
    }
    lines.into_iter().map(|l| text.fit(&l, px, max)).collect()
}

/// A button: its chip, its tappable area, and its word in the middle.
fn button(
    text: &Text,
    (rect, word, px, fill, hit): (Rect, &str, f32, [f32; 3], Hit),
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    let (x0, y0, x1, y1) = rect;
    chips.push((x0, y0, x1, y1, 12.0, fill));
    hits.push((rect, hit));
    let w = text.width(word, px);
    let base = (y0 + y1) / 2.0 + px * 0.36;
    labels.push(((x0 + x1) / 2.0 - w / 2.0, base, word.into(), px, INK));
}

/// Deleting a session that belongs to a play space: say so first.
/// SteamVR's play areas, to remove the ones you don't use (Steam has no button for it).
fn areas_page(
    text: &Text,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "PLAY AREAS".into(), 20.0, GREY));
    *y += 36.0;
    let max = inner.1 - inner.0 - 12.0;
    let (b, h) = (ROW_H, 74.0);
    if v.areas.is_empty() {
        labels.push((inner.0 + 6.0, *y + 24.0, "SteamVR has none set up.".into(), 22.0, GREY));
        *y += 40.0;
    }
    for a in &v.areas {
        // [ name / size … ][ × ] (not the one you're in, nor the last one)
        let removable = !a.here && v.areas.len() > 1;
        let x1 = if removable { inner.1 - b - ROW_GAP } else { inner.1 };
        chips.push((inner.0, *y, x1, *y + h, 14.0, if a.here { GOLD } else { WHITE }));
        let room = x1 - inner.0 - 36.0;
        labels.push((inner.0 + 18.0, *y + 32.0, text.fit(&a.name, 24.0, room), 24.0, INK));
        let detail = if a.here {
            format!("{} · you're in it", a.detail)
        } else {
            a.detail.clone()
        };
        labels.push((inner.0 + 18.0, *y + 60.0, text.fit(&detail, 18.0, room), 18.0, GREY));
        if removable {
            let r = (inner.1 - b, *y + (h - b) / 2.0, inner.1, *y + (h + b) / 2.0);
            button(text, (r, "×", 30.0, PINK, Hit::ForgetArea(a.id)), chips, hits, labels);
        }
        *y += h + ROW_GAP;
    }
    if let Some(note) = &v.area_note {
        for line in wrap(text, note, 20.0, max) {
            labels.push((inner.0 + 6.0, *y + 20.0, line, 20.0, INK));
            *y += 28.0;
        }
        *y += 6.0;
    }
    if v.area_removed {
        let r = (inner.0, *y, inner.1, *y + ROW_H);
        button(text, (r, "Put back the last one removed", 24.0, SKY, Hit::PutBackArea), chips, hits, labels);
        *y += ROW_H + ROW_GAP;
    }
    let about = "Steam has no button to remove play areas. The one you're in can't be removed.";
    for line in wrap(text, about, 19.0, max) {
        labels.push((inner.0 + 6.0, *y + 20.0, line, 19.0, GREY));
        *y += 26.0;
    }
    *y += 12.0;
    let bh = 64.0;
    let r = (inner.0, *y, inner.1, *y + bh);
    button(text, (r, "Back", 28.0, LAVENDER, Hit::Back), chips, hits, labels);
    *y += bh + 6.0;
}

/// Asks before removing a play area.
fn forget_area_page(
    text: &Text,
    a: &AreaRow,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "REMOVE PLAY AREA".into(), 20.0, GREY));
    *y += 40.0;
    let max = inner.1 - inner.0 - 12.0;
    let q = text.fit(&a.name, 30.0, max - text.width("Remove ?", 30.0));
    labels.push((inner.0 + 6.0, *y + 30.0, format!("Remove {q}?"), 30.0, INK));
    *y += 52.0;
    let star = a.session.as_ref().map_or(String::new(), |s| {
        format!("“{s}” loses its star: it won't open there by itself any more. ")
    });
    let warning = format!(
        "SteamVR forgets its boundary and its map of the room ({}). {star}You can put it \
         back from the play areas page until you remove another one.",
        a.detail
    );
    for line in wrap(text, &warning, 22.0, max) {
        labels.push((inner.0 + 6.0, *y + 22.0, line, 22.0, INK));
        *y += 32.0;
    }
    *y += 16.0;
    let (bh, mid) = (74.0, (inner.0 + inner.1) / 2.0);
    for (x0, x1, word, fill, hit) in [
        (inner.0, mid - 6.0, "Keep it", LAVENDER, Hit::KeepArea),
        (mid + 6.0, inner.1, "Remove", CORAL, Hit::ConfirmForget(a.id)),
    ] {
        let b = ((x0, *y, x1, *y + bh), word, 30.0, fill, hit);
        button(text, b, chips, hits, labels);
    }
    *y += bh + 6.0;
}

fn delete_page(
    text: &Text,
    s: &SessionRow,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "DELETE SESSION".into(), 20.0, GREY));
    *y += 40.0;
    let max = inner.1 - inner.0 - 12.0;
    let q = text.fit(&s.name, 30.0, max - text.width("Delete “”?", 30.0));
    labels.push((inner.0 + 6.0, *y + 30.0, format!("Delete “{q}”?"), 30.0, INK));
    *y += 52.0;
    let from = match s.star {
        Star::Here(n) => format!("It will be removed from play space {n}, the one you're in."),
        Star::Elsewhere(n) => format!("It will be removed from play space {n}."),
        Star::None => String::new(),
    };
    let warning = format!(
        "{from} Nothing will open there by itself until you star another session in it. \
         The play space itself stays in SteamVR."
    );
    for line in wrap(text, warning.trim(), 22.0, max) {
        labels.push((inner.0 + 6.0, *y + 22.0, line, 22.0, INK));
        *y += 32.0;
    }
    *y += 16.0;
    let (bh, mid) = (74.0, (inner.0 + inner.1) / 2.0);
    for (x0, x1, word, fill, hit) in [
        (inner.0, mid - 6.0, "Keep it", LAVENDER, Hit::KeepSession),
        (mid + 6.0, inner.1, "Delete", CORAL, Hit::ConfirmDelete(s.i)),
    ] {
        let b = ((x0, *y, x1, *y + bh), word, 30.0, fill, hit);
        button(text, b, chips, hits, labels);
    }
    *y += bh + 6.0;
}

/// The rename page: the name, and a keyboard for the laser.
fn rename_page(
    text: &Text,
    t: &Typing,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "RENAME SESSION".into(), 20.0, GREY));
    *y += 36.0;
    let width = inner.1 - inner.0;
    let (kh, gap) = (54.0, 6.0);
    // the name (its end, if it's too long to fit), and a button to start over
    let clear = inner.1 - 92.0;
    chips.push((inner.0, *y, clear - gap, *y + ROW_H, 14.0, WHITE));
    let mut shown = format!("{}|", t.text);
    while text.width(&shown, 28.0) > clear - inner.0 - 40.0 {
        shown.remove(0);
    }
    labels.push((inner.0 + 16.0, *y + 39.0, shown, 28.0, INK));
    let b = ((clear, *y, inner.1, *y + ROW_H), "Clear", 22.0, PINK, Hit::ClearName);
    button(text, b, chips, hits, labels);
    *y += ROW_H + 14.0;
    let kw = (width - gap * 9.0) / 10.0;
    for keys in ["1234567890", "qwertyuiop", "asdfghjkl'", "zxcvbnm-&."] {
        for (k, c) in keys.chars().enumerate() {
            let x = inner.0 + k as f32 * (kw + gap);
            let up = if t.shift { c.to_ascii_uppercase() } else { c };
            let r = (x, *y, x + kw, *y + kh);
            let b = (r, &*up.to_string(), 26.0, WHITE, Hit::Key(c));
            button(text, b, chips, hits, labels);
        }
        *y += kh + gap;
    }
    let side = 130.0;
    for (x0, x1, word, fill, hit) in [
        (inner.0, inner.0 + side, "Shift", if t.shift { MINT } else { WHITE }, Hit::Shift),
        (inner.0 + side + gap, inner.1 - side - gap, "Space", WHITE, Hit::Key(' ')),
        (inner.1 - side, inner.1, "Delete", WHITE, Hit::Backspace),
    ] {
        let b = ((x0, *y, x1, *y + kh), word, 22.0, fill, hit);
        button(text, b, chips, hits, labels);
    }
    *y += kh + 18.0;
    let (bh, mid) = (74.0, (inner.0 + inner.1) / 2.0);
    let save = if t.name().is_some() { MINT } else { WHITE };
    for (x0, x1, word, fill, hit) in [
        (inner.0, mid - 6.0, "Cancel", LAVENDER, Hit::CancelRename),
        (mid + 6.0, inner.1, "Save", save, Hit::SaveName),
    ] {
        let b = ((x0, *y, x1, *y + bh), word, 30.0, fill, hit);
        button(text, b, chips, hits, labels);
    }
    *y += bh + 6.0;
}

/// The presets page: ready-made arrangements, kept as screens are added and removed.
fn presets_page(
    text: &Text,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "PRESETS".into(), 20.0, GREY));
    *y += 36.0;
    let rows = crate::layout::Preset::ALL
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name(), v.preset == Some(i), Hit::Preset(i)))
        .chain([("By hand", v.preset.is_none(), Hit::PresetOff)]);
    for (name, on, hit) in rows {
        chips.push((
            inner.0,
            *y,
            inner.1,
            *y + ROW_H,
            14.0,
            if on { MINT } else { WHITE },
        ));
        hits.push(((inner.0, *y, inner.1, *y + ROW_H), hit));
        labels.push((inner.0 + 20.0, *y + 38.0, name.into(), 24.0, INK));
        if on {
            let w = text.width("On", 22.0);
            labels.push((inner.1 - 20.0 - w, *y + 37.0, "On".into(), 22.0, INK));
        }
        *y += ROW_H + ROW_GAP;
    }
    labels.push((
        inner.0 + 6.0,
        *y + 22.0,
        text.fit(
            "Adding or removing screens re-arranges them.",
            19.0,
            inner.1 - inner.0 - 12.0,
        ),
        19.0,
        GREY,
    ));
    labels.push((
        inner.0 + 6.0,
        *y + 46.0,
        text.fit(
            "Moving a screen yourself switches to By hand.",
            19.0,
            inner.1 - inner.0 - 12.0,
        ),
        19.0,
        GREY,
    ));
    *y += 70.0;
    let bh = 74.0;
    chips.push((inner.0, *y, inner.1, *y + bh, 20.0, LAVENDER));
    hits.push(((inner.0, *y, inner.1, *y + bh), Hit::Back));
    let bw = text.width("Back", 32.0);
    labels.push((
        (inner.0 + inner.1) / 2.0 - bw / 2.0,
        *y + 49.0,
        "Back".into(),
        32.0,
        INK,
    ));
    *y += bh + 6.0;
}

/// The peek zones page: on/off, add one, bring them to you.
fn peek_page(
    text: &Text,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    labels.push((inner.0 + 6.0, *y + 22.0, "PEEK ZONES".into(), 20.0, GREY));
    *y += 36.0;
    let mut row = |chips: &mut Vec<Chip>,
                   hits: &mut Vec<(Rect, Hit)>,
                   labels: &mut Vec<Label>,
                   name: &str,
                   value: &str,
                   on: bool,
                   hit: Hit| {
        chips.push((
            inner.0,
            *y,
            inner.1,
            *y + ROW_H,
            14.0,
            if on { MINT } else { WHITE },
        ));
        hits.push(((inner.0, *y, inner.1, *y + ROW_H), hit));
        labels.push((inner.0 + 20.0, *y + 38.0, name.into(), 24.0, INK));
        if !value.is_empty() {
            let w = text.width(value, 22.0);
            labels.push((inner.1 - 20.0 - w, *y + 37.0, value.into(), 22.0, INK));
        }
        *y += ROW_H + ROW_GAP;
    };
    row(
        chips,
        hits,
        labels,
        "Peek zones",
        if v.peek { "On" } else { "Off" },
        v.peek,
        Hit::PeekToggle,
    );
    row(
        chips,
        hits,
        labels,
        "Manage zones",
        if v.managing { "On" } else { "Off" },
        v.managing,
        Hit::ManageZones,
    );
    row(
        chips,
        hits,
        labels,
        "+  Add a zone",
        "",
        false,
        Hit::AddZone,
    );
    if v.zones > 0 {
        row(
            chips,
            hits,
            labels,
            "Bring zones to me",
            "",
            false,
            Hit::ZonesToMe,
        );
    }
    let mut note = |s: &str, col: [f32; 3]| {
        labels.push((
            inner.0 + 6.0,
            *y + 22.0,
            text.fit(s, 19.0, inner.1 - inner.0 - 12.0),
            19.0,
            col,
        ));
        *y += 26.0;
    };
    note("Put a zone over your keyboard or mouse.", GREY);
    if v.immersion {
        note("Full immersion is on: zones are holes", GREY);
        note("to the room.", GREY);
    } else if v.zone_windows {
        note("Each zone is a live window to the room.", GREY);
    } else {
        note("Look at it and the room shows (Room View).", GREY);
    }
    if v.managing {
        note("Trigger on a zone: drag it. Thumbstick: width", GREY);
        note("and height, or tilt and turn: the button", GREY);
        note("under it switches. Pull a corner to resize.", GREY);
    } else {
        note("Manage zones to move, size or remove them.", GREY);
    }
    if v.zone_windows
        && let Some(p) = &v.window_problem
    {
        note(&format!("No camera: {p}"), [200.0, 60.0, 70.0]);
    } else if !v.zone_windows
        && let Some(p) = &v.peek_problem
    {
        note(&format!("Can't switch Room View: {p}"), [200.0, 60.0, 70.0]);
    }
    *y += 14.0;
    let bh = 74.0;
    chips.push((inner.0, *y, inner.1, *y + bh, 20.0, LAVENDER));
    hits.push(((inner.0, *y, inner.1, *y + bh), Hit::Back));
    let bw = text.width("Back", 32.0);
    labels.push((
        (inner.0 + inner.1) / 2.0 - bw / 2.0,
        *y + 49.0,
        "Back".into(),
        32.0,
        INK,
    ));
    *y += bh + 6.0;
}

/// The immersion page: Full immersion on/off, and its look.
fn looks_section(
    text: &Text,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    // tabs: the drawn looks, the built-in photos, then the downloadable ones by kind
    use crate::immersion::{download_mb, look_name, tab_count, tab_looks, tab_name};
    let (per_row, tab_h, gap) = (3usize, 46.0, 8.0);
    let tw = (inner.1 - inner.0 - gap * (per_row - 1) as f32) / per_row as f32;
    for t in 0..tab_count() {
        let (col, row) = (t % per_row, t / per_row);
        let x0 = inner.0 + col as f32 * (tw + gap);
        let ty = *y + row as f32 * (tab_h + gap);
        let on = t == v.look_tab;
        chips.push((x0, ty, x0 + tw, ty + tab_h, 12.0, if on { LAVENDER } else { WHITE }));
        hits.push(((x0, ty, x0 + tw, ty + tab_h), Hit::LookTab(t)));
        let name = text.fit(tab_name(t), 20.0, tw - 16.0);
        let nw = text.width(&name, 20.0);
        labels.push((x0 + tw / 2.0 - nw / 2.0, ty + 31.0, name, 20.0, INK));
    }
    *y += tab_count().div_ceil(per_row) as f32 * (tab_h + gap) + 8.0;
    // the tab's looks, two columns (the ones still to download say how big they are)
    let gap = 10.0;
    let cw = (inner.1 - inner.0 - gap) / 2.0;
    let looks = tab_looks(v.look_tab);
    for (n, &i) in looks.iter().enumerate() {
        let col = n % 2;
        let x0 = inner.0 + col as f32 * (cw + gap);
        let on = v.look == i;
        chips.push((x0, *y, x0 + cw, *y + ROW_H, 14.0, if on { SKY } else { WHITE }));
        hits.push(((x0, *y, x0 + cw, *y + ROW_H), Hit::Look(i)));
        let size = download_mb(i).map(|mb| format!("{mb} MB"));
        let sw = size.as_ref().map_or(0.0, |s| text.width(s, 16.0) + 10.0);
        labels.push((
            x0 + 18.0,
            *y + 38.0,
            text.fit(look_name(i), 22.0, cw - 30.0 - sw),
            22.0,
            INK,
        ));
        if let Some(s) = size {
            labels.push((x0 + cw - 12.0 - (sw - 10.0), *y + 36.0, s, 16.0, GREY));
        }
        if col == 1 || n + 1 == looks.len() {
            *y += ROW_H + ROW_GAP;
        }
    }
    if v.look_tab >= 2 {
        for s in [
            "Photos: Poly Haven (CC0). Each downloads the first",
            "time you pick it, then it's kept on the headset.",
        ] {
            let s = text.fit(s, 17.0, inner.1 - inner.0 - 12.0);
            labels.push((inner.0 + 6.0, *y + 20.0, s, 17.0, GREY));
            *y += 24.0;
        }
        *y += 6.0;
    }
    if let Some(st) = &v.immersion_status {
        labels.push((
            inner.0 + 6.0,
            *y + 22.0,
            text.fit(st, 19.0, inner.1 - inner.0 - 12.0),
            19.0,
            if st.starts_with("Couldn't") { [200.0, 60.0, 70.0] } else { INK },
        ));
        *y += 30.0;
    }
}

/// The immersion panel, under the menu while Full immersion is on: the looks, and peek zones.
pub fn render_panel(text: &Text, v: &View) -> (Vec<u8>, u32, Vec<(Rect, Hit)>) {
    let w = MENU_W_PX as f32;
    let shadow = 8.0;
    let inner = (PAD, w - PAD - shadow);
    let mut hits: Vec<(Rect, Hit)> = Vec::new();
    let mut chips: Vec<Chip> = Vec::new();
    let mut labels: Vec<Label> = Vec::new();
    let mut y = PAD;
    if v.orienting {
        labels.push((inner.0 + 6.0, y + 22.0, "TURN THE VIEW".into(), 20.0, GREY));
        y += 36.0;
        let how = "Point at the view, hold the trigger and drag it round you. \
                   Or push the thumbstick left or right.";
        for line in wrap(text, how, 22.0, inner.1 - inner.0 - 12.0) {
            labels.push((inner.0 + 6.0, y + 22.0, line, 22.0, INK));
            y += 32.0;
        }
        y += 12.0;
        let (bh, mid) = (70.0, (inner.0 + inner.1) / 2.0);
        if v.look_turned {
            let r = (inner.0, y, mid - 6.0, y + bh);
            button(text, (r, "Reset", 28.0, WHITE, Hit::OrientReset), &mut chips, &mut hits, &mut labels);
        }
        let x0 = if v.look_turned { mid + 6.0 } else { inner.0 };
        let r = (x0, y, inner.1, y + bh);
        button(text, (r, "Done", 28.0, MINT, Hit::OrientDone), &mut chips, &mut hits, &mut labels);
        y += bh + 4.0;
        let (img, h_px) = paint_card(text, chips, &[], labels, y);
        return (img, h_px, hits);
    }
    labels.push((inner.0 + 6.0, y + 22.0, "FULL IMMERSION".into(), 20.0, GREY));
    y += 36.0;
    looks_section(text, v, inner, &mut y, &mut chips, &mut hits, &mut labels);
    y += 4.0;
    // zones
    let third = (inner.1 - inner.0 - 20.0) / 3.0;
    let buttons: [(&str, Hit, [f32; 3]); 3] = [
        ("+ Zone", Hit::AddZone, WHITE),
        ("Manage", Hit::ManageZones, if v.managing { MINT } else { WHITE }),
        ("Exit", Hit::ImmersionToggle, PINK),
    ];
    for (i, (s, hit, fill)) in buttons.into_iter().enumerate() {
        let x0 = inner.0 + i as f32 * (third + 10.0);
        chips.push((x0, y, x0 + third, y + ROW_H, 14.0, fill));
        hits.push(((x0, y, x0 + third, y + ROW_H), hit));
        let tw = text.width(s, 22.0);
        labels.push((x0 + third / 2.0 - tw / 2.0, y + 37.0, s.into(), 22.0, INK));
    }
    y += ROW_H + ROW_GAP;
    // turn the view to face your room
    chips.push((inner.0, y, inner.1, y + ROW_H, 14.0, WHITE));
    hits.push(((inner.0, y, inner.1, y + ROW_H), Hit::Orient));
    labels.push((inner.0 + 20.0, y + 38.0, "Turn the view".into(), 24.0, INK));
    if v.look_turned {
        let cw = text.width("Turned", 20.0);
        labels.push((inner.1 - 56.0 - cw, y + 37.0, "Turned".into(), 20.0, GREY));
    }
    labels.push((inner.1 - 44.0, y + 39.0, "›".into(), 30.0, INK));
    y += ROW_H + ROW_GAP;
    // peek zones: their page (in the menu)
    chips.push((inner.0, y, inner.1, y + ROW_H, 14.0, WHITE));
    hits.push(((inner.0, y, inner.1, y + ROW_H), Hit::PeekPage));
    labels.push((inner.0 + 20.0, y + 38.0, "Peek zones".into(), 24.0, INK));
    let cur = match v.zones {
        _ if !v.peek => "Off".to_string(),
        0 => "None yet".into(),
        1 => "1 zone".into(),
        n => format!("{n} zones"),
    };
    let cw = text.width(&cur, 20.0);
    labels.push((inner.1 - 56.0 - cw, y + 37.0, cur, 20.0, GREY));
    labels.push((inner.1 - 44.0, y + 39.0, "›".into(), 30.0, INK));
    y += ROW_H + 6.0;
    if let Some(p) = v.immersion_problem.as_ref().or(v.peek_problem.as_ref()) {
        labels.push((
            inner.0 + 6.0,
            y + 24.0,
            text.fit(p, 19.0, inner.1 - inner.0 - 12.0),
            19.0,
            [200.0, 60.0, 70.0],
        ));
        y += 30.0;
    }
    let (img, h_px) = paint_card(text, chips, &[], labels, y);
    (img, h_px, hits)
}

/// The settings page: the Mac's (while connected) and the headset's.
fn settings_page(
    text: &Text,
    v: &View,
    inner: (f32, f32),
    y: &mut f32,
    chips: &mut Vec<Chip>,
    hits: &mut Vec<(Rect, Hit)>,
    labels: &mut Vec<Label>,
) {
    let section = |labels: &mut Vec<Label>, y: &mut f32, s: &str| {
        labels.push((inner.0 + 6.0, *y + 22.0, s.to_string(), 20.0, GREY));
        *y += 36.0;
    };
    // a row: name on the left, value on the right; the whole row is the button
    let setting = |chips: &mut Vec<Chip>,
                   hits: &mut Vec<(Rect, Hit)>,
                   labels: &mut Vec<Label>,
                   y: &mut f32,
                   name: &str,
                   value: &str,
                   on: bool,
                   hit: Hit| {
        chips.push((
            inner.0,
            *y,
            inner.1,
            *y + ROW_H,
            14.0,
            if on { MINT } else { WHITE },
        ));
        hits.push(((inner.0, *y, inner.1, *y + ROW_H), hit));
        labels.push((inner.0 + 20.0, *y + 38.0, name.to_string(), 24.0, INK));
        let room = inner.1 - inner.0 - text.width(name, 24.0) - 60.0;
        let val = text.fit(value, 22.0, room);
        let vw = text.width(&val, 22.0);
        labels.push((inner.1 - 20.0 - vw, *y + 37.0, val, 22.0, INK));
        *y += ROW_H + ROW_GAP;
    };
    let onoff = |b: bool| if b { "On" } else { "Off" };
    section(labels, y, "MAC");
    match &v.mac {
        Some(m) => {
            setting(
                chips,
                hits,
                labels,
                y,
                "Mac display in headset",
                onoff(m.mirror),
                m.mirror,
                Hit::Mirror,
            );
            // virtual displays: − count +
            chips.push((inner.0, *y, inner.1, *y + ROW_H, 14.0, WHITE));
            labels.push((
                inner.0 + 20.0,
                *y + 38.0,
                "Virtual displays".into(),
                24.0,
                INK,
            ));
            let bw = ROW_H;
            let plus = (inner.1 - bw, inner.1);
            let minus = (plus.0 - 70.0 - bw, plus.0 - 70.0);
            for ((x0, x1), hit, mark) in [
                (minus, Hit::VirtualMinus, "−"),
                (plus, Hit::VirtualPlus, "+"),
            ] {
                chips.push((x0, *y, x1, *y + ROW_H, 14.0, SKY));
                hits.push(((x0, *y, x1, *y + ROW_H), hit));
                let mw = text.width(mark, 32.0);
                labels.push((
                    (x0 + x1) / 2.0 - mw / 2.0,
                    *y + 40.0,
                    mark.into(),
                    32.0,
                    INK,
                ));
            }
            let n = m.virtual_count.to_string();
            let nw = text.width(&n, 28.0);
            labels.push(((minus.1 + plus.0) / 2.0 - nw / 2.0, *y + 40.0, n, 28.0, INK));
            *y += ROW_H + ROW_GAP;
            let res = m
                .resolutions
                .get(m.resolution as usize)
                .cloned()
                .unwrap_or_default();
            let res = res.split(" (").next().unwrap_or("").to_string();
            setting(
                chips,
                hits,
                labels,
                y,
                "Resolution",
                &res,
                false,
                Hit::Resolution,
            );
            let q = m
                .qualities
                .get(m.quality as usize)
                .cloned()
                .unwrap_or_default();
            setting(chips, hits, labels, y, "Quality", &q, false, Hit::Quality);
        }
        None => {
            labels.push((
                inner.0 + 6.0,
                *y + 24.0,
                "Connect to change the Mac's settings.".into(),
                22.0,
                GREY,
            ));
            *y += 44.0;
        }
    }
    *y += 12.0;
    section(labels, y, "HEADSET");
    setting(
        chips,
        hits,
        labels,
        y,
        "Control bars",
        if v.bars_pinned {
            "Always shown"
        } else {
            "Fade"
        },
        v.bars_pinned,
        Hit::Bars,
    );
    setting(
        chips,
        hits,
        labels,
        y,
        "Menus",
        if v.menu_fade { "Fade" } else { "Always shown" },
        !v.menu_fade,
        Hit::MenuFade,
    );
    setting(chips, hits, labels, y, "Theme", &v.theme, false, Hit::Theme);
    let auto = v.autostart.map_or("?", onoff);
    setting(
        chips,
        hits,
        labels,
        y,
        "Start with SteamVR",
        auto,
        v.autostart == Some(true),
        Hit::Autostart,
    );
    setting(
        chips,
        hits,
        labels,
        y,
        "Off when taken off",
        onoff(v.off_when_removed),
        v.off_when_removed,
        Hit::RemovedToggle,
    );
    setting(chips, hits, labels, y, "Play areas", "Manage ›", false, Hit::AreasPage);
    *y += 12.0;
    section(labels, y, "APP");
    setting(
        chips,
        hits,
        labels,
        y,
        &format!("Version {}", crate::update::VERSION),
        &v.update,
        v.update_ready,
        Hit::Update,
    );
    if v.update_ready {
        for line in [
            "Tap to install it; the app restarts by itself.",
            "Update the Mac app from the same release too.",
        ] {
            labels.push((inner.0 + 6.0, *y + 20.0, line.into(), 20.0, GREY));
            *y += 30.0;
        }
    }
    *y += 14.0;
    let bh = 74.0;
    chips.push((inner.0, *y, inner.1, *y + bh, 20.0, LAVENDER));
    hits.push(((inner.0, *y, inner.1, *y + bh), Hit::Back));
    let bw = text.width("Back", 32.0);
    labels.push((
        (inner.0 + inner.1) / 2.0 - bw / 2.0,
        *y + 49.0,
        "Back".into(),
        32.0,
        INK,
    ));
    *y += bh + 6.0;
}

/// The panel in VR.
/// Draws a menu's images on a thread of its own: drawing takes tens of milliseconds, and the
/// main loop (every screen's next picture) mustn't wait for it.
struct Drawer {
    tx: mpsc::Sender<View>,
    rx: mpsc::Receiver<Drawn>,
}

/// A finished drawing: the view it shows, the image, its height, and its tappable areas.
type Drawn = (View, Vec<u8>, u32, Vec<(Rect, Hit)>);

impl Drawer {
    fn start(panel: bool) -> Self {
        let (tx, jobs) = mpsc::channel::<View>();
        let (done, rx) = mpsc::channel::<Drawn>();
        let name = if panel { "panel-draw" } else { "menu-draw" };
        let _ = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let text = Text::new();
                // (the sender gone: the menu was destroyed)
                while let Ok(mut v) = jobs.recv() {
                    // only the newest view matters
                    while let Ok(newer) = jobs.try_recv() {
                        v = newer;
                    }
                    let t0 = Instant::now();
                    let (img, h, hits) = if panel {
                        render_panel(&text, &v)
                    } else {
                        render(&text, &v)
                    };
                    if t0.elapsed() > Duration::from_millis(100) {
                        tracing::warn!(
                            "{name}: {:.0} ms to draw",
                            t0.elapsed().as_secs_f32() * 1000.0
                        );
                    }
                    if done.send((v, img, h, hits)).is_err() {
                        break;
                    }
                }
            });
        Drawer { tx, rx }
    }
}

pub struct Menu {
    pub overlay: OverlayHandle,
    pub place: Placement,
    drawer: Drawer,
    /// The view being drawn now (one at a time).
    asked: Option<View>,
    hits: Vec<(Rect, Hit)>,
    h_px: u32,
    shown: Option<View>,
    last_upload: Instant,
    drag: Option<MenuDrag>,
    /// The immersion panel (render_panel), not the main menu.
    panel: bool,
    /// What the laser is on.
    hover: Option<Hit>,
    /// Kept hidden (out of the play space with no Steam window open).
    hidden: bool,
    /// Move all is held.
    moving_all: bool,
    /// Fading: how solid it is now, and until when it stays solid.
    alpha: f32,
    solid_until: Instant,
}

struct MenuDrag {
    device: u32,
    rot: Mat3,
    offset: [f32; 3],
    start: [f32; 3],
    moved: bool,
}

/// What the user did on the panel.
#[derive(Debug, PartialEq)]
pub enum MenuEvent {
    Tap(Hit),
    /// Move all held down with this controller, and let go.
    MoveAllGrab(u32),
    MoveAllRelease,
    /// Moved: save where it is.
    Moved,
}

impl Menu {
    pub fn new(vr: &Vr, place: Placement) -> Result<Self> {
        let overlay = vr.create_overlay("frame-mac-display.menu", "Frame Display")?;
        vr.set_width(overlay, MENU_W_M)?;
        let mut m = Menu {
            overlay,
            place,
            drawer: Drawer::start(false),
            asked: None,
            hits: Vec::new(),
            h_px: 0,
            shown: None,
            last_upload: Instant::now() - Duration::from_secs(1),
            drag: None,
            panel: false,
            hover: None,
            hidden: false,
            moving_all: false,
            alpha: 1.0,
            solid_until: Instant::now() + MENU_LINGER,
        };
        m.place.width_m = MENU_W_M;
        vr.set_transform(overlay, &m.place.transform())?;
        Ok(m)
    }

    /// The immersion panel: hangs under the menu (`follow`) while Full immersion is on.
    pub fn new_panel(vr: &Vr, under: &Menu) -> Result<Self> {
        let overlay =
            vr.create_overlay("frame-mac-display.immersion-panel", "Frame Display immersion")?;
        vr.set_width(overlay, MENU_W_M)?;
        Ok(Menu {
            overlay,
            place: under.place,
            drawer: Drawer::start(true),
            asked: None,
            hits: Vec::new(),
            h_px: 0,
            shown: None,
            last_upload: Instant::now() - Duration::from_secs(1),
            drag: None,
            panel: true,
            hover: None,
            hidden: false,
            moving_all: false,
            alpha: 1.0,
            solid_until: Instant::now() + MENU_LINGER,
        })
    }

    /// The panel's height, metres (0 until it's drawn).
    pub fn height_m(&self) -> f32 {
        self.h_px as f32 / MENU_W_PX as f32 * MENU_W_M
    }

    /// Hang just under `menu`, facing the same way.
    pub fn follow(&mut self, vr: &Vr, menu: &Menu) {
        if self.h_px == 0 {
            return;
        }
        let r = menu.place.rotation();
        let down = menu.height_m() / 2.0 + 0.012 + self.height_m() / 2.0;
        let mut p = menu.place;
        p.pos = [0, 1, 2].map(|i| menu.place.pos[i] - r[i][1] * down);
        if p.pos != self.place.pos || p.rotation() != self.place.rotation() {
            self.place = p;
            let _ = vr.set_transform(self.overlay, &self.place.transform());
        }
    }

    /// Where the panel goes the first time: low and to the left, facing you.
    pub fn default_place(hmd: Option<&sys::HmdMatrix34_t>) -> Placement {
        let (eye, fwd) = layout::viewer(hmd);
        // straight ahead, a little below eye level
        let pos = [
            eye[0] + fwd.sin() * 0.7,
            eye[1] - 0.15,
            eye[2] + fwd.cos() * 0.7,
        ];
        let mut p = Placement::new(pos, MENU_W_M);
        p.face(eye);
        p
    }

    /// Redraw if what it shows changed (throttled), and show it.
    /// Show what `v` says: drawn on the menu's own thread (throttled), uploaded here once
    /// it's ready (a millisecond or two).
    pub fn update(&mut self, vr: &Vr, v: &View) {
        match self.drawer.rx.try_recv() {
            Ok((view, mut img, h, hits)) => {
                self.asked = None;
                if vr
                    .set_raw_once(self.overlay, &mut img, MENU_W_PX, h)
                    .is_ok()
                {
                    if h != self.h_px {
                        let _ = vr.enable_mouse(self.overlay, MENU_W_PX as f32, h as f32);
                        self.h_px = h;
                    }
                    self.hits = hits;
                    self.shown = Some(view);
                    self.last_upload = Instant::now();
                    if !self.hidden {
                        let _ = vr.show(self.overlay);
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                // the drawing thread is gone: start another
                tracing::warn!("menu drawing stopped; starting again");
                self.drawer = Drawer::start(self.panel);
                self.asked = None;
            }
        }
        if self.asked.is_some()
            || self.shown.as_ref() == Some(v)
            || self.last_upload.elapsed() < Duration::from_millis(250)
        {
            return;
        }
        if self.drawer.tx.send(v.clone()).is_ok() {
            self.asked = Some(v.clone());
        }
    }

    /// Hide it, or show it again.
    pub fn set_hidden(&mut self, vr: &Vr, hidden: bool) {
        if hidden != self.hidden {
            self.hidden = hidden;
            if hidden {
                vr.hide(self.overlay);
                self.hover = None;
            } else if self.h_px > 0 {
                let _ = vr.show(self.overlay);
            }
            if !hidden {
                // solid for a moment when it appears
                self.solid_until = Instant::now() + MENU_LINGER;
            }
        }
    }

    /// Fade out while the laser is elsewhere (`pointed`: it's on this menu or its panel), unless
    /// `fade` is off; solid again as soon as it's pointed at.
    pub fn fade(&mut self, vr: &Vr, fade: bool, pointed: bool, dt: f32) {
        if pointed || self.dragging() {
            self.solid_until = Instant::now() + MENU_LINGER;
        }
        let solid = !fade || Instant::now() < self.solid_until;
        let target = if solid { 1.0 } else { MENU_FADED };
        if self.alpha != target {
            let step = dt / MENU_FADE_S * (1.0 - MENU_FADED);
            self.alpha = if self.alpha < target {
                (self.alpha + step).min(target)
            } else {
                (self.alpha - step).max(target)
            };
            vr.set_alpha(self.overlay, self.alpha);
        }
    }

    /// What the laser is on, if anything.
    pub fn hovered(&self) -> Option<&Hit> {
        self.hover.as_ref()
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.hits
            .iter()
            .find(|((x0, y0, x1, y1), _)| x >= *x0 && x <= *x1 && y >= *y0 && y <= *y1)
            .map(|(_, h)| h.clone())
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some() || self.moving_all
    }

    /// Laser input on the panel, and moving it while its header is held.
    pub fn handle(&mut self, vr: &Vr) -> Vec<MenuEvent> {
        let mut out = Vec::new();
        while let Some(ev) = vr.poll_overlay_event(self.overlay) {
            let t = ev.eventType;
            if t == sys::EVREventType_EVREventType_VREvent_MouseMove {
                let m = unsafe { ev.data.mouse };
                self.hover = self.hit_at(m.x, self.h_px as f32 - m.y);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseLeave {
                self.hover = None;
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                let m = unsafe { ev.data.mouse };
                let (x, y) = (m.x, self.h_px as f32 - m.y); // laser y counts from the bottom
                let hit = self.hit_at(x, y);
                match hit {
                    Some(Hit::MoveAll) => {
                        self.moving_all = true;
                        out.push(MenuEvent::MoveAllGrab(ev.trackedDeviceIndex));
                    }
                    Some(Hit::Header) => {
                        let dev = ev.trackedDeviceIndex;
                        if let Some(c) = vr.device_pose(dev) {
                            let rc = layout::rotation_of(&c);
                            let cm = c.m;
                            let rel = [0, 1, 2].map(|i| self.place.pos[i] - cm[i][3]);
                            let offset = [0, 1, 2].map(|i| (0..3).map(|r| cm[r][i] * rel[r]).sum());
                            let rot =
                                layout::mat_mul(&layout::transpose(&rc), &self.place.rotation());
                            self.drag = Some(MenuDrag {
                                device: dev,
                                rot,
                                offset,
                                start: self.place.pos,
                                moved: false,
                            });
                        }
                    }
                    Some(h) => out.push(MenuEvent::Tap(h)),
                    None => {}
                }
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp && self.moving_all {
                self.moving_all = false;
                out.push(MenuEvent::MoveAllRelease);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                && let Some(d) = self.drag.take()
                && d.moved
            {
                out.push(MenuEvent::Moved);
            }
        }
        if let Some(d) = &mut self.drag
            && let Some(c) = vr.device_pose(d.device)
        {
            let r = layout::mat_mul(&layout::rotation_of(&c), &d.rot);
            let cm = c.m;
            self.place.pos =
                [0, 1, 2].map(|r| cm[r][3] + (0..3).map(|i| cm[r][i] * d.offset[i]).sum::<f32>());
            self.place.set_rotation(&r);
            let shift: f32 = (0..3)
                .map(|i| (self.place.pos[i] - d.start[i]).powi(2))
                .sum::<f32>()
                .sqrt();
            d.moved |= shift > 0.015;
            let _ = vr.set_transform(self.overlay, &self.place.transform());
        }
        out
    }

    pub fn destroy(self, vr: &Vr) {
        vr.destroy_overlay(self.overlay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: usize, name: &str, star: Star) -> SessionRow {
        SessionRow {
            i,
            name: name.into(),
            detail: "yesterday".into(),
            star,
        }
    }

    #[test]
    fn spaces_rename_and_delete_pages() {
        let t = Text::new();
        let hits = |v: &View| -> Vec<Hit> { render(&t, v).2.into_iter().map(|h| h.1).collect() };
        let mut v = view();
        let h = hits(&v);
        assert!(h.contains(&Hit::SessionsPage), "the main page: a way into the list");
        assert!(!h.contains(&Hit::Star(1)) && !h.contains(&Hit::Session(1)));
        v.sessions_page = true;
        let h = hits(&v);
        assert!(h.contains(&Hit::Star(1)) && h.contains(&Hit::Rename(1)));
        assert!((0..3).all(|i| h.contains(&Hit::Session(i))), "every session, every space");
        assert!(h.contains(&Hit::NewSession) && h.contains(&Hit::Back));
        // the star's tip, in a space with a session and outside any
        let tip = |v: &View| {
            let s = &v.sessions[1];
            star_tip(s, v, &|k| v.sessions.iter().find(|r| r.i == k).map(|r| r.name.clone()))
        };
        assert!(tip(&v).contains("instead of “Desk”"), "{}", tip(&v));
        v.in_space = false;
        assert!(tip(&v).starts_with("Stand inside a play space"));
        v.star_tip = Some(0);
        let (_, _, r) = render(&t, &v);
        assert!(r.iter().any(|h| h.1 == Hit::Star(0)));
        v.star_tip = None;
        v.in_space = true;
        // moving the space's star: asked first
        v.confirm_star = Some(0);
        let h = hits(&v);
        assert!(h.contains(&Hit::ConfirmStar(0)) && h.contains(&Hit::KeepStar));
        v.confirm_star = None;
        v.confirm_delete = Some(2);
        let h = hits(&v);
        assert!(h.contains(&Hit::ConfirmDelete(2)) && h.contains(&Hit::KeepSession));
        assert!(!h.contains(&Hit::Main));
        v.typing = Some(Typing::new(1, "Desk"));
        let h = hits(&v);
        assert!(h.contains(&Hit::Key('q')) && h.contains(&Hit::Key(' ')));
        assert!(h.contains(&Hit::SaveName) && h.contains(&Hit::CancelRename));
        // nothing sticks out of the panel or overlaps (but the header, which the toggle's on)
        for v in [view(), v] {
            let (_, hp, r) = render(&t, &v);
            for (k, (a, _)) in r.iter().enumerate() {
                assert!(a.0 >= 0.0 && a.2 <= MENU_W_PX as f32 && a.3 <= hp as f32);
                for (b, _) in r[k + 1..].iter().filter(|h| h.1 != Hit::Header) {
                    assert!(a.2 <= b.0 || b.2 <= a.0 || a.3 <= b.1 || b.3 <= a.1 || k < 2);
                }
            }
        }
    }

    #[test]
    fn typing_a_name() {
        let mut t = Typing::new(0, "Session 1");
        t.clear();
        assert_eq!(t.name(), None);
        t.key(' ');
        for c in "home office".chars() {
            t.key(c);
        }
        assert_eq!(t.name().as_deref(), Some("Home Office"));
        t.delete();
        t.key('x');
        assert_eq!(t.text, "Home Officx");
        for _ in 0..40 {
            t.key('a');
        }
        assert_eq!(t.text.chars().count(), NAME_MAX);
    }

    fn view() -> View {
        View {
            hosts: vec!["MacBook Pro".into(), "Studio".into()],
            host: Some("MacBook Pro".into()),
            sessions: vec![
                row(1, "Desk", Star::Here(1)),
                row(0, "Couch", Star::None),
                row(2, "Living room with a long name", Star::Elsewhere(2)),
            ],
            sessions_page: false,
            in_space: true,
            starred_here: Some(1),
            star_tip: None,
            confirm_star: None,
            space: "In play space 1".into(),
            space_note: None,
            confirm_delete: None,
            typing: None,
            session: Some(1),
            active: Some(1),
            conn: Conn::Connected("MacBook Pro".into()),
            collapsed: false,
            armed_delete: None,
            settings: false,
            presets: false,
            preset: Some(0),
            mac: Some(HostSettings {
                mirror: true,
                virtual_count: 2,
                max_virtual: 6,
                resolutions: vec![
                    "1920 × 1080".into(),
                    "1920 × 1080 HiDPI (3840 × 2160 px)".into(),
                ],
                resolution: 1,
                qualities: vec!["High (40 Mbit/s)".into()],
                quality: 0,
            }),
            bars_pinned: false,
            autostart: Some(true),
            dark: false,
            headset_only: true,
            theme: "Auto (light)".into(),
            battery: Some((46, false)),
            peek_page: false,
            peek: true,
            zones: 2,
            zone_windows: false,
            managing: false,
            immersion: false,
            look: 0,
            look_tab: 0,
            immersion_status: None,
            immersion_problem: None,
            window_problem: None,
            peek_problem: None,
            update: "Update to v9.9.9".into(),
            update_ready: true,
            off_when_removed: true,
            menu_fade: true,
            orienting: false,
            look_turned: false,
            areas_page: false,
            areas: vec![
                AreaRow {
                    id: 11,
                    name: "Play space 1".into(),
                    detail: "“Office” · 2.0 × 2.3 m".into(),
                    session: Some("Office".into()),
                    here: true,
                },
                AreaRow {
                    id: 22,
                    name: "Set up 18 Dec 10:58".into(),
                    detail: "0.2 × 0.2 m · no session".into(),
                    session: None,
                    here: false,
                },
            ],
            confirm_area: None,
            area_removed: false,
            area_note: None,
        }
    }

    #[test]
    fn panel_draws_and_has_its_buttons() {
        let t = Text::new();
        let (img, h, hits) = render(&t, &view());
        assert_eq!(img.len(), (MENU_W_PX * h * 4) as usize);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(has(Hit::Header) && has(Hit::Main) && has(Hit::SessionsPage) && has(Hit::Recenter));
        assert!(has(Hit::Arrange) && has(Hit::MoveAll));
        assert!(has(Hit::Close) && has(Hit::ImmersionToggle) && !has(Hit::PeekPage));
        assert!(!has(Hit::LookTab(0)), "the looks are in the immersion panel");
        assert!(has(Hit::Host("Studio".into())));
        let mut v = view();
        v.sessions_page = true;
        let (_, _, hits) = render(&t, &v);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(has(Hit::Session(0)));
        assert!(has(Hit::Delete(0)), "other sessions can be deleted");
        assert!(!has(Hit::Delete(1)), "not the one in use");
        // folded: just the header
        let mut v = view();
        v.collapsed = true;
        let (_, hf, hits) = render(&t, &v);
        assert!(hf < 160 && hits.len() == 2, "{hf}");
        // the quick toggle wins over the header (dragging) where they overlap
        let (r, first) = &hits[0];
        assert_eq!(*first, Hit::ImmersionToggle);
        let (cx, cy) = ((r.0 + r.2) / 2.0, (r.1 + r.3) / 2.0);
        let tapped = hits
            .iter()
            .find(|((x0, y0, x1, y1), _)| cx >= *x0 && cx <= *x1 && cy >= *y0 && cy <= *y1);
        assert_eq!(tapped.map(|h| &h.1), Some(&Hit::ImmersionToggle));
        // the immersion panel under the menu: every tab, and every look of the one shown
        let mut v = view();
        v.immersion = true;
        v.look = 8;
        v.immersion_problem = Some("Couldn't start".into());
        let (img, hp, hits) = render_panel(&t, &v);
        assert_eq!(img.len(), (MENU_W_PX * hp * 4) as usize);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(has(Hit::AddZone) && has(Hit::ManageZones) && has(Hit::ImmersionToggle));
        assert!(has(Hit::PeekPage) && has(Hit::Orient));
        assert!((0..crate::immersion::tab_count()).all(|t| has(Hit::LookTab(t))));
        assert!(crate::immersion::tab_looks(0).iter().all(|&i| has(Hit::Look(i))));
        v.look_tab = 2;
        v.immersion_status = Some("Downloading Lilienstein: 40% of 10 MB".into());
        let (img, h, hits) = render_panel(&t, &v);
        if let Ok(path) = std::env::var("MENU_PPM") {
            // (to look at it: the panel, Sunsets tab)
            let mut ppm = format!("P6\n{MENU_W_PX} {h}\n255\n").into_bytes();
            ppm.extend(img.chunks(4).flat_map(|p| [p[0], p[1], p[2]]));
            std::fs::write(format!("{path}.panel.ppm"), ppm).unwrap();
        }
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(crate::immersion::tab_looks(2).iter().all(|&i| has(Hit::Look(i))));
        // turning the view: just Done (and Reset once it's turned)
        let mut v = view();
        v.immersion = true;
        v.orienting = true;
        let (_, _, hits) = render_panel(&t, &v);
        assert_eq!(hits.iter().map(|h| &h.1).collect::<Vec<_>>(), [&Hit::OrientDone]);
        v.look_turned = true;
        let (img, h, hits) = render_panel(&t, &v);
        assert!(hits.iter().any(|(_, h)| *h == Hit::OrientReset));
        if let Ok(path) = std::env::var("MENU_PPM") {
            let mut ppm = format!("P6\n{MENU_W_PX} {h}\n255\n").into_bytes();
            ppm.extend(img.chunks(4).flat_map(|p| [p[0], p[1], p[2]]));
            std::fs::write(format!("{path}.orient.ppm"), ppm).unwrap();
        }
        // the play areas page: not the one you're in; put back once one is removed
        let mut v = view();
        v.areas_page = true;
        let (_, _, hits) = render(&t, &v);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(has(Hit::ForgetArea(22)) && !has(Hit::ForgetArea(11)) && has(Hit::Back));
        assert!(!has(Hit::PutBackArea));
        v.area_removed = true;
        let (_, _, hits) = render(&t, &v);
        assert!(hits.iter().any(|(_, h)| *h == Hit::PutBackArea));
        // the last one stays
        v.areas.remove(0);
        let (_, _, hits) = render(&t, &v);
        assert!(!hits.iter().any(|(_, h)| matches!(h, Hit::ForgetArea(_))));
        // asked first
        let mut v = view();
        v.areas_page = true;
        v.confirm_area = Some(22);
        let (_, _, hits) = render(&t, &v);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(has(Hit::KeepArea) && has(Hit::ConfirmForget(22)) && !has(Hit::Back));
        // settings page
        let mut v = view();
        v.settings = true;
        let (_, _, hits) = render(&t, &v);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(
            has(Hit::Mirror)
                && has(Hit::VirtualPlus)
                && has(Hit::Quality)
                && has(Hit::Autostart)
                && has(Hit::MenuFade)
                && has(Hit::AreasPage)
                && has(Hit::RemovedToggle)
                && has(Hit::Update)
                && has(Hit::Back)
        );
        // peek zones page
        let mut v = view();
        v.peek_page = true;
        v.peek_problem = Some("Steam's debug port isn't open".into());
        let (_, _, hits) = render(&t, &v);
        let has = |want: Hit| hits.iter().any(|(_, h)| *h == want);
        assert!(has(Hit::ManageZones));
        assert!(has(Hit::PeekToggle) && has(Hit::AddZone) && has(Hit::ZonesToMe) && has(Hit::Back));
        v.zones = 0;
        let (_, _, hits) = render(&t, &v);
        assert!(
            !hits.iter().any(|(_, h)| *h == Hit::ZonesToMe),
            "nothing to bring"
        );
        if let Ok(p) = std::env::var("MENU_PPM") {
            let mut v2 = view();
            v2.conn = Conn::Idle;
            v2.hosts.clear();
            let mut v3 = view();
            v3.presets = true;
            let mut v4 = view();
            v4.collapsed = true;
            let mut v5 = view();
            v5.peek_page = true;
            let mut v6 = view();
            v6.settings = true;
            let mut v7 = view();
            v7.areas_page = true;
            v7.area_removed = true;
            v7.area_note = Some("Removed. SteamVR takes up to a minute to let go of it.".into());
            let mut v8 = view();
            v8.sessions_page = true;
            v8.star_tip = Some(0);
            v8.space_note = Some("SteamVR hasn't recognised a play space here. Look around for a moment, or set one up in SteamVR, then star it again.".into());
            let mut v9 = view();
            v9.confirm_delete = Some(2);
            let mut v10 = view();
            v10.typing = Some(Typing::new(1, "Home Office"));
            let mut v11 = view();
            v11.confirm_star = Some(0);
            let mut v12 = view();
            v12.sessions_page = true;
            v12.in_space = false;
            v12.starred_here = None;
            v12.star_tip = Some(0);
            let mut v13 = view();
            v13.areas_page = true;
            v13.confirm_area = Some(11);
            for (k, vv) in [view(), v2, v8, view(), v3, v4, v5, v6, v7, v9, v10, v11, v12, v13]
                .iter()
                .enumerate()
            {
                art::set_dark(k >= 3);
                let (img, h, _) = render(&t, vv);
                let mut out = format!("P6\n{MENU_W_PX} {h}\n255\n").into_bytes();
                for px in img.as_chunks::<4>().0 {
                    let a = px[3] as u32;
                    out.extend(
                        [0, 1, 2].map(|c| ((px[c] as u32 * a + 90 * (255 - a)) / 255) as u8),
                    );
                }
                std::fs::write(format!("{p}.{k}.ppm"), out).unwrap();
            }
            art::set_dark(false);
        }
    }
}
