//! Peek zones: rectangles you place over the real world (your keyboard, your mouse). Looking at
//! one turns Room View on, so you see your desk through the headset's cameras; looking away
//! turns it off again, but only if a zone turned it on.
//!
//! An app can't switch Room View through OpenVR, and SteamVR's chroma key only cuts holes in
//! PC-streamed content. What works is pressing the Room View button on the SteamVR dashboard
//! bar, which is a page in Steam's UI, through Steam's local debug port (127.0.0.1:8080, open
//! on the Frame by default). The same approach as SquintThru/KnockThru; this is our own code.
//!
//! Each zone is a faint outline (no laser input) with a small bar under it: − / + size, grip
//! to move it, shape, and × to remove it (tap twice). Raw image uploads are costly for the
//! compositor, so images are only drawn when a zone's shape or the theme changes, or × is armed.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::art::{self, Chip, INK, LAVENDER, Seg};
use crate::layout::{self, Placement};
use crate::openvr::{OverlayHandle, Vr, sys};

// ---------------------------------------------------------------------------------------------
// Room View, through the dashboard bar's button

const DEBUG_PORT: u16 = 8080;
/// Installed in the dashboard bar page once (it outlives this app, so the name carries a
/// version: change it when the script changes). `set(on)` presses the Room View button if it
/// isn't already in that state; both calls return the state before: "on", "off" or "missing".
/// The button is the one whose React props carry Room View's dashboard action. Steam's own
/// `active` prop lags a press by up to a couple of seconds, so a press is trusted for 2 s.
const HELPER_NAME: &str = "__frameDisplayPeek1";
const HELPER: &str = r#"
window.__frameDisplayPeek1 = (() => {
  const isRoomView = (a) =>
    !!a && a.invocation === 2 && !!a.icon && a.icon.enum === 2 && !!a.icon_active && a.icon_active.enum === 1;
  const roomViewAction = (el) => {
    const k = Object.keys(el).find((n) => n.startsWith("__reactFiber"));
    let f = k ? el[k] : null;
    for (let i = 0; f && i < 16; i++, f = f.return) {
      const a = f.memoizedProps ? f.memoizedProps.action : null;
      if (isRoomView(a)) return a;
    }
    return null;
  };
  let button = null, pressed = null, pressedAt = 0;
  const find = () => {
    if (!(button && button.isConnected && roomViewAction(button))) {
      button = Array.from(document.querySelectorAll('[role="button"]')).find(roomViewAction) || null;
    }
    return button;
  };
  const isOn = (b) =>
    pressed !== null && performance.now() - pressedAt < 2000 ? pressed : !!roomViewAction(b).active;
  return {
    get() { const b = find(); return b ? (isOn(b) ? "on" : "off") : "missing"; },
    set(on) {
      const b = find();
      if (!b) return "missing";
      const was = isOn(b);
      if (was !== on) { b.click(); pressed = on; pressedAt = performance.now(); }
      return was ? "on" : "off";
    },
  };
})();
"ok"
"#;

/// A websocket to the dashboard bar page (Chrome DevTools protocol), kept open.
struct Bar {
    sock: TcpStream,
    rd: BufReader<TcpStream>,
    next_id: u64,
}

/// Steam's debug page list. Steam's server wants HTTP/1.1 (it drops 1.0) and keeps the
/// connection open, so the body is read by its Content-Length.
fn bar_ws_path() -> Result<String> {
    let s =
        TcpStream::connect_timeout(&([127, 0, 0, 1], DEBUG_PORT).into(), Duration::from_secs(2))
            .context("Steam's debug port isn't open")?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        &s,
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{DEBUG_PORT}\r\nConnection: close\r\n\r\n"
    )?;
    let mut rd = BufReader::new(&s);
    let mut line = String::new();
    let mut len = None;
    loop {
        line.clear();
        if rd.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse::<usize>().ok();
        }
    }
    let len = len.context("Steam's debug page list had no length")?;
    anyhow::ensure!(len < 4 << 20, "Steam's debug page list is too big");
    let mut body = vec![0u8; len];
    rd.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body);
    let pages: Vec<serde_json::Value> =
        serde_json::from_str(&body).context("Steam's debug page list didn't parse")?;
    for p in pages {
        let url = p["url"].as_str().unwrap_or("");
        if url.ends_with("vrOverlayKey=valve.steam.gamepadui.bar")
            && let Some(ws) = p["webSocketDebuggerUrl"].as_str()
        {
            // ws://127.0.0.1:8080/devtools/page/ID → /devtools/page/ID
            let rest = ws.split_once("://").map_or(ws, |r| r.1);
            return Ok(rest[rest.find('/').unwrap_or(0)..].to_string());
        }
    }
    bail!("the SteamVR dashboard bar isn't there (is SteamVR running?)")
}

