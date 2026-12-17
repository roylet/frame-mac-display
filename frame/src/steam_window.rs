//! Steam's own windows in VR (the Steam menu, the quick access menu, a desktop window): SteamVR
//! overlays drawn by Steam. Read only: where they are, so the menu can go beside them.

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::openvr::{OverlayHandle, Vr};

/// Steam's windows, by overlay key (from SteamVR's logs on the Frame). Keys that end in `*` are
/// numbered: those numbers are tried too.
pub const KEYS: &[&str] = &[
    "valve.steam.gamepadui.main",
    "valve.steam.gamepadui.bar",
    "valve.steam.gamepadui.floatingfooter",
    "valve.steam.gamepadui.notifications",
    "valve.steam.gamepadui.keyboard",
    "valve.steam.gamepadui.volumelevel",
    "valve.steam.desktopgame.0",
    "system.systemui",
    "system.vrdashboard",
    "system.keyboard",
    "system.toast",
];

/// `frame-display steamwin`: print Steam's windows as they open, close and move.
pub fn probe() -> Result<()> {
    let vr = Vr::init_overlay()?;
    let secs: u64 = std::env::var("PROBE_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let start = Instant::now();
    let mut handles: Vec<(String, OverlayHandle)> = Vec::new();
    let mut last: std::collections::HashMap<String, String> = Default::default();
    let mut dash = None;
    while start.elapsed() < Duration::from_secs(secs) {
        // (Steam makes the numbered menus as it needs them: look again every round)
        handles.clear();
        for k in KEYS {
            if let Some(h) = vr.find_overlay(k) {
                handles.push((k.to_string(), h));
            }
        }
        for n in 47070000..47070020 {
            let k = format!("valve.steam.gamepadui.frame.menu.{n}");
            if let Some(h) = vr.find_overlay(&k) {
                handles.push((k, h));
            }
        }
        let t = start.elapsed().as_secs_f32();
        let d = vr.dashboard_visible();
        if dash != Some(d) {
            println!("{t:5.1}s  dashboard {}", if d { "open" } else { "closed" });
            dash = Some(d);
        }
        let head = vr.hmd_pose().map(|h| [0, 1, 2].map(|i| h.m[i][3]));
        for (k, h) in &handles {
            let shown = vr.overlay_visible(*h);
            let now = if shown {
                match vr.overlay_pose(*h) {
                    Some((m, how)) => {
                        let p = [0, 1, 2].map(|i| m.m[i][3]);
                        let away = head.map(|e| {
                            (0..3).map(|i| (p[i] - e[i]).powi(2)).sum::<f32>().sqrt()
                        });
                        format!(
                            "shown, {how}, at [{:.2}, {:.2}, {:.2}], {:.2?} m from you, {:.2?} m wide, {:?} px",
                            p[0],
                            p[1],
                            p[2],
                            away,
                            vr.overlay_width(*h),
                            vr.overlay_mouse_scale(*h)
                        )
                    }
                    None => format!(
                        "shown, placed by SteamVR, {:.2?} m wide, {:?} px",
                        vr.overlay_width(*h),
                        vr.overlay_mouse_scale(*h)
                    ),
                }
            } else {
                "hidden".into()
            };
            // (positions round to 10 cm here, so small moves don't flood the output)
            let key = if shown { now.chars().take(18).collect::<String>() } else { now.clone() };
            if last.get(k) != Some(&key) {
                println!("{t:5.1}s  {k}: {now}");
                last.insert(k.clone(), key);
            }
        }
        vr.poll_quit();
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Steam's windows that the menu goes beside: the big ones you summon (the quick access menu, a
/// desktop window), not its bars, toasts or keyboard. The Steam menu itself
/// (`gamepadui.main`) is placed by SteamVR's dashboard, which doesn't say where: then the menu
/// goes by the dashboard's bar under it (see `Watch::poll`).
fn is_window(key: &str) -> bool {
    key == "valve.steam.gamepadui.main"
        || key.starts_with("valve.steam.gamepadui.frame.menu.")
        || key.starts_with("valve.steam.desktopgame.") && !key.contains(".layer")
}

/// Watches for a Steam window to be open, and where it is.
pub struct Watch {
    handles: Vec<(String, OverlayHandle)>,
    found: Option<Instant>,
    polled: Option<Instant>,
    /// What's open: the window (the widest, if several) or the dashboard's bar, its pose in
    /// ROOM space, width (metres), and whether it's the bar (the menu goes under it then).
    pub open: Option<(crate::openvr::sys::HmdMatrix34_t, f32, bool)>,
    /// The bar's height, metres (from its shape; 1800×120 px at 1 m wide on the Frame).
    pub bar_h: f32,
}

impl Watch {
    pub fn new() -> Self {
        Watch {
            handles: Vec::new(),
            found: None,
            polled: None,
            open: None,
            bar_h: 0.067,
        }
    }

    /// Look again (a few times a second; Steam's overlays are looked up every 2 s, as Steam
    /// makes its numbered menus when it needs them). True: one opened, closed or moved.
    pub fn poll(&mut self, vr: &Vr) -> bool {
        let self_bar_h = std::cell::Cell::new(self.bar_h);
        if self.polled.is_some_and(|t| t.elapsed() < Duration::from_millis(200)) {
            return false;
        }
        self.polled = Some(Instant::now());
        if self.found.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            self.found = Some(Instant::now());
            self.handles.clear();
            let numbered = (47070000..47070020).map(|n| format!("valve.steam.gamepadui.frame.menu.{n}"));
            let desktop = (0..4).map(|n| format!("valve.steam.desktopgame.{n}"));
            for k in KEYS.iter().map(|k| k.to_string()).chain(numbered).chain(desktop) {
                if (is_window(&k) || k == BAR)
                    && let Some(h) = vr.find_overlay(&k)
                {
                    self.handles.push((k, h));
                }
            }
        }
        let placed = |h: OverlayHandle| {
            let (m, _) = vr.overlay_pose(h)?;
            let w = vr.overlay_width(h).unwrap_or(1.0);
            // (the bar: its height, from its shape, rides in `bar_h`)
            if let Some([px, py]) = vr.overlay_mouse_scale(h)
                && px > 0.0
            {
                self_bar_h.set(w * py / px);
            }
            (m.m.iter().flatten().all(|v| v.is_finite()) && w.is_finite()).then_some((m, w))
        };
        let window = self
            .handles
            .iter()
            .filter(|(k, h)| k != BAR && vr.overlay_visible(*h))
            .filter_map(|(_, h)| placed(*h))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(m, w)| (m, w, false));
        let now = window.or_else(|| {
            let (_, bar) = self.handles.iter().find(|(k, _)| k == BAR)?;
            (vr.dashboard_visible() && vr.overlay_visible(*bar))
                .then(|| placed(*bar))
                .flatten()
                .map(|(m, w)| (m, w, true))
        });
        let moved = match (&self.open, &now) {
            (None, None) => false,
            (Some(a), Some(b)) => {
                (0..3).map(|i| (a.0.m[i][3] - b.0.m[i][3]).powi(2)).sum::<f32>().sqrt() > 0.05
                    || (a.1 - b.1).abs() > 0.05
            }
            _ => true,
        };
        if now.is_some_and(|n| n.2) {
            self.bar_h = self_bar_h.get();
        }
        if moved {
            self.open = now;
        }
        moved
    }
}

/// The dashboard's bar, under the Steam menu.
const BAR: &str = "valve.steam.gamepadui.bar";

/// Where the menu goes beside a Steam window: just right of it, facing the same way, its middle
/// `up` metres above the window's middle.
pub fn beside(
    window: &crate::openvr::sys::HmdMatrix34_t,
    width: f32,
    menu_w: f32,
    up: f32,
) -> crate::layout::Placement {
    let m = window.m;
    let right = [m[0][0], m[1][0], m[2][0]];
    let off = width / 2.0 + menu_w / 2.0 + 0.04;
    let pos = [0, 1, 2].map(|i| m[i][3] + right[i] * off + if i == 1 { up } else { 0.0 });
    let mut p = crate::layout::Placement::new(pos, menu_w);
    // facing where the window faces: its +Z points at the viewer
    let ahead = [0, 1, 2].map(|i| pos[i] + m[i][2]);
    p.face(ahead);
    p
}

/// Where the menu goes under the dashboard's bar (the Steam menu's size can't be read, and
/// everything Steam shows is above the bar): centred under it, facing the same way, its top
/// `gap` metres below the bar's bottom edge. `bar_h`, `menu_h`: heights in metres.
pub fn below(
    bar: &crate::openvr::sys::HmdMatrix34_t,
    bar_h: f32,
    menu_w: f32,
    menu_h: f32,
    gap: f32,
) -> crate::layout::Placement {
    let m = bar.m;
    let up = [m[0][1], m[1][1], m[2][1]];
    let down = bar_h / 2.0 + gap + menu_h / 2.0;
    let pos = [0, 1, 2].map(|i| m[i][3] - up[i] * down);
    let mut p = crate::layout::Placement::new(pos, menu_w);
    let ahead = [0, 1, 2].map(|i| pos[i] + m[i][2]);
    p.face(ahead);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_overlays_are_windows() {
        assert!(is_window("valve.steam.gamepadui.main"));
        assert!(is_window("valve.steam.gamepadui.frame.menu.47070005"));
        assert!(is_window("valve.steam.desktopgame.0"));
        assert!(!is_window("valve.steam.desktopgame.0.layer3"));
        assert!(!is_window("valve.steam.gamepadui.bar"));
        assert!(!is_window("system.toast"));
    }

    #[test]
    fn the_menu_goes_right_of_the_window() {
        // a window 1 m ahead (-Z), facing you (+Z towards you), 1.2 m wide
        let w = crate::openvr::sys::HmdMatrix34_t {
            m: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 1.5], [0.0, 0.0, 1.0, -1.0]],
        };
        let p = beside(&w, 1.2, 0.3, 0.0);
        assert!((p.pos[0] - 0.79).abs() < 1e-3 && p.pos[1] == 1.5 && p.pos[2] == -1.0);
        let p = below(&w, 0.1, 0.3, 0.4, 0.05);
        assert!(p.pos[0] == 0.0 && (p.pos[1] - (1.5 - 0.05 - 0.05 - 0.2)).abs() < 1e-3);
        assert!(p.rotation()[2][2] > 0.99, "facing you, as the bar does");
        assert!(p.rotation()[2][2] > 0.99, "facing you, as the window does");
    }
}