impl Bar {
    fn open() -> Result<Self> {
        let path = bar_ws_path()?;
        let sock = TcpStream::connect_timeout(
            &([127, 0, 0, 1], DEBUG_PORT).into(),
            Duration::from_secs(2),
        )?;
        sock.set_nodelay(true)?;
        sock.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut w = sock.try_clone()?;
        write!(
            w,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{DEBUG_PORT}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: ZnJhbWUtZGlzcGxheS1wZWVr\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        )?;
        let mut rd = BufReader::new(sock.try_clone()?);
        let mut line = String::new();
        rd.read_line(&mut line)?;
        if !line.starts_with("HTTP/1.1 101") {
            bail!(
                "Steam's debug port refused the connection ({})",
                line.trim()
            );
        }
        loop {
            line.clear();
            if rd.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
        }
        Ok(Bar {
            sock,
            rd,
            next_id: 0,
        })
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let n = payload.len();
        let mut frame = vec![0x80 | opcode];
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if n < 65536 {
            frame.push(0x80 | 126);
            frame.extend((n as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend((n as u64).to_be_bytes());
        }
        // clients must mask; any mask will do on localhost
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x5eed, |d| d.subsec_nanos());
        let mask = (nanos ^ 0x9e37_79b9).to_be_bytes();
        frame.extend(mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.sock.write_all(&frame)?;
        Ok(())
    }

    fn read_frame(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut h = [0u8; 2];
        self.rd.read_exact(&mut h)?;
        let mut n = (h[1] & 0x7f) as u64;
        if n == 126 {
            let mut b = [0u8; 2];
            self.rd.read_exact(&mut b)?;
            n = u16::from_be_bytes(b) as u64;
        } else if n == 127 {
            let mut b = [0u8; 8];
            self.rd.read_exact(&mut b)?;
            n = u64::from_be_bytes(b);
        }
        anyhow::ensure!(n < 16 << 20, "oversized reply");
        let mut data = vec![0u8; n as usize];
        self.rd.read_exact(&mut data)?;
        Ok((h[0] & 0x0f, data))
    }

    /// Run `expr` in the page; its value as a string.
    fn eval(&mut self, expr: &str) -> Result<String> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = serde_json::json!({
            "id": id,
            "method": "Runtime.evaluate",
            "params": { "expression": expr, "returnByValue": true },
        });
        self.send(0x1, msg.to_string().as_bytes())?;
        let mut text = Vec::new();
        loop {
            let (op, data) = self.read_frame()?;
            match op {
                0x8 => bail!("Steam closed the debug connection"),
                0x9 => self.send(0xA, &data)?, // ping → pong
                0x0..=0x2 => {
                    text.extend(data);
                    let Ok(reply) = serde_json::from_slice::<serde_json::Value>(&text) else {
                        continue; // a fragment: wait for the rest
                    };
                    text.clear();
                    if reply["id"].as_u64() != Some(id) {
                        continue; // an event, or an older reply
                    }
                    let r = &reply["result"];
                    if !r["exceptionDetails"].is_null() {
                        bail!("dashboard script failed: {}", r["exceptionDetails"]);
                    }
                    return Ok(r["result"]["value"].as_str().unwrap_or("").to_string());
                }
                _ => {}
            }
        }
    }

    /// Call the helper (installing it first if the page was reloaded).
    fn helper(&mut self, call: &str) -> Result<String> {
        let expr = format!("window.{HELPER_NAME} ? window.{HELPER_NAME}.{call} : 'nohelper'");
        let mut v = self.eval(&expr)?;
        if v == "nohelper" {
            self.eval(HELPER)?;
            v = self.eval(&expr)?;
        }
        if v == "missing" {
            bail!("no Room View button on the SteamVR dashboard bar");
        }
        Ok(v)
    }
}

enum Cmd {
    /// Looking at a zone: Room View on (remembering whether it was already on).
    Peek,
    /// Looking away: Room View off again, if a peek turned it on.
    Unpeek,
    /// Keep checking whether Room View is on (once a second), or stop checking.
    Watch(bool),
    Quit,
}

/// Switches Room View from a thread of its own, so a slow reply never holds up the screens.
pub struct RoomView {
    tx: Sender<Cmd>,
    /// The last problem reaching the button (shown in the menu), cleared when it works again.
    pub problem: Arc<Mutex<Option<String>>>,
    /// Room View is on, as last seen (watched, or switched by a peek).
    on: Arc<std::sync::atomic::AtomicBool>,
    watching: bool,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RoomView {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let problem = Arc::new(Mutex::new(None));
        let p = problem.clone();
        let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let o = on.clone();
        let thread = std::thread::Builder::new()
            .name("room-view".into())
            .spawn(move || room_view_thread(rx, p, o))
            .ok();
        RoomView {
            tx,
            problem,
            on,
            watching: false,
            thread,
        }
    }

    /// Whether Room View is on (kept up to date only while watching).
    pub fn is_on(&self) -> bool {
        self.on.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn watch(&mut self, on: bool) {
        if on != self.watching {
            self.watching = on;
            let _ = self.tx.send(Cmd::Watch(on));
        }
    }

    pub fn peek(&self) {
        let _ = self.tx.send(Cmd::Peek);
    }

    pub fn unpeek(&self) {
        let _ = self.tx.send(Cmd::Unpeek);
    }

    pub fn problem(&self) -> Option<String> {
        self.problem.lock().ok().and_then(|p| p.clone())
    }

    /// Put Room View back if a peek turned it on, then stop (waits up to about 3 s).
    pub fn stop(mut self) {
        let _ = self.tx.send(Cmd::Unpeek);
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

fn room_view_thread(
    rx: Receiver<Cmd>,
    problem: Arc<Mutex<Option<String>>>,
    on: Arc<std::sync::atomic::AtomicBool>,
) {
    let set_on = |v: bool| on.store(v, std::sync::atomic::Ordering::Relaxed);
    let mut watching = false;
    let mut bar: Option<Bar> = None;
    // Room View was off and a peek turned it on: looking away turns it off again.
    let mut turned_on = false;
    let mut last_fail: Option<Instant> = None;
    let mut run = |bar: &mut Option<Bar>, call: &str| -> Option<String> {
        // after a failure, don't hammer Steam: one try every 2 s
        if bar.is_none() && last_fail.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return None;
        }
        for attempt in 0..2 {
            let r = (|| -> Result<String> {
                if bar.is_none() {
                    *bar = Some(Bar::open()?);
                }
                bar.as_mut().unwrap().helper(call)
            })();
            match r {
                Ok(v) => {
                    if let Ok(mut p) = problem.lock()
                        && p.take().is_some()
                    {
                        info!("Room View: reachable again");
                    }
                    last_fail = None;
                    return Some(v);
                }
                Err(e) => {
                    *bar = None; // reconnect (Steam's UI may have restarted)
                    if attempt == 1 {
                        let msg = format!("{e:#}");
                        if let Ok(mut p) = problem.lock() {
                            if p.as_deref() != Some(&msg) {
                                warn!("Room View: {msg}");
                            }
                            *p = Some(msg);
                        }
                        last_fail = Some(Instant::now());
                    }
                }
            }
        }
        None
    };
    loop {
        let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if watching && let Some(state) = run(&mut bar, "get()") {
                    set_on(state == "on");
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match cmd {
            Cmd::Watch(w) => watching = w,
            Cmd::Peek => {
                if let Some(was) = run(&mut bar, "set(true)") {
                    set_on(true);
                    turned_on |= was == "off";
                    if was == "off" {
                        info!("peek: Room View on");
                    } else {
                        info!("peek: Room View was already on (left as it is)");
                    }
                }
            }
            Cmd::Unpeek => {
                if turned_on && run(&mut bar, "set(false)").is_some() {
                    turned_on = false;
                    set_on(false);
                    info!("peek: Room View off");
                }
            }
            Cmd::Quit => break,
        }
    }
}

/// `frame-display peek [on|off]`: read Room View's state through the dashboard bar, or switch it.
pub fn run_test(args: &[String]) -> Result<()> {
    if args.first().map(String::as_str) == Some("gaze") {
        return gaze_test();
    }
    let mut bar = Bar::open()?;
    let call = match args.first().map(String::as_str) {
        Some("on") => "set(true)",
        Some("off") => "set(false)",
        _ => "get()",
    };
    let before = bar.helper(call)?;
    println!("Room View was {before}");
    if call != "get()" {
        std::thread::sleep(Duration::from_millis(300));
        println!("now asked to be {}", args[0]);
    }
    Ok(())
}

/// `frame-display peek gaze`: for 30 s, print where the headset looks relative to each saved
/// zone (to see why a peek does or doesn't happen). Read-only.
fn gaze_test() -> Result<()> {
    let vr = Vr::init_overlay()?;
    let l = layout::Layouts::load();
    println!(
        "{} zones; peek {}",
        l.zones.len(),
        if l.peek { "on" } else { "off" }
    );
    for _ in 0..60 {
        let dash = vr.dashboard_visible();
        match vr.hmd_pose() {
            Some(h) => {
                let (eye, dir) = gaze(&h);
                let mut line = format!(
                    "eye {:.2},{:.2},{:.2} looking {:.2},{:.2},{:.2} dashboard {}",
                    eye[0], eye[1], eye[2], dir[0], dir[1], dir[2], dash
                );
                for (i, z) in l.zones.iter().enumerate() {
                    match zone_hit(eye, dir, z) {
                        Some((t, x, y)) => {
                            line += &format!(
                                " | zone {i}: {t:.2} m away, {x:+.2} across, {y:+.2} up (half size {:.2}×{:.2}){}",
                                z.width_m / 2.0,
                                z.height_m() / 2.0,
                                if looks_at(eye, dir, z, GAZE_MARGIN_M) {
                                    " LOOKING"
                                } else {
                                    ""
                                }
                            )
                        }
                        None => line += &format!(" | zone {i}: not in front"),
                    }
                }
                println!("{line}");
            }
            None => println!("headset not tracking"),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Looking at a zone

/// Where the headset looks: its position and forward direction.
pub fn gaze(hmd: &sys::HmdMatrix34_t) -> ([f32; 3], [f32; 3]) {
    let m = &hmd.m;
    ([m[0][3], m[1][3], m[2][3]], [-m[0][2], -m[1][2], -m[2][2]])
}

/// How close to a zone the gaze must pass (metres beyond its edges): head direction isn't
/// exactly where the eyes look, so zones are a little generous.
pub const GAZE_MARGIN_M: f32 = 0.07;

/// Whether a ray from `eye` along `dir` passes through the zone (within `margin` of it), and
/// the zone is no more than 3 m away.
pub fn looks_at(eye: [f32; 3], dir: [f32; 3], z: &Placement, margin: f32) -> bool {
    zone_hit(eye, dir, z).is_some_and(|(_, x, y)| {
        x.abs() <= z.width_m / 2.0 + margin && y.abs() <= z.height_m() / 2.0 + margin
    })
}

/// Where a ray from `eye` along `dir` meets the zone's plane: distance, and the point's offset
/// from the zone's centre (across, up), if it's in front and within 3 m.
pub fn zone_hit(eye: [f32; 3], dir: [f32; 3], z: &Placement) -> Option<(f32, f32, f32)> {
    let r = z.rotation();
    let col = |c: usize| [r[0][c], r[1][c], r[2][c]];
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let n = col(2);
    let denom = dot(dir, n);
    if denom.abs() < 1e-4 {
        return None;
    }
    let to = [0, 1, 2].map(|i| z.pos[i] - eye[i]);
    let t = dot(to, n) / denom;
    if !(0.0..=3.0).contains(&t) {
        return None;
    }
    let hit = [0, 1, 2].map(|i| eye[i] + dir[i] * t - z.pos[i]);
    Some((t, dot(hit, col(0)), dot(hit, col(1))))
}

/// A new zone: low and ahead, lying back to face you like a keyboard on a desk.
pub fn new_zone(hmd: Option<&sys::HmdMatrix34_t>, others: usize) -> Placement {
    let (eye, fwd) = layout::viewer(hmd);
    // a little to the side for each zone already there, so they don't land on each other
    let side = match others {
        0 => 0.0,
        n if n % 2 == 1 => 0.45 * n.div_ceil(2) as f32,
        n => -0.45 * (n / 2) as f32,
    };
    let (d, drop) = (0.5f32, 0.5f32);
    let a = fwd - side / d.max(0.3);
    let mut p = Placement::new(
        [eye[0] + a.sin() * d, eye[1] - drop, eye[2] + a.cos() * d],
        0.45,
    );
    p.aspect = NEW_SHAPE;
    p.face(eye);
    p.pitch = -(drop / d).atan(); // tilted back, face up towards you
    p
}

/// A new zone's shape (width / height): about a keyboard's. Pull its edges to change it.
pub const NEW_SHAPE: f32 = 2.6;

pub const ZONE_MIN_W: f32 = 0.12;
pub const ZONE_MAX_W: f32 = 1.6;

// ---------------------------------------------------------------------------------------------
// Zones in VR

/// The outline image's width in pixels (its height follows the zone's shape).
const FRAME_PX: u32 = 512;
const BAR_PX: (u32, u32) = (96, 72);
/// Same scale as the screens' bars.
const BAR_W_M: f32 = 0.575 * BAR_PX.0 as f32 / 1176.0;
const B_REMOVE: (f32, f32) = (6.0, 90.0);
const ZONE_MIN_H: f32 = 0.06;
const ZONE_MAX_H: f32 = 1.2;
/// Corner handles: curved lines floating just outside each corner; pull one to resize.
const HANDLE_PX: u32 = 128;
const HANDLE_M: f32 = 0.06;
/// Where the arc's centre of curvature sits in the handle image (fraction from its
/// inner corner's opposite side): on the zone's corner.
const HANDLE_PIVOT: f32 = 0.42;
/// While carried, how far the zone goes each frame towards where the hand puts it (smooths
/// the hand's shake; 1 = no smoothing).
const CARRY_FOLLOW: f32 = 0.35;
/// Thumbstick while carrying: metres along the laser per event at full deflection.
/// Thumbstick in Manage zones, per event at full deflection: size (a fraction of it), and
/// angle (radians). Clicking the stick switches between the two.
const STICK_SIZE: f32 = 0.006;
const STICK_ANGLE: f32 = 0.007;
/// The thumbstick click (EVRButtonId k_EButton_Axis0).
const STICK_CLICK: u64 = 1 << 32;
/// Smallest and largest zone edge, metres.
const ZONE_MIN_M: f32 = 0.05;
const ZONE_MAX_M: f32 = 3.0;
/// While resizing, the outline is drawn again at most this often (uploads are rationed).
const RESIZE_REDRAW: Duration = Duration::from_millis(400);
/// The thin outline's opacity while you're not working on the zone: hardly there.
const FAINT_ALPHA: f32 = 0.12;
/// Corner handles: how far the hand's movement resizes (1: the laser's hit exactly), how
/// quickly the zone eases to the new size, the largest jump that counts (the laser nearly
/// along the zone's plane), and how much a corner grows while pointed at.
const RESIZE_GAIN: f32 = 0.45;
const RESIZE_FOLLOW: f32 = 0.3;
const RESIZE_MAX_M: f32 = 1.5;
const HANDLE_HOVER_GROW: f32 = 1.35;
const REMOVE_CONFIRM: Duration = Duration::from_secs(2);

/// A zone's outline, twice, one above the other: on top a thin line (how a zone sits while
/// you're not working on it), below it the solid frame with corner marks (while you are).
/// Switching is a change of texture bounds, not an upload. Returns the image and the height
/// of one version.
pub fn frame_image(aspect: f32) -> (Vec<u8>, u32) {
    let w = FRAME_PX;
    let h = ((w as f32 / aspect.max(0.2)).round() as u32).clamp(32, 1024);
    let thin = frame_version(aspect, true);
    let mut img = thin.0;
    img.extend(frame_version(aspect, false).0);
    (img, h)
}

fn frame_version(aspect: f32, thin: bool) -> (Vec<u8>, u32) {
    let w = FRAME_PX;
    let h = ((w as f32 / aspect.max(0.2)).round() as u32).clamp(32, 1024);
    let col = art::themed(LAVENDER);
    let ink = INK;
    let (wf, hf) = (w as f32, h as f32);
    let r = 28.0;
    let mut img = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            // distance inside the rounded rectangle's edge (positive = inside)
            let (qx, qy) = (
                (px - wf / 2.0).abs() - (wf / 2.0 - r),
                (py - hf / 2.0).abs() - (hf / 2.0 - r),
            );
            let d = -(qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r);
            if thin {
                // a 3 px line just inside the edge
                let k = (1.0 - ((d - 3.0).abs() - 1.5).clamp(0.0, 1.0)).max(0.0);
                let o = ((y * w + x) * 4) as usize;
                img[o..o + 4].copy_from_slice(&[
                    col[0] as u8,
                    col[1] as u8,
                    col[2] as u8,
                    (k * 255.0) as u8,
                ]);
                continue;
            }
            // a thick lavender band with a thin dark line inside it, so it shows on any room
            let band = (d.clamp(0.0, 1.0)) * (1.0 - ((d - 10.0).clamp(0.0, 1.0)));
            let line = (1.0 - ((d - 10.0).abs() - 1.5).clamp(0.0, 1.0)) * band.max(0.0);
            let corner = {
                let (cx, cy) = (px.min(wf - px), py.min(hf - py));
                // L-shaped marks in each corner, inside the band
                let arm = 70.0;
                ((cx < arm && (14.0..22.0).contains(&cy))
                    || (cy < arm && (14.0..22.0).contains(&cx)))
                    && d > 0.0
            };
            let (c, a) = if line > 0.0 {
                (ink, 0.9 * line + band * 0.1)
            } else if band > 0.0 || corner {
                (col, if corner { 1.0 } else { band })
            } else {
                ([0.0; 3], 0.0)
            };
            let o = ((y * w + x) * 4) as usize;
            img[o..o + 4].copy_from_slice(&[c[0] as u8, c[1] as u8, c[2] as u8, (a * 255.0) as u8]);
        }
    }
    (img, h)
}

/// A zone's bar: [ × ]. `armed`: a check instead (tap again).
pub fn bar_image(armed: bool) -> Vec<u8> {
    let shadow = 6.0;
    let (top, bot) = (2.0, BAR_PX.1 as f32 - shadow - 2.0);
    let cy = (top + bot) / 2.0;
    let pink = if armed {
        [255.0, 128.0, 128.0]
    } else {
        [255.0, 179.0, 209.0]
    };
    let chips: [Chip; 1] = [(B_REMOVE.0, top, B_REMOVE.1, bot, 14.0, pink)];
    let x = (B_REMOVE.0 + B_REMOVE.1) / 2.0;
    let mut segs: Vec<Seg> = Vec::new();
    if armed {
        segs.push((x - 13.0, cy, x - 4.0, cy + 10.0, 4.0));
        segs.push((x - 4.0, cy + 10.0, x + 14.0, cy - 11.0, 4.0));
    } else {
        segs.push((x - 11.0, cy - 11.0, x + 11.0, cy + 11.0, 4.0));
        segs.push((x - 11.0, cy + 11.0, x + 11.0, cy - 11.0, 4.0));
    }
    art::paint(BAR_PX.0, BAR_PX.1, &chips, &segs, shadow, 4.5)
}

/// Corner `k` (0 bottom-left, 1 bottom-right, 2 top-left, 3 top-right): which side it's on
/// across (-1 left, +1 right) and up (-1 bottom, +1 top).
fn corner_sides(k: usize) -> (f32, f32) {
    (
        if k % 2 == 1 { 1.0 } else { -1.0 },
        if k >= 2 { 1.0 } else { -1.0 },
    )
}

/// A corner handle: a thick curved line bending round corner `k` of the zone, white with a
/// dark edge so it shows on any room.
pub fn handle_image(k: usize) -> Vec<u8> {
    let n = HANDLE_PX;
    let (sx, sy) = corner_sides(k);
    let nf = n as f32;
    // the centre of curvature, towards the zone's inside (image y runs down)
    let c = (
        nf * (0.5 - sx * HANDLE_PIVOT),
        nf * (0.5 + sy * HANDLE_PIVOT),
    );
    let radius = nf * 0.52;
    let (stroke, edge) = (9.0f32, 2.5f32);
    let mut img = vec![0u8; (n * n * 4) as usize];
    for y in 0..n {
        for x in 0..n {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let (dx, dy) = (px - c.0, py - c.1);
            // only the quarter facing out of the corner, with round ends
            let (ox, oy) = (dx * sx, -dy * sy);
            let d = if ox >= 0.0 && oy >= 0.0 {
                (dx.hypot(dy) - radius).abs()
            } else {
                let end_a = (c.0 + sx * radius - px).hypot(c.1 - py);
                let end_b = (c.0 - px).hypot(c.1 - sy * radius - py);
                end_a.min(end_b)
            };
            let o = ((y * n + x) * 4) as usize;
            let a_out = (stroke + edge - d).clamp(0.0, 1.0);
            let a_in = (stroke - d).clamp(0.0, 1.0);
            let v = (255.0 * a_in) as u8;
            img[o..o + 4].copy_from_slice(&[
                v.max(40),
                v.max(40),
                v.max(50),
                (a_out * 245.0) as u8,
            ]);
        }
    }
    img
}

/// The zone's edges in its own plane/// The zone's edges in its own plane (metres from its centre): left, right, bottom, top.
type Rect = [f32; 4];

/// What the trigger is doing to a zone.
enum Grab {
    /// Dragged on the end of the laser: it moves with the hand but keeps its angle (the
    /// thumbstick sets size or angle).
    Carry {
        device: u32,
        /// The zone's centre in the controller's frame at the grab.
        offset: [f32; 3],
    },
    /// Pulling corner handle edges (the others stay where they are).
    Resize {
        device: u32,
        hit0: [f32; 3],
        pos0: [f32; 3],
        rect0: Rect,
        edges: [bool; 4],
        corner: usize,
    },
}

impl Grab {
    fn device(&self) -> u32 {
        match self {
            Grab::Carry { device, .. } | Grab::Resize { device, .. } => *device,
        }
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Where a controller's pointing ray meets the plane through `point` with normal `n`.
fn ray_hits_plane(c: &sys::HmdMatrix34_t, point: [f32; 3], n: [f32; 3]) -> Option<[f32; 3]> {
    let m = c.m;
    let o = [m[0][3], m[1][3], m[2][3]];
    let d = [-m[0][2], -m[1][2], -m[2][2]];
    let den = dot(d, n);
    if den.abs() < 0.05 {
        return None; // nearly along the plane: the hit would fly off
    }
    let t = dot([0, 1, 2].map(|i| point[i] - o[i]), n) / den;
    (0.0..4.0)
        .contains(&t)
        .then(|| [0, 1, 2].map(|i| o[i] + d[i] * t))
}

/// The rectangle after pulling `edges` by (du, dv), kept within the size limits by stopping
/// the edges that move.
pub fn pull(rect: Rect, edges: [bool; 4], du: f32, dv: f32) -> Rect {
    let [mut l, mut r, mut b, mut t] = rect;
    if edges[0] {
        l = (l + du).clamp(r - ZONE_MAX_W, r - ZONE_MIN_W);
    }
    if edges[1] {
        r = (r + du).clamp(l + ZONE_MIN_W, l + ZONE_MAX_W);
    }
    if edges[2] {
        b = (b + dv).clamp(t - ZONE_MAX_H, t - ZONE_MIN_H);
    }
    if edges[3] {
        t = (t + dv).clamp(b + ZONE_MIN_H, b + ZONE_MAX_H);
    }
    [l, r, b, t]
}

/// What happened to a zone this frame.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub enum ZoneAction {
    None,
    /// Moved, resized or reshaped: save.
    Changed,
    /// × confirmed.
    Remove,
}

pub struct Zone {
    pub place: Placement,
    frame: OverlayHandle,
    bar: OverlayHandle,
    /// Window mode: the camera's picture of the spot, under the outline (window.rs).
    video: OverlayHandle,
    video_shown: bool,
    /// The corner handles (corner_sides order), shown with the bar.
    handles: [OverlayHandle; 4],
    drag: Option<Grab>,
    /// The aspect the outline was drawn for, and when (redrawn sparingly while resizing).
    drawn_aspect: f32,
    drawn_at: Instant,
    remove_armed: Option<Instant>,
    /// Corners drawn larger (pointed at, or being pulled).
    handle_big: [bool; 4],
    /// The thumbstick sets the angle (else the size); the click as last seen; the controller
    /// last pointing at the zone; the last stick change (redraw the outline after).
    stick_angle: bool,
    click_down: bool,
    laser_dev: Option<u32>,
    stick_at: Option<Instant>,
    /// Drawn solid (Some(true)) or thin (Some(false)); None: not set up yet.
    solid: Option<bool>,
    /// The thin outline shows while you're not working on the zone (off: invisible, but
    /// pointing at it still brings it up).
    outline: bool,
    frame_h: u32,
    shown: bool,
    /// Manage zones (from the menu): the frame, its bar and corners show and take the laser.
    /// Otherwise the zone is invisible (or a faint outline) and the laser passes through.
    managing: bool,
}

impl Zone {
    /// `n`: a number unique among live zones (overlay keys must differ).
    pub fn new(vr: &Vr, n: u64, place: Placement) -> Result<Self> {
        let frame = vr.create_overlay(
            &format!("frame-mac-display.zone.{n}"),
            &format!("Peek zone {n}"),
        )?;
        let bar = vr.create_overlay(
            &format!("frame-mac-display.zonebar.{n}"),
            &format!("Peek zone {n} handle"),
        )?;
        let video = vr.create_overlay(
            &format!("frame-mac-display.zonevideo.{n}"),
            &format!("Window zone {n}"),
        )?;
        let mut handles = [0; 4];
        for (k, h) in handles.iter_mut().enumerate() {
            *h = vr.create_overlay(
                &format!("frame-mac-display.zonecorner.{n}.{k}"),
                &format!("Peek zone {n} corner"),
            )?;
            vr.set_sort_order(*h, 3);
            vr.set_width(*h, HANDLE_M)?;
            vr.enable_mouse(*h, HANDLE_PX as f32, HANDLE_PX as f32)?;
            vr.set_raw_once(*h, &mut handle_image(k), HANDLE_PX, HANDLE_PX)?;
        }
        vr.set_sort_order(video, 0);
        vr.set_sort_order(frame, 1);
        vr.set_sort_order(bar, 2);
        vr.set_width(bar, BAR_W_M)?;
        vr.enable_mouse(bar, BAR_PX.0 as f32, BAR_PX.1 as f32)?;
        vr.set_raw_once(bar, &mut bar_image(false), BAR_PX.0, BAR_PX.1)?;
        let mut z = Zone {
            place,
            frame,
            bar,
            video,
            video_shown: false,
            handles,
            drag: None,
            drawn_aspect: 0.0,
            drawn_at: Instant::now(),
            remove_armed: None,
            handle_big: [false; 4],
            stick_angle: false,
            click_down: false,
            laser_dev: None,
            stick_at: None,
            solid: None,
            outline: true,
            frame_h: 0,
            shown: false,
            managing: false,
        };
        z.redraw_frame(vr);
        z.apply(vr);
        Ok(z)
    }

    fn redraw_frame(&mut self, vr: &Vr) {
        self.drawn_aspect = self.place.aspect;
        self.drawn_at = Instant::now();
        let (mut img, h) = frame_image(self.place.aspect);
        let _ = vr.set_raw_once(self.frame, &mut img, FRAME_PX, h * 2);
        if h != self.frame_h {
            // the laser on the zone itself: pointing at it, grabbing it, the thumbstick
            self.frame_h = h;
            if self.managing {
                let _ = vr.enable_mouse(self.frame, FRAME_PX as f32, h as f32);
            } else {
                vr.disable_mouse(self.frame);
            }
        }
        self.solid = None; // set the bounds again
    }

    /// Thin and faded, or solid with its bar.
    fn set_solid(&mut self, vr: &Vr, solid: bool) {
        if self.solid == Some(solid) {
            return;
        }
        if solid {
            vr.set_texture_bounds(self.frame, 0.0, 0.5, 1.0, 1.0);
            vr.set_alpha(self.frame, 1.0);
            if self.shown {
                let _ = vr.show(self.frame);
                let _ = vr.show(self.bar);
                for h in self.handles {
                    let _ = vr.show(h);
                }
            }
        } else {
            vr.set_texture_bounds(self.frame, 0.0, 0.0, 1.0, 0.5);
            vr.set_alpha(self.frame, FAINT_ALPHA);
            if self.outline && self.shown {
                let _ = vr.show(self.frame);
            } else {
                vr.hide(self.frame);
            }
            vr.hide(self.bar);
            for h in self.handles {
                vr.hide(h);
            }
        }
        self.solid = Some(solid);
    }

    /// Light/dark changed: draw it again (two uploads, once).
    pub fn retheme(&mut self, vr: &Vr) {
        self.redraw_frame(vr);
        let _ = vr.set_raw_once(
            self.bar,
            &mut bar_image(self.remove_armed.is_some()),
            BAR_PX.0,
            BAR_PX.1,
        );
    }

    fn apply(&self, vr: &Vr) {
        let _ = vr.set_width(self.frame, self.place.width_m);
        let _ = vr.set_transform(self.frame, &self.place.transform());
        let _ = vr.set_width(self.video, self.place.width_m);
        let _ = vr.set_transform(self.video, &self.place.transform());
        let bar_h = BAR_W_M * BAR_PX.1 as f32 / BAR_PX.0 as f32;
        let _ = vr.set_transform(
            self.bar,
            &self.place.bar_transform(self.place.height_m(), bar_h),
        );
        // each corner's curve bends round its corner, just in front of the zone
        let (w, h) = (self.place.width_m, self.place.height_m());
        let off = HANDLE_M * HANDLE_PIVOT;
        for (k, &hd) in self.handles.iter().enumerate() {
            let (sx, sy) = corner_sides(k);
            let at = [sx * (w / 2.0 + off), sy * (h / 2.0 + off), 0.006];
            let _ = vr.set_transform(hd, &self.place.pose(at));
        }
    }

    /// Show the faint outline, or nothing, while you're not working on the zone.
    pub fn set_outline(&mut self, vr: &Vr, on: bool) {
        if on != self.outline {
            self.outline = on;
            if self.solid == Some(false) {
                self.solid = None; // set the alpha again
                self.set_solid(vr, false);
            }
        }
    }

    /// Manage zones on or off: the zone's frame and controls, or nothing in the way.
    pub fn set_managing(&mut self, vr: &Vr, on: bool) {
        if on == self.managing {
            return;
        }
        self.managing = on;
        if on {
            let _ = vr.enable_mouse(self.frame, FRAME_PX as f32, self.frame_h as f32);
        } else {
            vr.disable_mouse(self.frame);
            self.drag = None;
            self.remove_armed = None;
        }
        self.solid = None;
        self.set_solid(vr, on);
    }

    pub fn set_shown(&mut self, vr: &Vr, on: bool) {
        if on == self.shown {
            return;
        }
        self.shown = on;
        if on {
            self.solid = None; // show what it should
            self.set_solid(vr, self.managing);
        } else {
            vr.hide(self.frame);
            vr.hide(self.bar);
            for h in self.handles {
                vr.hide(h);
            }
            self.hide_video(vr);
        }
    }

    /// Move it (bring it to you); its shape and size stay.
    pub fn set_place(&mut self, vr: &Vr, mut p: Placement) {
        p.aspect = self.place.aspect;
        p.width_m = self.place.width_m;
        self.place = p;
        self.drag = None;
        self.apply(vr);
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn hovered(&self, vr: &Vr) -> bool {
        vr.is_hover_target(self.bar)
            || vr.is_hover_target(self.frame)
            || self.handles.iter().any(|&h| vr.is_hover_target(h))
    }

    /// The zone's axes: across (+x), up its face (+y), and out of its face (normal).
    fn axes(&self) -> [[f32; 3]; 3] {
        let r = self.place.rotation();
        [0, 1, 2].map(|j| [r[0][j], r[1][j], r[2][j]])
    }

    fn rect(&self) -> Rect {
        let (w, h) = (self.place.width_m, self.place.height_m());
        [-w / 2.0, w / 2.0, -h / 2.0, h / 2.0]
    }

    /// The trigger went down on the zone: hold it like a tablet.
    fn carry(&mut self, vr: &Vr, dev: u32) {
        if let Some(c) = vr.device_pose(dev) {
            let cm = c.m;
            let rel = [0, 1, 2].map(|i| self.place.pos[i] - cm[i][3]);
            let offset = [0, 1, 2].map(|i| (0..3).map(|r| cm[r][i] * rel[r]).sum());
            self.drag = Some(Grab::Carry {
                device: dev,
                offset,
            });
        }
    }

    /// The trigger went down on corner handle `k`: pull that corner.
    fn grab_corner(&mut self, vr: &Vr, dev: u32, k: usize) {
        let Some(c) = vr.device_pose(dev) else {
            return;
        };
        let [_, _, n] = self.axes();
        let pos0 = self.place.pos;
        let hit0 = ray_hits_plane(&c, pos0, n).unwrap_or(pos0);
        let (sx, sy) = corner_sides(k);
        self.drag = Some(Grab::Resize {
            device: dev,
            hit0,
            pos0,
            rect0: self.rect(),
            edges: [sx < 0.0, sx > 0.0, sy < 0.0, sy > 0.0],
            corner: k,
        });
    }

    /// Thumbstick in Manage zones: size (left/right: width, up/down: height) or, after a
    /// click, angle (up/down: tilt, left/right: turn).
    fn stick(&mut self, vr: &Vr, x: f32, y: f32) {
        if self.stick_angle {
            self.place.pitch = (self.place.pitch + y * STICK_ANGLE).clamp(-1.55, 1.55);
            self.place.yaw -= x * STICK_ANGLE;
        } else {
            let w = (self.place.width_m * (1.0 + x * STICK_SIZE)).clamp(ZONE_MIN_M, ZONE_MAX_M);
            let h =
                (self.place.height_m() * (1.0 + y * STICK_SIZE)).clamp(ZONE_MIN_M, ZONE_MAX_M);
            self.place.width_m = w;
            self.place.aspect = w / h;
            if self.drawn_at.elapsed() >= RESIZE_REDRAW
                && (self.place.aspect - self.drawn_aspect).abs() > 0.01
            {
                self.redraw_frame(vr);
            }
        }
        self.stick_at = Some(Instant::now());
        self.apply(vr);
    }

    /// The thumbstick click, on the controller pointing at the zone (or dragging it).
    fn watch_click(&mut self, vr: &Vr) {
        let dev = match &self.drag {
            Some(g) => Some(g.device()),
            None => self.laser_dev.filter(|_| self.pointed_at(vr)),
        };
        let pressed = dev
            .and_then(|d| vr.controller_buttons(d))
            .is_some_and(|b| b & STICK_CLICK != 0);
        if pressed && !self.click_down {
            self.stick_angle = !self.stick_angle;
            info!(
                "peek zone: thumbstick sets {}",
                if self.stick_angle { "angle" } else { "size" }
            );
        }
        self.click_down = pressed;
    }

    fn pointed_at(&self, vr: &Vr) -> bool {
        vr.is_hover_target(self.frame) || self.handles.iter().any(|&h| vr.is_hover_target(h))
    }

    /// The grab in progress, followed: carried, or a corner pulled.
    fn follow(&mut self, vr: &Vr) {
        let Some(dev) = self.drag.as_ref().map(Grab::device) else {
            return;
        };
        let Some(c) = vr.device_pose(dev) else {
            return;
        };
        let [ax, ay, n] = self.axes();
        match self.drag.as_ref().unwrap() {
            Grab::Carry { offset, .. } => {
                let cm = c.m;
                let want = [0, 1, 2]
                    .map(|r| cm[r][3] + (0..3).map(|i| cm[r][i] * offset[i]).sum::<f32>());
                // ease towards where the hand puts it: steady, not shaky
                let k = CARRY_FOLLOW;
                self.place.pos =
                    [0, 1, 2].map(|i| self.place.pos[i] + (want[i] - self.place.pos[i]) * k);
                self.apply(vr);
            }
            Grab::Resize {
                hit0,
                pos0,
                rect0,
                edges,
                ..
            } => {
                if let Some(hit) = ray_hits_plane(&c, *pos0, n)
                    && let d = [0, 1, 2].map(|i| (hit[i] - hit0[i]) * RESIZE_GAIN)
                    && dot(d, d).sqrt() < RESIZE_MAX_M
                {
                    let [l, r, b, t] = pull(*rect0, *edges, dot(d, ax), dot(d, ay));
                    let (cu, cv) = ((l + r) / 2.0, (b + t) / 2.0);
                    let want = [0, 1, 2].map(|i| pos0[i] + ax[i] * cu + ay[i] * cv);
                    // ease towards it, like carrying: steady, not jumpy
                    let k = RESIZE_FOLLOW;
                    let (w0, h0) = (self.place.width_m, self.place.height_m());
                    let (w1, h1) = (w0 + (r - l - w0) * k, h0 + (t - b - h0) * k);
                    self.place.pos =
                        [0, 1, 2].map(|i| self.place.pos[i] + (want[i] - self.place.pos[i]) * k);
                    self.place.width_m = w1;
                    self.place.aspect = w1 / h1;
                    if self.drawn_at.elapsed() >= RESIZE_REDRAW
                        && (self.place.aspect - self.drawn_aspect).abs() > 0.01
                    {
                        self.redraw_frame(vr);
                    }
                    self.apply(vr);
                }
            }
        }
    }

    /// The trigger came up: the grab ends (and the outline fits the new shape).
    fn release(&mut self, vr: &Vr) -> bool {
        if self.drag.take().is_none() {
            return false;
        }
        if (self.place.aspect - self.drawn_aspect).abs() > 1e-4 {
            self.redraw_frame(vr);
            self.apply(vr);
        }
        true
    }

    /// Laser input on the zone, its corners and its bar, the grab in progress, and solid or
    /// faint.
    pub fn handle(&mut self, vr: &Vr, _dt: f32) -> ZoneAction {
        let mut action = ZoneAction::None;
        let hover = |t: u32| {
            matches!(
                t,
                sys::EVREventType_EVREventType_VREvent_MouseMove
                    | sys::EVREventType_EVREventType_VREvent_MouseEnter
                    | sys::EVREventType_EVREventType_VREvent_MouseButtonDown
                    | sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                    | sys::EVREventType_EVREventType_VREvent_ScrollSmooth
            )
        };
        // the zone itself (Manage zones): holding the trigger drags it; the thumbstick sets
        // its size, or after a click its angle
        while let Some(ev) = vr.poll_overlay_event(self.frame) {
            let t = ev.eventType;
            if hover(t) {
                self.laser_dev = Some(ev.trackedDeviceIndex);
            }
            if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                self.carry(vr, ev.trackedDeviceIndex);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp {
                if self.release(vr) {
                    action = action.max(ZoneAction::Changed);
                }
            } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth {
                let s = unsafe { ev.data.scroll };
                if self.managing && (s.xdelta != 0.0 || s.ydelta != 0.0) {
                    self.stick(vr, s.xdelta, s.ydelta);
                    action = action.max(ZoneAction::Changed);
                }
            }
        }
        for k in 0..4 {
            while let Some(ev) = vr.poll_overlay_event(self.handles[k]) {
                let t = ev.eventType;
                if hover(t) {
                    self.laser_dev = Some(ev.trackedDeviceIndex);
                }
                if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                    self.grab_corner(vr, ev.trackedDeviceIndex, k);
                } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                    && self.release(vr)
                {
                    action = action.max(ZoneAction::Changed);
                }
            }
        }
        while let Some(ev) = vr.poll_overlay_event(self.bar) {
            let t = ev.eventType;
            if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                if self.remove_armed.is_some_and(|t| t > Instant::now()) {
                    action = action.max(ZoneAction::Remove);
                } else {
                    self.remove_armed = Some(Instant::now() + REMOVE_CONFIRM);
                    let _ = vr.set_raw_once(self.bar, &mut bar_image(true), BAR_PX.0, BAR_PX.1);
                }
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp && self.release(vr)
            {
                action = action.max(ZoneAction::Changed);
            }
        }
        if self.remove_armed.is_some_and(|t| t <= Instant::now()) {
            self.remove_armed = None;
            let _ = vr.set_raw_once(self.bar, &mut bar_image(false), BAR_PX.0, BAR_PX.1);
        }
        self.follow(vr);
        // solid, with its bar and corners, all the time you're managing zones
        self.set_solid(vr, self.managing);
        if self.managing {
            self.watch_click(vr);
        }
        // the stick's resize settled: the outline fits the new shape
        if self.stick_at.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
            self.stick_at = None;
            if (self.place.aspect - self.drawn_aspect).abs() > 1e-4 {
                self.redraw_frame(vr);
                self.apply(vr);
            }
        }
        // a corner pointed at (or pulled) grows a little: "you can grab this"
        for k in 0..4 {
            let pulled = matches!(&self.drag, Some(Grab::Resize { corner, .. }) if *corner == k);
            let big = self.managing && (pulled || vr.is_hover_target(self.handles[k]));
            if big != self.handle_big[k] {
                self.handle_big[k] = big;
                let w = HANDLE_M * if big { HANDLE_HOVER_GROW } else { 1.0 };
                let _ = vr.set_width(self.handles[k], w);
            }
        }
        action
    }

    /// Window mode: show this picture (a rendered Vulkan image whose top `rows_frac` of rows
    /// is the zone).
    pub fn show_video(&mut self, vr: &Vr, tex: &mut sys::VRVulkanTextureData_t, rows_frac: f32) {
        if !self.shown {
            return;
        }
        vr.set_texture_bounds(self.video, 0.0, 0.0, 1.0, rows_frac);
        if vr.set_texture_vulkan(self.video, tex).is_ok() && !self.video_shown {
            let _ = vr.show(self.video);
            self.video_shown = true;
        }
    }

    pub fn hide_video(&mut self, vr: &Vr) {
        if self.video_shown {
            vr.hide(self.video);
            self.video_shown = false;
        }
    }

    pub fn destroy(self, vr: &Vr) {
        for h in self.handles {
            vr.destroy_overlay(h);
        }
        vr.destroy_overlay(self.video);
        vr.destroy_overlay(self.frame);
        vr.destroy_overlay(self.bar);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone_ahead() -> Placement {
        // 1 m ahead (-Z), facing back at the origin
        let mut p = Placement::new([0.0, 1.0, -1.0], 0.5);
        p.aspect = 2.0;
        p.face([0.0, 1.0, 0.0]);
        p
    }

    #[test]
    fn looking_straight_at_a_zone_hits_it() {
        let z = zone_ahead();
        let eye = [0.0, 1.0, 0.0];
        assert!(looks_at(eye, [0.0, 0.0, -1.0], &z, 0.0));
        // 0.2 m to the side at 1 m: inside a 0.5 m wide zone
        let d = [0.2, 0.0, -1.0];
        assert!(looks_at(eye, d, &z, 0.0));
        // 0.4 m to the side: outside, but within a generous margin
        let d = [0.4, 0.0, -1.0];
        assert!(!looks_at(eye, d, &z, 0.0));
        assert!(looks_at(eye, d, &z, 0.2));
        // looking the other way never hits it
        assert!(!looks_at(eye, [0.0, 0.0, 1.0], &z, 0.5));
        // height: 0.5 / 2 = 0.25 m tall, so 0.2 m up is outside
        assert!(!looks_at(eye, [0.0, 0.2, -1.0], &z, 0.0));
    }

    #[test]
    fn a_new_zone_lies_on_the_desk_and_you_can_look_down_at_it() {
        // no headset: the viewer is at 1.4 m looking down -Z
        let z = new_zone(None, 0);
        let (eye, _) = layout::viewer(None);
        assert!(z.pos[1] < eye[1] - 0.3, "below the eyes");
        assert!(z.pitch < -0.5, "tilted back to face you: {}", z.pitch);
        // look at its centre
        let dir = [0, 1, 2].map(|i| z.pos[i] - eye[i]);
        assert!(looks_at(eye, dir, &z, 0.0));
        // straight ahead misses it
        assert!(!looks_at(eye, [0.0, 0.0, -1.0], &z, GAZE_MARGIN_M));
        // more zones go beside it, not on top of it
        let z2 = new_zone(None, 1);
        let z3 = new_zone(None, 2);
        assert!((z2.pos[0] - z.pos[0]).abs() > 0.3 && (z3.pos[0] - z.pos[0]).abs() > 0.3);
        assert!((z2.pos[0] - z3.pos[0]).abs() > 0.3);
    }

    #[test]
    fn corner_handles_draw_on_their_corners() {
        for k in 0..4 {
            let img = handle_image(k);
            assert_eq!(img.len(), (HANDLE_PX * HANDLE_PX * 4) as usize);
            let a = |x: u32, y: u32| img[((y * HANDLE_PX + x) * 4 + 3) as usize];
            // the curve passes the image's outer corner side, not the inner one
            let (sx, sy) = corner_sides(k);
            let inner = (
                if sx < 0.0 { HANDLE_PX - 4 } else { 3 },
                if sy > 0.0 { HANDLE_PX - 4 } else { 3 },
            );
            assert_eq!(
                a(inner.0, inner.1),
                0,
                "corner {k}: nothing at the zone's side"
            );
            assert!(
                img.chunks(4).filter(|p| p[3] > 200).count() > 500,
                "corner {k}: a curve"
            );
        }
        if let Ok(p) = std::env::var("HANDLES_PPM") {
            // the four corners round a zone-coloured square, as they sit
            let n = HANDLE_PX;
            let mut out = format!("P6\n{} {}\n255\n", n * 2, n * 2).into_bytes();
            let imgs: Vec<Vec<u8>> = (0..4).map(handle_image).collect();
            for y in 0..n * 2 {
                for x in 0..n * 2 {
                    // image row 0 is the top: top corners are 2 and 3
                    let k = (x / n) as usize + if y < n { 2 } else { 0 };
                    let o = (((y % n) * n + x % n) * 4) as usize;
                    let px = &imgs[k][o..o + 4];
                    let a = px[3] as u32;
                    out.extend(
                        [0, 1, 2].map(|c| ((px[c] as u32 * a + 90 * (255 - a)) / 255) as u8),
                    );
                }
            }
            std::fs::write(p, out).unwrap();
        }
    }

    #[test]
    fn pulling_an_edge_keeps_the_others_and_the_limits() {
        let r = [-0.3, 0.3, -0.1, 0.1];
        let right = pull(r, [false, true, false, false], 0.1, 0.5);
        assert_eq!(right, [-0.3, 0.4, -0.1, 0.1]);
        // pushed past the left edge: stops at the minimum width
        let squashed = pull(r, [false, true, false, false], -1.0, 0.0);
        assert!((squashed[1] - squashed[0] - ZONE_MIN_W).abs() < 1e-6);
        let tall = pull(r, [false, false, false, true], 0.0, 5.0);
        assert!((tall[3] - tall[2] - ZONE_MAX_H).abs() < 1e-6);
    }

    #[test]
    fn images_draw() {
        let (img, h) = frame_image(2.6);
        assert_eq!(img.len(), (FRAME_PX * h * 2 * 4) as usize);
        // both versions: the middle is see-through, the edge isn't; the thin one's line is
        // thinner
        let a = |x: u32, y: u32| img[((y * FRAME_PX + x) * 4 + 3) as usize];
        for top in [0, h] {
            assert_eq!(a(FRAME_PX / 2, top + h / 2), 0);
            assert!(a(FRAME_PX / 2, top + 3) > 100);
        }
        assert_eq!(a(FRAME_PX / 2, 9), 0, "thin: nothing 9 px in");
        assert!(a(FRAME_PX / 2, h + 9) > 100, "solid: a thick band");
        let bar = bar_image(false);
        assert_eq!(bar.len(), (BAR_PX.0 * BAR_PX.1 * 4) as usize);
        if let Ok(p) = std::env::var("PEEK_PPM") {
            let h = h * 2;
            let mut out = format!("P6\n{} {}\n255\n", FRAME_PX, h + BAR_PX.1).into_bytes();
            for y in 0..h + BAR_PX.1 {
                for x in 0..FRAME_PX {
                    let px = if y < h {
                        let o = ((y * FRAME_PX + x) * 4) as usize;
                        [img[o], img[o + 1], img[o + 2], img[o + 3]]
                    } else if x < BAR_PX.0 {
                        let o = (((y - h) * BAR_PX.0 + x) * 4) as usize;
                        [bar[o], bar[o + 1], bar[o + 2], bar[o + 3]]
                    } else {
                        [0, 0, 0, 0]
                    };
                    let a = px[3] as u32;
                    out.extend(
                        [0, 1, 2].map(|k| ((px[k] as u32 * a + 120 * (255 - a)) / 255) as u8),
                    );
                }
            }
            std::fs::write(p, out).unwrap();
        }
    }
}
