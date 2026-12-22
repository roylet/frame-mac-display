//! `frame-display connect [MAC]`: show the Mac's displays as screens in the room.
//!
//! - Finds the Mac by Bonjour (or takes an address), and reconnects by itself.
//! - One SteamVR overlay per display, each with its own hardware decoder, placed where you
//!   left it last time (or in an arc in front of you).
//! - A grab bar under each screen: drag it with the laser to move the screen; scroll on it to
//!   resize (up/down) or curve (left/right) the screen.
//! - Pointing at a screen moves the Mac's cursor there; the trigger clicks; the thumbstick
//!   scrolls.
//!
//! Lost video frames are dropped, never waited for: the screen resyncs on the next keyframe,
//! which it asks the Mac for (the same approach as Valve's own streaming client).

use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use proto::{ClientMsg, DisplayInfo, HostMsg, MouseButton};
use tracing::{info, warn};

use crate::menu::{Conn, Hit, Menu, MenuEvent, SessionRow, Star, Typing, View};

use crate::codec::{self, Codec, Decoder};
use crate::gpu::{Converter, Gpu, Nv12Layout};
use crate::layout::{self, Layouts, Placement};
use crate::openvr::{OverlayHandle, Vr, sys};
use crate::peek::{self, RoomView, Zone, ZoneAction};
use crate::space;

const BAR_PX: (u32, u32) = (1176, 72);
const BAR_W_M: f32 = 0.575;
/// Bar layout (pixels across): [ − ][ + ]  ═══ grip ═══  [ turn ][ bars ][ reset ][ move all ][ tuck away ][ rotate ][ add ][ × ]
const ZONE_MINUS: (f32, f32) = (0.0, 84.0);
const ZONE_PLUS: (f32, f32) = (92.0, 176.0);
const ZONE_GRIP: (f32, f32) = (188.0, 428.0);
const ZONE_TURN: (f32, f32) = (440.0, 524.0);
const ZONE_STICK: (f32, f32) = (532.0, 616.0);
const ZONE_RESET: (f32, f32) = (624.0, 708.0);
const ZONE_ALL: (f32, f32) = (716.0, 800.0);
const ZONE_STASH: (f32, f32) = (808.0, 892.0);
const ZONE_ROTATE: (f32, f32) = (900.0, 984.0);
const ZONE_ADD: (f32, f32) = (992.0, 1076.0);
const ZONE_REMOVE: (f32, f32) = (1084.0, 1168.0);
/// Size readout: shown this long after the last resize.
const SIZE_SHOWN_FOR: Duration = Duration::from_millis(1500);
const SIZE_CELL_W_M: f32 = 0.05;
/// Restore icon left behind when all screens are tucked away.
const STASH_W_M: f32 = 0.09;
/// How long a control bar takes to fade in or out.
const BAR_FADE: Duration = Duration::from_millis(250);
/// The bar turns solid while you point at it, and fades back this long after.
const BAR_LINGER: Duration = Duration::from_millis(1200);
/// How visible a faded bar stays: almost nothing (it still catches the laser).
const BAR_FADED: f32 = 0.03;
/// Thumbstick on a screen: radians around you, and metres up, per unit of stick per event.
const STICK_TURN: f32 = 0.008;
const STICK_LIFT: f32 = 0.006;
/// Turning Full immersion's view with the thumbstick: turns per unit of stick per event.
const STICK_VIEW_TURN: f32 = 0.0025;
/// Move-all held, thumbstick: metres per unit of stick per event (fine re-align).
const GROUP_NUDGE_M: f32 = 0.0015;
/// Tap × twice within this time to remove a display.
const REMOVE_CONFIRM: Duration = Duration::from_secs(2);
/// How long the menu says what starring a session did.
const NOTE_FOR: Duration = Duration::from_secs(12);

enum NetEvent {
    Connected(String),
    Displays(Vec<DisplayInfo>),
    Frame(proto::Frame),
    Disconnected(String),
    /// Computers found on the network (name, address), sorted by name.
    Hosts(Vec<(String, SocketAddr)>),
    /// Connecting failed; trying again (the reason).
    Failed(String),
    /// The Mac's settings (for the menu's settings page).
    HostSettings(proto::HostSettings),
    /// The Mac's light/dark appearance.
    Appearance(bool),
    /// A session picked in the Mac's menu (None: a new one).
    SelectSession(Option<u32>),
    /// The Mac's own screens are dark (its display is in the headset).
    HeadsetOnly(bool),
}

/// From the menu to the network thread.
enum NetCmd {
    /// Connect (or switch) to this computer, and keep reconnecting to it.
    Connect(SocketAddr, String),
    /// Close the connection and wait for the next Connect.
    Disconnect,
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

pub fn run(args: &[String]) -> Result<()> {
    let target = args.first().filter(|a| !a.starts_with("--")).cloned();
    let width_m: f32 = opt(args, "--width-m")
        .map(str::parse)
        .transpose()?
        .unwrap_or(0.95);
    let dist: f32 = opt(args, "--dist")
        .map(str::parse)
        .transpose()?
        .unwrap_or(1.1);
    let seconds: Option<f64> = opt(args, "--seconds").map(str::parse).transpose()?;
    let snapshot = opt(args, "--snapshot").map(str::to_owned);
    // An address on the command line connects straight away (tests); otherwise the menu does.
    let direct = target.map(|t| resolve(&t)).transpose()?;

    let (ev_tx, ev_rx) = mpsc::sync_channel::<NetEvent>(8);
    let (ctl_tx, ctl_rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<NetCmd>();
    let browse_tx = ev_tx.clone();
    std::thread::Builder::new()
        .name("browse".into())
        .spawn(move || browse(browse_tx))?;
    let net_thread = std::thread::Builder::new()
        .name("net".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(network_loop(ev_tx, ctl_rx, cmd_rx));
        })?;
    let r = show(
        ev_rx, ctl_tx, cmd_tx, direct, width_m, dist, seconds, snapshot,
    );
    let _ = net_thread.join();
    r
}

// ---------------------------------------------------------------------------------------------
// Network

/// An address given on the command line ("host" or "host:port").
fn resolve(t: &str) -> Result<SocketAddr> {
    let with_port = if t.contains(':') {
        t.to_string()
    } else {
        format!("{t}:{}", proto::DEFAULT_PORT)
    };
    with_port
        .to_socket_addrs()?
        .next()
        .context("could not resolve host")
}

/// Keep the menu's list of computers up to date (Bonjour), for as long as the app runs.
fn browse(events: SyncSender<NetEvent>) {
    let Ok(mdns) = mdns_sd::ServiceDaemon::new() else {
        warn!("network discovery unavailable");
        return;
    };
    let Ok(rx) = mdns.browse(proto::SERVICE_TYPE) else {
        return;
    };
    let mut hosts: std::collections::BTreeMap<String, SocketAddr> = Default::default();
    let short = |full: &str| full.split('.').next().unwrap_or("").replace("\\032", " ");
    while let Ok(ev) = rx.recv() {
        let changed = match ev {
            mdns_sd::ServiceEvent::ServiceResolved(info) => {
                let name = short(info.get_fullname());
                match info.get_addresses_v4().into_iter().next() {
                    Some(ip) => {
                        let addr = SocketAddr::from((*ip, info.get_port()));
                        hosts.insert(name, addr) != Some(addr)
                    }
                    None => false,
                }
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, full) => hosts.remove(&short(&full)).is_some(),
            _ => false,
        };
        if changed {
            info!(
                "computers on the network: {:?}",
                hosts.keys().collect::<Vec<_>>()
            );
            if events
                .send(NetEvent::Hosts(
                    hosts.iter().map(|(n, a)| (n.clone(), *a)).collect(),
                ))
                .is_err()
            {
                break;
            }
        }
    }
    let _ = mdns.shutdown();
}

/// Connect when the menu says so, and keep that connection up (reconnecting after a drop or a
/// session restart on the Mac) until it says otherwise.
async fn network_loop(
    events: SyncSender<NetEvent>,
    mut ctl: tokio::sync::mpsc::UnboundedReceiver<ClientMsg>,
    mut cmds: tokio::sync::mpsc::UnboundedReceiver<NetCmd>,
) {
    let mut target: Option<(SocketAddr, String)> = None;
    let mut backoff = Duration::from_millis(500);
    loop {
        let Some((addr, name)) = target.clone() else {
            // idle: wait for Connect (messages for a Mac that isn't there are dropped)
            tokio::select! {
                c = cmds.recv() => match c {
                    Some(NetCmd::Connect(a, n)) => { target = Some((a, n)); backoff = Duration::from_millis(500); }
                    Some(NetCmd::Disconnect) => {}
                    None => return,
                },
                m = ctl.recv() => if m.is_none() { return },
            }
            continue;
        };
        let r = tokio::select! {
            r = session(addr, &events, &mut ctl) => Some(r),
            c = cmds.recv() => {
                match c {
                    Some(NetCmd::Connect(a, n)) => target = Some((a, n)),
                    Some(NetCmd::Disconnect) => target = None,
                    None => return,
                }
                backoff = Duration::from_millis(300);
                None
            }
        };
        match r {
            Some(Ok(Stop::Quit)) => return,
            Some(Ok(Stop::Reconnect)) | None => backoff = Duration::from_millis(300),
            Some(Err(e)) => {
                warn!("{name}: {e:#}");
                if events.send(NetEvent::Failed(short_reason(&e))).is_err() {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
        if events
            .send(NetEvent::Disconnected(
                if target.is_some() {
                    "reconnecting"
                } else {
                    "disconnected"
                }
                .into(),
            ))
            .is_err()
        {
            return;
        }
        if target.is_none() {
            continue;
        }
        // Wait before trying again, unless the menu says something meanwhile.
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            c = cmds.recv() => match c {
                Some(NetCmd::Connect(a, n)) => target = Some((a, n)),
                Some(NetCmd::Disconnect) => target = None,
                None => return,
            },
        }
    }
}

/// The headset's own light/dark preference (the desktop portal's color-scheme), polled in the
/// background: 0 no preference, 1 dark, 2 light.
fn headset_appearance() -> std::sync::Arc<std::sync::atomic::AtomicU8> {
    let pref = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let p = pref.clone();
    let _ = std::thread::Builder::new()
        .name("appearance".into())
        .spawn(move || {
            while std::sync::Arc::strong_count(&p) > 1 {
                let v = std::process::Command::new("busctl")
                    .args([
                        "--user",
                        "call",
                        "org.freedesktop.portal.Desktop",
                        "/org/freedesktop/portal/desktop",
                        "org.freedesktop.portal.Settings",
                        "ReadOne",
                        "ss",
                        "org.freedesktop.appearance",
                        "color-scheme",
                    ])
                    .output()
                    .ok()
                    .and_then(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .split_whitespace()
                            .last()?
                            .parse::<u8>()
                            .ok()
                    })
                    .unwrap_or(0);
                p.store(v, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(Duration::from_secs(30));
            }
        });
    pref
}

fn headset_pref(p: &std::sync::atomic::AtomicU8) -> Option<bool> {
    match p.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Night by the local clock (7 pm to 7 am): dark when nothing else says.
fn night() -> bool {
    // SAFETY: plain libc time calls into a zeroed, owned struct.
    let hour = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour
    };
    !(7..19).contains(&hour)
}

/// Set by SIGUSR1 (the dashboard entry while the app runs): bring the menu in front of you.
static MENU_TO_ME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Asked to stop (SIGTERM from systemd, or Ctrl-C): leave the main loop and clean up (Room
/// View back off if a peek turned it on, layout saved, overlays removed).
static QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_quit(_: libc::c_int) {
    QUIT.store(true, std::sync::atomic::Ordering::Relaxed);
}

extern "C" fn on_usr1(_: libc::c_int) {
    MENU_TO_ME.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The headset's battery (percent, charging), from its fuel gauge.
fn battery() -> Option<(u8, bool)> {
    let dir = std::fs::read_dir("/sys/class/power_supply").ok()?;
    let bat = dir.flatten().map(|e| e.path()).find(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("max1720x_bat"))
    })?;
    let pct = std::fs::read_to_string(bat.join("capacity"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let status = std::fs::read_to_string(bat.join("status")).unwrap_or_default();
    Some((pct, matches!(status.trim(), "Charging" | "Full")))
}

/// Whether the app starts with SteamVR (its user service is enabled). None if unknown.
fn autostart_enabled() -> Option<bool> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "is-enabled", "frame-display.service"])
        .output()
        .ok()?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "enabled" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

fn set_autostart(on: bool) {
    let verb = if on { "enable" } else { "disable" };
    match std::process::Command::new("systemctl")
        .args(["--user", verb, "frame-display.service"])
        .status()
    {
        Ok(st) if st.success() => info!("start with SteamVR: {}", if on { "on" } else { "off" }),
        r => warn!("systemctl --user {verb} frame-display: {r:?}"),
    }
}

/// When a session was last used, for the menu ("today", "yesterday", "3 days ago").
fn when(now: u64, then: u64) -> String {
    if then == 0 {
        return "new".into();
    }
    match now.saturating_sub(then) / 86_400 {
        0 => "today".into(),
        1 => "yesterday".into(),
        d => format!("{d} days ago"),
    }
}

/// A failure, in a few words for the menu.
fn short_reason(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    if s.contains("timed out") || s.contains("TimedOut") {
        "no answer (is Frame Display open on it?)".into()
    } else if s.contains("protocol") {
        "update both apps to the same release".into()
    } else {
        s.chars().take(60).collect()
    }
}

enum Stop {
    Quit,
    Reconnect,
}

async fn session(
    addr: SocketAddr,
    events: &SyncSender<NetEvent>,
    ctl: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMsg>,
) -> Result<Stop> {
    info!("connecting to {addr}");
    let conn = net::connect(addr).await?;
    let (mut tx, mut rx) = conn.open_bi().await?;
    let device_name = std::fs::read_to_string("/etc/hostname")
        .unwrap_or_else(|_| "Steam Frame".into())
        .trim()
        .to_string();
    net::send_msg(
        &mut tx,
        &ClientMsg::Hello {
            version: proto::PROTOCOL_VERSION,
            device_name,
            decoders: vec![proto::Codec::Hevc],
        },
    )
    .await?;
    let mut reasm: HashMap<u32, proto::Reassembler> = HashMap::new();
    loop {
        tokio::select! {
            msg = net::recv_msg::<HostMsg>(&mut rx) => match msg {
                Ok(HostMsg::Welcome { host_name, version }) => {
                    if version != proto::PROTOCOL_VERSION {
                        bail!("{host_name} runs protocol {version}, this headset app {}: update both to the same release", proto::PROTOCOL_VERSION);
                    }
                    info!("connected to {host_name}");
                    if events.send(NetEvent::Connected(host_name)).is_err() { return Ok(Stop::Quit) }
                }
                Ok(HostMsg::Displays(d)) => {
                    reasm.clear();
                    if events.send(NetEvent::Displays(d)).is_err() { return Ok(Stop::Quit) }
                }
                Ok(HostMsg::Error(e)) => bail!("Mac: {e}"),
                Ok(HostMsg::SelectSession { index }) => {
                    if events.send(NetEvent::SelectSession(index)).is_err() {
                        return Ok(Stop::Quit);
                    }
                }
                Ok(HostMsg::HeadsetOnly(on)) => {
                    if events.send(NetEvent::HeadsetOnly(on)).is_err() {
                        return Ok(Stop::Quit);
                    }
                }
                Ok(HostMsg::Appearance { dark }) => {
                    if events.send(NetEvent::Appearance(dark)).is_err() {
                        return Ok(Stop::Quit);
                    }
                }
                Ok(HostMsg::Settings(h)) => {
                    if events.send(NetEvent::HostSettings(h)).is_err() { return Ok(Stop::Quit) }
                }
                Ok(_) => {}
                Err(e) => {
                    if let Some(quinn::ConnectionError::ApplicationClosed(c)) = conn.close_reason() {
                        info!("Mac closed the session ({}): reconnecting", String::from_utf8_lossy(&c.reason));
                        return Ok(Stop::Reconnect);
                    }
                    return Err(e);
                }
            },
            d = conn.read_datagram() => {
                let d = d?;
                let Ok((hdr, payload)) = proto::decode_video(&d) else { continue };
                if let Some(frame) = reasm.entry(hdr.display).or_default().push(hdr, payload) {
                    match events.try_send(NetEvent::Frame(frame)) {
                        Ok(()) | Err(TrySendError::Full(_)) => {} // behind: drop, resync on a keyframe
                        Err(TrySendError::Disconnected(_)) => return Ok(Stop::Quit),
                    }
                }
            },
            m = ctl.recv() => match m {
                Some(m) => net::send_msg(&mut tx, &m).await?,
                None => {
                    conn.close(0u32.into(), b"bye");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    return Ok(Stop::Quit);
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Screens

struct Drag {
    device: u32,
    /// The screen's rotation in the controller's frame: turning your wrist turns the screen.
    rot: layout::Mat3,
    /// Screen centre in the controller's frame.
    offset: [f32; 3],
    /// Turn button: the screen pivots on its centre and doesn't move.
    turn_only: bool,
}

struct Screen {
    info: DisplayInfo,
    key: String,
    overlay: OverlayHandle,
    bar: OverlayHandle,
    decoder: Decoder,
    conv: Converter,
    place: Placement,
    need_key: bool,
    last_frame: Option<u32>,
    last_push: Option<Instant>,
    last_output: Instant,
    last_key_req: Instant,
    drag: Option<Drag>,
    pointer: (f32, f32),
    /// × was tapped once: a second tap before this time removes the display.
    remove_armed: Option<Instant>,
    last_bar_upload: Instant,
    /// The controller holding this screen's move-all button.
    group_device: Option<u32>,
    /// The thumbstick while move-all is held (x, y), for the main loop's fine re-align.
    group_stick: [f32; 2],
    /// Number badge, shown while arranging.
    badge: OverlayHandle,
    badge_shown: bool,
    /// When the laser was last on this screen's bar (it fades a while after).
    last_hover: Instant,
    bar_shown: bool,
    /// Bar fade: current alpha, and whether the bars always stay (shown in the bar image).
    bar_alpha: f32,
    pinned: bool,
    /// The thumbstick-move button is held: the thumbstick moves this screen.
    stick_hold: bool,
    /// Moved with the thumbstick since the main loop last looked (turns a preset off).
    nudged: bool,
    /// Tooltip: which label the laser's button wants, which one is up, and its overlay
    /// (made on the first hover; one image of every label, switched by texture bounds).
    tip_want: Option<usize>,
    tip_shown: Option<usize>,
    tip: Option<OverlayHandle>,
    /// The thumbstick hint, centred under the button's tooltip (same sheet).
    hint: Option<OverlayHandle>,
    /// Size readout (diagonal in inches): four cells of the digit sheet, shown while resizing.
    /// Created on the first resize, so connecting doesn't upload them for every screen.
    size_cells: Option<[OverlayHandle; 4]>,
    last_resize: Option<Instant>,
    /// Thumbstick resizing builds up here until it makes a whole inch.
    scroll_in: f32,
    size_digits: Option<[u32; 4]>,
    /// The controller holding this screen's tuck-away button.
    stash_device: Option<u32>,
}

/// The bar under each screen, in the app's neobrutalist style (palette shared with the icon):
/// chunky soft-coloured chips with thick black outlines and hard shadows.
///   [ − ][ + ]  ═══ grip ═══  [ turn ][ bars ][ reset ][ move all ][ tuck away ][ rotate ][ add ][ × ]
/// `removable`: draw rotate and ×, only for virtual displays. `armed`: × shows a check (tap to confirm).
/// The tooltip for the bar button under `x` (bar pixels), if any.
fn tip_for(x: f32, removable: bool) -> Option<usize> {
    use crate::art::tip;
    let within = |(x0, x1): (f32, f32)| x >= x0 && x <= x1;
    Some(if within(ZONE_MINUS) {
        tip::SMALLER
    } else if within(ZONE_PLUS) {
        tip::BIGGER
    } else if within(ZONE_GRIP) {
        tip::MOVE
    } else if within(ZONE_TURN) {
        tip::TURN
    } else if within(ZONE_STICK) {
        tip::STICK
    } else if within(ZONE_RESET) {
        tip::RESET
    } else if within(ZONE_ALL) {
        tip::MOVE_ALL
    } else if within(ZONE_STASH) {
        tip::TUCK
    } else if removable && within(ZONE_ROTATE) {
        tip::ROTATE
    } else if within(ZONE_ADD) {
        tip::ADD
    } else if removable && within(ZONE_REMOVE) {
        tip::REMOVE
    } else {
        return None;
    })
}

/// Middle of the button a tooltip belongs to, in bar pixels.
fn tip_zone_mid(k: usize) -> f32 {
    use crate::art::tip;
    let z = match k {
        tip::SMALLER => ZONE_MINUS,
        tip::BIGGER => ZONE_PLUS,
        tip::MOVE => ZONE_GRIP,
        tip::TURN => ZONE_TURN,
        tip::RESET => ZONE_RESET,
        tip::STICK => ZONE_STICK,
        tip::MOVE_ALL => ZONE_ALL,
        tip::TUCK => ZONE_STASH,
        tip::ROTATE => ZONE_ROTATE,
        tip::ADD => ZONE_ADD,
        _ => ZONE_REMOVE,
    };
    (z.0 + z.1) / 2.0
}

fn bar_image(removable: bool, armed: bool) -> Vec<u8> {
    const INK: [f32; 3] = crate::art::INK;
    const WHITE: [f32; 3] = [255.0, 255.0, 255.0];
    const LAVENDER: [f32; 3] = [201.0, 184.0, 255.0];
    const SKY: [f32; 3] = [159.0, 216.0, 255.0];
    const MINT: [f32; 3] = [158.0, 230.0, 196.0];
    const PINK: [f32; 3] = [255.0, 179.0, 209.0];
    const CORAL: [f32; 3] = [255.0, 128.0, 128.0];
    const PEACH: [f32; 3] = [255.0, 214.0, 170.0];
    let shadow = 6.0;
    let border = 4.5;
    let (top, bottom) = (2.0, BAR_PX.1 as f32 - shadow - 2.0);
    let mut chips = vec![
        (ZONE_MINUS, WHITE, 14.0),
        (ZONE_PLUS, WHITE, 14.0),
        (ZONE_GRIP, LAVENDER, 32.0),
        (ZONE_TURN, [170.0, 232.0, 226.0], 14.0),
        (ZONE_RESET, [238.0, 204.0, 250.0], 14.0),
        (ZONE_STICK, [196.0, 226.0, 178.0], 14.0),
        (ZONE_ALL, SKY, 14.0),
        (ZONE_STASH, LAVENDER, 14.0),
        (ZONE_ADD, MINT, 14.0),
    ];
    if removable {
        chips.push((ZONE_ROTATE, PEACH, 14.0));
        chips.push((ZONE_REMOVE, if armed { CORAL } else { PINK }, 14.0));
    }
    let rrect = |px: f32, py: f32, (x0, x1): (f32, f32), r: f32| {
        let (cx, cy, hx, hy) = (
            (x0 + x1) / 2.0,
            (top + bottom) / 2.0,
            (x1 - x0) / 2.0,
            (bottom - top) / 2.0,
        );
        let (qx, qy) = ((px - cx).abs() - (hx - r), (py - cy).abs() - (hy - r));
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
    };
    let cov = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    let cy = (top + bottom) / 2.0;
    let mid = |(x0, x1): (f32, f32)| (x0 + x1) / 2.0;
    // Glyphs as thick line segments: (x0, y0, x1, y1, half thickness).
    let mut segs: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
    let mut line = |x0: f32, y0: f32, x1: f32, y1: f32, r: f32| segs.push((x0, y0, x1, y1, r));
    let (m, pl) = (mid(ZONE_MINUS), mid(ZONE_PLUS));
    line(m - 13.0, cy, m + 13.0, cy, 4.0);
    line(pl - 13.0, cy, pl + 13.0, cy, 4.0);
    line(pl, cy - 13.0, pl, cy + 13.0, 4.0);
    for i in 0..3 {
        let x = mid(ZONE_GRIP) + (i as f32 - 1.0) * 16.0;
        line(x, cy - 10.0, x, cy + 10.0, 3.0);
    }
    // turn in place: a little screen with a curved two-way arrow swinging round it
    let (tx, rx, ry, ay) = (mid(ZONE_TURN), 25.0, 9.0, cy + 5.0);
    line(tx - 7.0, cy - 17.0, tx + 7.0, cy - 17.0, 2.5);
    line(tx + 7.0, cy - 17.0, tx + 7.0, cy - 3.0, 2.5);
    line(tx + 7.0, cy - 3.0, tx - 7.0, cy - 3.0, 2.5);
    line(tx - 7.0, cy - 3.0, tx - 7.0, cy - 17.0, 2.5);
    let pt = |a: f32| (tx + rx * a.cos(), ay + ry * a.sin());
    let (a0, a1) = (-0.35f32, std::f32::consts::PI + 0.35);
    for k in 0..16 {
        let (p, q) = (
            pt(a0 + (a1 - a0) * k as f32 / 16.0),
            pt(a0 + (a1 - a0) * (k + 1) as f32 / 16.0),
        );
        line(p.0, p.1, q.0, q.1, 2.5);
    }
    for (a, dir) in [(a0, -1.0f32), (a1, 1.0)] {
        // arrowhead along the curve's direction of travel at each end
        let (p, q) = (pt(a), pt(a + dir * 0.3));
        let (dx, dy) = (p.0 - q.0, p.1 - q.1);
        let n = dx.hypot(dy).max(1e-3);
        let (ux, uy) = (dx / n * 9.0, dy / n * 9.0);
        line(p.0, p.1, p.0 - ux - uy * 0.8, p.1 - uy + ux * 0.8, 2.5);
        line(p.0, p.1, p.0 - ux + uy * 0.8, p.1 - uy - ux * 0.8, 2.5);
    }
    // reset to the preset: a tidy 2×2 grid of screens
    let kx = mid(ZONE_RESET);
    for (ox, oy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let (x0, x1) = (kx + ox * 12.0 - 9.0, kx + ox * 12.0 + 9.0);
        let (y0, y1) = (cy + oy * 9.5 - 6.5, cy + oy * 9.5 + 6.5);
        line(x0, y0, x1, y0, 2.5);
        line(x1, y0, x1, y1, 2.5);
        line(x1, y1, x0, y1, 2.5);
        line(x0, y1, x0, y0, 2.5);
    }
    // move all: four-way arrows
    // thumbstick move: the stick's round top, with a little arrow on each side
    {
        let (sx, r) = (mid(ZONE_STICK), 8.0);
        let ring: Vec<(f32, f32)> = (0..=16)
            .map(|k| {
                let a = k as f32 / 16.0 * std::f32::consts::TAU;
                (sx + r * a.cos(), cy + r * a.sin())
            })
            .collect();
        for w in ring.windows(2) {
            line(w[0].0, w[0].1, w[1].0, w[1].1, 2.5);
        }
        let (d, h) = (20.0, 5.0);
        for (ux, uy) in [(1.0f32, 0.0f32), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
            let (tx, ty) = (sx + ux * (d + 3.0), cy + uy * (d + 3.0));
            let (bx, by) = (
                sx + ux * d - uy * h - ux * 2.0,
                cy + uy * d - ux * h - uy * 2.0,
            );
            let (cx2, cy2) = (
                sx + ux * d + uy * h - ux * 2.0,
                cy + uy * d + ux * h - uy * 2.0,
            );
            line(bx, by, tx, ty, 2.5);
            line(cx2, cy2, tx, ty, 2.5);
        }
    }
    let (gx, gy, arm) = (mid(ZONE_ALL), cy, 19.0);
    line(gx - arm, gy, gx + arm, gy, 2.5);
    line(gx, gy - arm, gx, gy + arm, 2.5);
    for (dx, dy) in [(1.0f32, 0.0f32), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
        let (tx, ty) = (gx + dx * arm, gy + dy * arm);
        line(
            tx,
            ty,
            tx - dx * 7.0 - dy * 6.0,
            ty - dy * 7.0 - dx * 6.0,
            2.5,
        );
        line(
            tx,
            ty,
            tx - dx * 7.0 + dy * 6.0,
            ty - dy * 7.0 + dx * 6.0,
            2.5,
        );
    }
    // tuck away: three little screens dropping into a tray
    let sx = mid(ZONE_STASH);
    for (ox, oy) in [(-13.0f32, -14.0f32), (0.0, -18.0), (13.0, -14.0)] {
        let (x0, x1, y0, y1) = (sx + ox - 5.0, sx + ox + 5.0, cy + oy - 4.0, cy + oy + 4.0);
        line(x0, y0, x1, y0, 2.0);
        line(x1, y0, x1, y1, 2.0);
        line(x1, y1, x0, y1, 2.0);
        line(x0, y1, x0, y0, 2.0);
    }
    line(sx, cy - 6.0, sx, cy + 5.0, 2.5);
    line(sx, cy + 6.0, sx - 6.0, cy, 2.5);
    line(sx, cy + 6.0, sx + 6.0, cy, 2.5);
    line(sx - 20.0, cy + 6.0, sx - 20.0, cy + 15.0, 3.0);
    line(sx - 20.0, cy + 15.0, sx + 20.0, cy + 15.0, 3.0);
    line(sx + 20.0, cy + 15.0, sx + 20.0, cy + 6.0, 3.0);
    // add: a screen outline with a plus beside it
    let (ax, s) = (mid(ZONE_ADD) - 7.0, 3.0);
    for (x0, y0, x1, y1) in [
        (-14.0, -10.0, 14.0, -10.0),
        (14.0, -10.0, 14.0, 10.0),
        (14.0, 10.0, -14.0, 10.0),
        (-14.0, 10.0, -14.0, -10.0),
    ] {
        line(ax + x0, cy + y0, ax + x1, cy + y1, s);
    }
    let (px_, py_) = (mid(ZONE_ADD) + 18.0, cy + 10.0);
    line(px_ - 8.0, py_, px_ + 8.0, py_, 3.0);
    line(px_, py_ - 8.0, px_, py_ + 8.0, 3.0);
    if removable {
        // rotate: a clockwise arc (↻) with an arrowhead
        let (rx, rr) = (mid(ZONE_ROTATE), 12.0);
        let arc = |k: f32| {
            let a = (270.0 * k).to_radians(); // from the right, clockwise (y is down) to the top
            (rx + rr * a.cos(), cy + rr * a.sin())
        };
        for i in 0..12 {
            let (p0, p1) = (arc(i as f32 / 12.0), arc((i + 1) as f32 / 12.0));
            line(p0.0, p0.1, p1.0, p1.1, 3.5);
        }
        // arrowhead at the end of the arc, pointing along it (clockwise)
        let tip = arc(1.0);
        let a = 270f32.to_radians();
        let back = (a.sin(), -a.cos()); // opposite to the clockwise tangent (-sin a, cos a)
        for turn in [-0.6f32, 0.6] {
            let (sn, cs) = turn.sin_cos();
            let d = (back.0 * cs - back.1 * sn, back.0 * sn + back.1 * cs);
            line(tip.0, tip.1, tip.0 + d.0 * 11.0, tip.1 + d.1 * 11.0, 3.5);
        }
    }
    if removable {
        let x = mid(ZONE_REMOVE);
        if armed {
            line(x - 13.0, cy, x - 4.0, cy + 10.0, 4.0); // check: tap again to confirm
            line(x - 4.0, cy + 10.0, x + 14.0, cy - 11.0, 4.0);
        } else {
            line(x - 11.0, cy - 11.0, x + 11.0, cy + 11.0, 4.0);
            line(x - 11.0, cy + 11.0, x + 11.0, cy - 11.0, 4.0);
        }
    }
    let seg_d = |px: f32, py: f32, (x0, y0, x1, y1, r): (f32, f32, f32, f32, f32)| {
        let (dx, dy) = (x1 - x0, y1 - y0);
        let t = (((px - x0) * dx + (py - y0) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
        (px - x0 - dx * t).hypot(py - y0 - dy * t) - r
    };
    // glyphs take the ink of the chip under them (light on dark chips in dark mode)
    let seg_ink: Vec<[f32; 3]> = segs
        .iter()
        .map(|g| {
            let x = (g.0 + g.2) / 2.0;
            crate::art::ink_on(
                chips
                    .iter()
                    .rev()
                    .find(|c| x >= c.0.0 && x <= c.0.1)
                    .map(|c| c.1),
            )
        })
        .collect();
    let mut img = vec![0u8; (BAR_PX.0 * BAR_PX.1 * 4) as usize];
    for y in 0..BAR_PX.1 {
        for x in 0..BAR_PX.0 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            // back to front: shadows, then each chip (outline, fill), then glyphs
            let (mut c, mut a) = ([0.0f32; 3], 0.0f32);
            let mut over = |col: [f32; 3], k: f32| {
                let na = k + a * (1.0 - k);
                if na > 0.0 {
                    for i in 0..3 {
                        c[i] = (col[i] * k + c[i] * a * (1.0 - k)) / na;
                    }
                }
                a = na;
            };
            for &(z, _, r) in &chips {
                over(INK, cov(rrect(px - shadow, py - shadow, z, r)));
            }
            for &(z, fill, r) in &chips {
                let d = rrect(px, py, z, r);
                over(INK, cov(d));
                over(crate::art::themed(fill), cov(d + border));
            }
            for (&g, &ink) in segs.iter().zip(&seg_ink) {
                over(ink, cov(seg_d(px, py, g)));
            }
            let o = ((y * BAR_PX.0 + x) * 4) as usize;
            img[o..o + 4].copy_from_slice(&[c[0] as u8, c[1] as u8, c[2] as u8, (a * 255.0) as u8]);
        }
    }
    img
}

const BADGE_PX: u32 = 200;
const BADGE_W_M: f32 = 0.16;

/// The badge shown on each screen while you arrange them: a big number for a virtual display
/// ("Frame Display 2" → 2), a monitor for the Mac's own display. Same style as the bar.
fn badge_image(number: Option<u32>) -> Vec<u8> {
    const INK: [f32; 3] = crate::art::INK;
    const WHITE: [f32; 3] = [255.0, 255.0, 255.0];
    const LAVENDER: [f32; 3] = [201.0, 184.0, 255.0];
    let n = BADGE_PX as f32;
    let (shadow, border, r) = (12.0, 9.0, 30.0);
    let (x0, y0, x1, y1) = (4.0, 4.0, n - shadow - 4.0, n - shadow - 4.0);
    let rrect = |px: f32, py: f32| {
        let (cx, cy, hx, hy) = (
            (x0 + x1) / 2.0,
            (y0 + y1) / 2.0,
            (x1 - x0) / 2.0,
            (y1 - y0) / 2.0,
        );
        let (qx, qy) = ((px - cx).abs() - (hx - r), (py - cy).abs() - (hy - r));
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
    };
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let mut segs: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
    match number {
        Some(d) => {
            // a chunky seven-segment digit (two digits from 10 up)
            let digits: Vec<u32> = d
                .to_string()
                .chars()
                .filter_map(|c| c.to_digit(10))
                .collect();
            let (w, h, t) = (if digits.len() > 1 { 34.0 } else { 46.0 }, 96.0, 9.0);
            let pitch = w + 30.0;
            for (k, &dg) in digits.iter().enumerate() {
                let ox = cx + (k as f32 - (digits.len() as f32 - 1.0) / 2.0) * pitch;
                let (l, rr, top, mid, bot) =
                    (ox - w / 2.0, ox + w / 2.0, cy - h / 2.0, cy, cy + h / 2.0);
                let segs_on = [
                    "abcdef", "bc", "abged", "abgcd", "fgbc", "afgcd", "afgedc", "abc", "abcdefg",
                    "abcdfg",
                ][dg as usize];
                for c in segs_on.chars() {
                    let (a, b, e, f) = match c {
                        'a' => (l, top, rr, top),
                        'b' => (rr, top, rr, mid),
                        'c' => (rr, mid, rr, bot),
                        'd' => (l, bot, rr, bot),
                        'e' => (l, mid, l, bot),
                        'f' => (l, top, l, mid),
                        _ => (l, mid, rr, mid),
                    };
                    segs.push((a, b, e, f, t));
                }
            }
        }
        None => {
            // the Mac's own display: a monitor on a stand
            let (hw, hh, t) = (44.0, 30.0, 7.0);
            let (l, rr, top, bot) = (cx - hw, cx + hw, cy - hh - 10.0, cy + hh - 10.0);
            for (a, b, e, f) in [
                (l, top, rr, top),
                (rr, top, rr, bot),
                (rr, bot, l, bot),
                (l, bot, l, top),
            ] {
                segs.push((a, b, e, f, t));
            }
            segs.push((cx, bot, cx, bot + 22.0, t));
            segs.push((cx - 24.0, bot + 24.0, cx + 24.0, bot + 24.0, t));
        }
    }
    let seg_d = |px: f32, py: f32, (x0, y0, x1, y1, r): (f32, f32, f32, f32, f32)| {
        let (dx, dy) = (x1 - x0, y1 - y0);
        let t = (((px - x0) * dx + (py - y0) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
        (px - x0 - dx * t).hypot(py - y0 - dy * t) - r
    };
    let cov = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    let fill = if number.is_some() { WHITE } else { LAVENDER };
    let ink = crate::art::ink_on(Some(fill));
    let fill = crate::art::themed(fill);
    let mut img = vec![0u8; (BADGE_PX * BADGE_PX * 4) as usize];
    for y in 0..BADGE_PX {
        for x in 0..BADGE_PX {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let (mut c, mut a) = ([0.0f32; 3], 0.0f32);
            let mut over = |col: [f32; 3], k: f32| {
                let na = k + a * (1.0 - k);
                if na > 0.0 {
                    for i in 0..3 {
                        c[i] = (col[i] * k + c[i] * a * (1.0 - k)) / na;
                    }
                }
                a = na;
            };
            over(INK, cov(rrect(px - shadow, py - shadow)));
            let d = rrect(px, py);
            over(INK, cov(d));
            over(fill, cov(d + border));
            for &g in &segs {
                over(ink, cov(seg_d(px, py, g)));
            }
            let o = ((y * BADGE_PX + x) * 4) as usize;
            img[o..o + 4].copy_from_slice(&[c[0] as u8, c[1] as u8, c[2] as u8, (a * 255.0) as u8]);
        }
    }
    img
}

/// "Frame Display 3" → 3; the Mac's own display has no number.
fn display_number(info: &DisplayInfo) -> Option<u32> {
    if info.kind != proto::DisplayKind::Virtual {
        return None;
    }
    info.name.rsplit(' ').next().and_then(|n| n.parse().ok())
}

/// What the laser did to a screen this frame.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Action {
    None,
    /// Size or curve changed: save it.
    Changed,
    /// A drag ended: save.
    Dropped,
    /// Move-all button pressed: drag every screen together (see `group_device`).
    GroupGrab,
    /// Move-all button released.
    GroupRelease,
    /// The add button: ask the Mac for another display (placed beside this one).
    AddDisplay,
    /// × confirmed: ask the Mac to remove this display.
    RemoveDisplay,
    /// Rotate: portrait ↔ landscape.
    Rotate,
    /// Reset: every screen back where the preset puts it.
    Reset,
    /// Tuck-away button pressed / let go: every screen hides behind a restore icon that
    /// follows the controller and stays where it is dropped.
    StashPress,
    StashRelease,
}

impl Screen {
    fn new(
        vr: &Vr,
        gpu: &Gpu,
        info: DisplayInfo,
        key: String,
        mut place: Placement,
    ) -> Result<Self> {
        place.fit_aspect(info.width as f32 / info.height as f32);
        let decoder = Decoder::new(Codec::from_proto(info.codec), info.width, info.height)?;
        let conv = Converter::new(gpu, info.width, info.height)?;
        let overlay =
            vr.create_overlay(&format!("frame-mac-display.screen.{}", info.id), &info.name)?;
        vr.enable_mouse(overlay, info.width as f32, info.height as f32)?;
        let badge = vr.create_overlay(
            &format!("frame-mac-display.badge.{}", info.id),
            &format!("{} number", info.name),
        )?;
        vr.set_width(badge, BADGE_W_M)?;
        vr.set_raw_once(
            badge,
            &mut badge_image(display_number(&info)),
            BADGE_PX,
            BADGE_PX,
        )?;
        let bar = vr.create_overlay(
            &format!("frame-mac-display.bar.{}", info.id),
            &format!("{} handle", info.name),
        )?;
        vr.set_width(bar, BAR_W_M)?;
        vr.enable_mouse(bar, BAR_PX.0 as f32, BAR_PX.1 as f32)?;
        vr.set_raw_once(
            bar,
            &mut bar_image(info.kind == proto::DisplayKind::Virtual, false),
            BAR_PX.0,
            BAR_PX.1,
        )?;
        let s = Screen {
            info,
            key,
            overlay,
            bar,
            decoder,
            conv,
            place,
            need_key: true,
            last_frame: None,
            last_push: None,
            last_output: Instant::now(),
            last_key_req: Instant::now() - Duration::from_secs(1),
            drag: None,
            pointer: (0.5, 0.5),
            remove_armed: None,
            last_bar_upload: Instant::now(),
            group_device: None,
            group_stick: [0.0; 2],
            badge,
            badge_shown: false,
            last_hover: Instant::now(), // show the bar briefly when the screen appears
            bar_shown: true,
            bar_alpha: 1.0,
            pinned: false,
            stick_hold: false,
            nudged: false,
            tip_want: None,
            tip_shown: None,
            tip: None,
            hint: None,
            size_cells: None,
            last_resize: None,
            scroll_in: 0.0,
            size_digits: None,
            stash_device: None,
        };
        s.apply_placement(vr)?;
        vr.show(overlay)?;
        vr.show(bar)?;
        Ok(s)
    }

    fn height_m(&self) -> f32 {
        self.place.width_m * self.info.height as f32 / self.info.width as f32
    }

    fn apply_placement(&self, vr: &Vr) -> Result<()> {
        vr.set_width(self.overlay, self.place.width_m)?;
        vr.set_curvature(self.overlay, self.place.curvature)?;
        vr.set_transform(self.overlay, &self.place.transform())?;
        let bar_h = BAR_W_M * BAR_PX.1 as f32 / BAR_PX.0 as f32;
        vr.set_transform(self.badge, &self.place.badge_transform())?;
        vr.set_transform(self.bar, &self.place.bar_transform(self.height_m(), bar_h))
    }

    /// Bars are solid while pointed at or in use (or always, when pinned) and faded
    /// otherwise; hidden only while the screens are tucked away.
    fn update_bar(&mut self, vr: &Vr, busy: bool, hidden: bool, dt: f32) {
        // while tucked away, only a bar whose tuck-away button is still held stays (so its
        // button-up arrives)
        let shown = !hidden || self.stash_device.is_some();
        let solid = self.pinned
            || busy
            || self.drag.is_some()
            || self.group_device.is_some()
            || self.remove_armed.is_some()
            || self.stash_device.is_some()
            || self.last_hover.elapsed() < BAR_LINGER;
        let target = if solid { 1.0 } else { BAR_FADED };
        if shown != self.bar_shown {
            if shown {
                let _ = vr.show(self.bar);
            } else {
                vr.hide(self.bar);
            }
            self.bar_shown = shown;
        }
        if self.bar_alpha != target {
            let step = dt / BAR_FADE.as_secs_f32() * (1.0 - BAR_FADED);
            self.bar_alpha = if self.bar_alpha < target {
                (self.bar_alpha + step).min(target)
            } else {
                (self.bar_alpha - step).max(target)
            };
            vr.set_alpha(self.bar, self.bar_alpha);
        }
    }

    /// Show the pointed-at button's tooltip just under the bar.
    fn update_tip(&mut self, vr: &Vr, hidden: bool) {
        let want = if hidden || self.drag.is_some() || self.group_device.is_some() {
            None
        } else {
            self.tip_want
        };
        if want == self.tip_shown {
            return;
        }
        if want.is_some() && self.tip.is_none() {
            let made = (|| -> Result<(OverlayHandle, OverlayHandle)> {
                let mut sheet = crate::art::tooltip_sheet();
                let (tw, th) = crate::art::TIP_PX;
                let mut make = |key: &str, name: &str| -> Result<OverlayHandle> {
                    let h = vr.create_overlay(
                        &format!("frame-mac-display.{key}.{}", self.info.id),
                        &format!("{} {name}", self.info.name),
                    )?;
                    vr.set_width(h, tw as f32 * BAR_W_M / BAR_PX.0 as f32)?;
                    // uploaded once; each label is a row, picked with texture bounds
                    vr.set_raw_once(h, &mut sheet, tw, th * crate::art::TIPS as u32)?;
                    Ok(h)
                };
                let tip = make("tip", "tooltip")?;
                let hint = make("tiphint", "thumbstick hint")?;
                let n = crate::art::TIPS as f32;
                let k = crate::art::tip::HINT as f32;
                vr.set_texture_bounds(hint, 0.0, k / n, 1.0, (k + 1.0) / n);
                Ok((tip, hint))
            })();
            match made {
                Ok((h, hint)) => {
                    self.tip = Some(h);
                    self.hint = Some(hint);
                }
                Err(e) => {
                    warn!("tooltip: {e:#}");
                    self.tip_want = None;
                    return;
                }
            }
        }
        let Some(h) = self.tip else { return };
        match want {
            Some(k) => {
                let n = crate::art::TIPS as f32;
                vr.set_texture_bounds(h, 0.0, k as f32 / n, 1.0, (k + 1) as f32 / n);
                // centred under the button, just below the bar
                let x = (tip_zone_mid(k) / BAR_PX.0 as f32 - 0.5) * BAR_W_M;
                let bar_h = BAR_W_M * BAR_PX.1 as f32 / BAR_PX.0 as f32;
                let tip_h = crate::art::TIP_PX.1 as f32 * BAR_W_M / BAR_PX.0 as f32;
                let y = -(self.height_m() / 2.0 + 0.02 + bar_h + 0.008 + tip_h / 2.0);
                let _ = vr.set_transform(h, &self.place.pose([x, y, 0.015]));
                let _ = vr.show(h);
                if let Some(hint) = self.hint {
                    // the whole bar's thumbstick hint, centred under the tooltip
                    let _ = vr.set_transform(hint, &self.place.pose([0.0, y - tip_h, 0.015]));
                    let _ = vr.show(hint);
                }
            }
            None => {
                vr.hide(h);
                if let Some(hint) = self.hint {
                    vr.hide(hint);
                }
            }
        }
        self.tip_shown = want;
    }

    /// The size readout: the diagonal in inches, in the middle of the screen, while resizing.
    fn update_size(&mut self, vr: &Vr, hidden: bool) {
        let on = !hidden
            && self
                .last_resize
                .is_some_and(|t| t.elapsed() < SIZE_SHOWN_FOR);
        if on && self.size_cells.is_none() {
            match self.make_size_cells(vr) {
                Ok(c) => self.size_cells = Some(c),
                Err(e) => {
                    warn!("size readout: {e:#}");
                    self.last_resize = None;
                    return;
                }
            }
        }
        let Some(cells) = self.size_cells else { return };
        let digits = on.then(|| {
            let inches = self.place.diagonal_in().round() as u32;
            let (h, t, o) = (inches / 100 % 10, inches / 10 % 10, inches % 10);
            [
                if h == 0 { crate::art::CELL_BLANK } else { h },
                t,
                o,
                crate::art::CELL_INCH,
            ]
        });
        if digits == self.size_digits {
            if on {
                self.place_size(vr);
            }
            return;
        }
        match digits {
            Some(d) => {
                let n = crate::art::CELLS as f32;
                for (k, &cell) in cells.iter().enumerate() {
                    vr.set_texture_bounds(cell, d[k] as f32 / n, 0.0, (d[k] + 1) as f32 / n, 1.0);
                    let _ = vr.show(cell);
                }
                if d[0] == crate::art::CELL_BLANK {
                    vr.hide(cells[0]);
                }
            }
            None => {
                for &cell in &cells {
                    vr.hide(cell);
                }
            }
        }
        self.size_digits = digits;
        if on {
            self.place_size(vr);
        }
    }

    fn make_size_cells(&self, vr: &Vr) -> Result<[OverlayHandle; 4]> {
        let mut cells = [0; 4];
        let mut sheet = crate::art::digit_sheet();
        for (k, cell) in cells.iter_mut().enumerate() {
            *cell = vr.create_overlay(
                &format!("frame-mac-display.size{k}.{}", self.info.id),
                &format!("{} size", self.info.name),
            )?;
            vr.set_width(*cell, SIZE_CELL_W_M)?;
            // uploaded once; the readout switches cells with texture bounds
            vr.set_raw_once(
                *cell,
                &mut sheet,
                crate::art::CELL.0 * crate::art::CELLS,
                crate::art::CELL.1,
            )?;
        }
        Ok(cells)
    }

    fn place_size(&self, vr: &Vr) {
        let Some(cells) = self.size_cells else { return };
        for (k, &cell) in cells.iter().enumerate() {
            let x = (k as f32 - 1.5) * SIZE_CELL_W_M * 1.02;
            let _ = vr.set_transform(cell, &self.place.pose([x, 0.0, 0.035]));
        }
    }

    /// Tuck the screen away (or bring it back).
    fn set_hidden(&mut self, vr: &Vr, hidden: bool) {
        if hidden {
            vr.hide(self.overlay);
        } else {
            let _ = vr.show(self.overlay);
        }
    }

    /// Show or hide the number badge (only calls SteamVR when it changes).
    fn show_badge(&mut self, vr: &Vr, on: bool) {
        if on != self.badge_shown {
            if on {
                let _ = vr.show(self.badge);
            } else {
                vr.hide(self.badge);
            }
            self.badge_shown = on;
        }
    }

    fn request_key(&mut self, ctl: &tokio::sync::mpsc::UnboundedSender<ClientMsg>) {
        if self.last_key_req.elapsed() > Duration::from_millis(200) {
            let _ = ctl.send(ClientMsg::RequestKeyframe {
                display: self.info.id,
            });
            self.last_key_req = Instant::now();
        }
    }

    /// Decode one received frame and put it on the overlay. Returns the target shown, if any.
    fn on_frame(
        &mut self,
        vr: &Vr,
        gpu: &Gpu,
        f: proto::Frame,
        ctl: &tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    ) -> Result<Option<usize>> {
        if self
            .last_frame
            .is_some_and(|l| f.hdr.frame != l.wrapping_add(1))
        {
            self.need_key = true; // a frame went missing
        }
        self.last_frame = Some(f.hdr.frame);
        if self.need_key && !f.hdr.keyframe {
            self.request_key(ctl);
            return Ok(None);
        }
        self.need_key = false;
        self.decoder.push(&f.data, f.hdr.frame as u64)?;
        self.last_push = Some(Instant::now());
        let Some(out) = self.decoder.poll_frame(Duration::from_millis(30))? else {
            return Ok(None);
        };
        let (fmt, _) = self.decoder.capture_format().unwrap();
        let (stride, uv_off) = codec::nv12_layout(&fmt);
        let layout = Nv12Layout {
            coded_width: fmt.width,
            coded_height: fmt.height,
            stride: stride as u32,
            uv_offset: uv_off as u32,
        };
        let dec = &self.decoder;
        let ti = self
            .conv
            .convert(gpu, out.generation, out.index, &layout, || {
                dec.export_dmabuf(out.index)
            })?;
        let mut tex = self.conv.texture_data(gpu, ti);
        vr.set_texture_vulkan(self.overlay, &mut tex)?;
        self.decoder.release(&out)?;
        self.last_output = Instant::now();
        Ok(Some(ti))
    }

    /// A stuck decoder (input but no output) resyncs on a fresh keyframe.
    fn check_stuck(&mut self, ctl: &tokio::sync::mpsc::UnboundedSender<ClientMsg>) {
        if let Some(p) = self.last_push
            && p > self.last_output
            && self.last_output.elapsed() > Duration::from_millis(300)
        {
            warn!(
                "{}: decoder made no progress for 300 ms; asking for a keyframe",
                self.info.name
            );
            self.need_key = true;
            self.last_push = None;
            self.request_key(ctl);
        }
    }

    /// Laser input on the screen (forwarded to the Mac) and its bar (move, resize, arrange).
    fn handle_input(
        &mut self,
        vr: &Vr,
        ctl: &tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    ) -> Action {
        let mut action = Action::None;
        let (w, h) = (self.info.width as f32, self.info.height as f32);
        let id = self.info.id;
        while let Some(ev) = vr.poll_overlay_event(self.overlay) {
            let t = ev.eventType;
            if t == sys::EVREventType_EVREventType_VREvent_MouseMove {
                let m = unsafe { ev.data.mouse };
                self.pointer = ((m.x / w).clamp(0.0, 1.0), (1.0 - m.y / h).clamp(0.0, 1.0));
                let _ = ctl.send(ClientMsg::PointerMove {
                    display: id,
                    x: self.pointer.0,
                    y: self.pointer.1,
                });
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown
                || t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
            {
                let m = unsafe { ev.data.mouse };
                let button = match m.button {
                    sys::EVRMouseButton_EVRMouseButton_VRMouseButton_Right => MouseButton::Right,
                    sys::EVRMouseButton_EVRMouseButton_VRMouseButton_Middle => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                self.pointer = ((m.x / w).clamp(0.0, 1.0), (1.0 - m.y / h).clamp(0.0, 1.0));
                let _ = ctl.send(ClientMsg::PointerMove {
                    display: id,
                    x: self.pointer.0,
                    y: self.pointer.1,
                });
                let down = t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown;
                let _ = ctl.send(ClientMsg::PointerButton {
                    display: id,
                    button,
                    down,
                });
            } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth && self.stick_hold {
                let s = unsafe { ev.data.scroll };
                self.stick_move(vr, s.xdelta, s.ydelta);
                action = action.max(Action::Changed);
            } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth {
                let s = unsafe { ev.data.scroll };
                // Thumbstick deflection per frame → pixels.
                let _ = ctl.send(ClientMsg::Scroll {
                    display: id,
                    dx: s.xdelta * 40.0,
                    dy: s.ydelta * 40.0,
                });
            }
        }
        let removable = self.info.kind == proto::DisplayKind::Virtual;
        while let Some(ev) = vr.poll_overlay_event(self.bar) {
            let t = ev.eventType;
            // Only the laser's own events mean "pointed at": SteamVR also sends every overlay
            // background events (haptics, focus changes, ...).
            if matches!(
                t,
                sys::EVREventType_EVREventType_VREvent_MouseMove
                    | sys::EVREventType_EVREventType_VREvent_MouseEnter
                    | sys::EVREventType_EVREventType_VREvent_MouseButtonDown
                    | sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                    | sys::EVREventType_EVREventType_VREvent_ScrollSmooth
                    | sys::EVREventType_EVREventType_VREvent_ScrollDiscrete
            ) {
                self.last_hover = Instant::now();
            }
            if t == sys::EVREventType_EVREventType_VREvent_MouseMove
                || t == sys::EVREventType_EVREventType_VREvent_MouseEnter
            {
                self.tip_want = tip_for(unsafe { ev.data.mouse }.x, removable);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseLeave {
                self.tip_want = None;
            }
            if t == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                let x = unsafe { ev.data.mouse }.x;
                let within = |(x0, x1): (f32, f32)| x >= x0 - 4.0 && x <= x1 + 4.0;
                if within(ZONE_MINUS) || within(ZONE_PLUS) {
                    // standard sizes (24″, 27″, 32″…), so screens are easy to match
                    self.place.step_size(within(ZONE_PLUS));
                    self.last_resize = Some(Instant::now());
                    let _ = self.apply_placement(vr);
                    action = action.max(Action::Changed);
                } else if within(ZONE_RESET) {
                    action = action.max(Action::Reset);
                } else if within(ZONE_ALL) {
                    self.group_device = Some(ev.trackedDeviceIndex);
                    action = action.max(Action::GroupGrab);
                } else if within(ZONE_STASH) {
                    self.stash_device = Some(ev.trackedDeviceIndex);
                    action = action.max(Action::StashPress);
                } else if within(ZONE_STICK) {
                    // held: the thumbstick moves the screen until the trigger is let go
                    self.stick_hold = true;
                } else if removable && within(ZONE_ROTATE) {
                    action = action.max(Action::Rotate);
                } else if within(ZONE_ADD) {
                    action = action.max(Action::AddDisplay);
                } else if removable && within(ZONE_REMOVE) {
                    if self.remove_armed.is_some_and(|t| t > Instant::now()) {
                        action = action.max(Action::RemoveDisplay);
                        self.remove_armed = None;
                    } else {
                        self.remove_armed = Some(Instant::now() + REMOVE_CONFIRM);
                        self.upload_bar(vr);
                    }
                } else if within(ZONE_GRIP) || within(ZONE_TURN) {
                    let turn_only = within(ZONE_TURN);
                    let dev = ev.trackedDeviceIndex;
                    if let Some(c) = vr.device_pose(dev) {
                        let rc = layout::rotation_of(&c);
                        let c = c.m;
                        let rel = [
                            self.place.pos[0] - c[0][3],
                            self.place.pos[1] - c[1][3],
                            self.place.pos[2] - c[2][3],
                        ];
                        // Rᵀ · rel: the screen centre in the controller's own frame.
                        let offset = [0, 1, 2].map(|i| (0..3).map(|r| c[r][i] * rel[r]).sum());
                        let rot = layout::mat_mul(&layout::transpose(&rc), &self.place.rotation());
                        self.drag = Some(Drag {
                            device: dev,
                            rot,
                            offset,
                            turn_only,
                        });
                    }
                }
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                && std::mem::take(&mut self.stick_hold)
            {
                action = action.max(Action::Changed);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                && self.drag.take().is_some()
            {
                action = action.max(Action::Dropped);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                && self.group_device.is_some()
            {
                self.group_device = None;
                action = action.max(Action::GroupRelease);
            } else if t == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                && self.stash_device.take().is_some()
            {
                action = action.max(Action::StashRelease);
            } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth && self.stick_hold {
                let s = unsafe { ev.data.scroll };
                self.stick_move(vr, s.xdelta, s.ydelta);
                action = action.max(Action::Changed);
            } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth
                && self.group_device.is_some()
            {
                // move-all held: the thumbstick nudges everything (the main loop does it)
                let s = unsafe { ev.data.scroll };
                self.group_stick[0] += s.xdelta;
                self.group_stick[1] += s.ydelta;
            } else if t == sys::EVREventType_EVREventType_VREvent_ScrollSmooth {
                // Thumbstick on the bar: up/down resizes smoothly, left/right curves.
                let s = unsafe { ev.data.scroll };
                // in whole inches: the stick's motion builds up until it makes an inch
                self.scroll_in += s.ydelta * self.place.diagonal_in() * 0.04;
                let whole = self.scroll_in.trunc();
                if whole != 0.0 {
                    self.scroll_in -= whole;
                    self.place
                        .set_diagonal_in(self.place.diagonal_in().round() + whole);
                }
                if s.ydelta != 0.0 {
                    self.last_resize = Some(Instant::now());
                }
                self.place.curvature = (self.place.curvature + s.xdelta * 0.01).clamp(0.0, 0.5);
                let _ = self.apply_placement(vr);
                action = action.max(Action::Changed);
            }
        }
        // The × confirmation ran out: back to the plain bar.
        if self.remove_armed.is_some_and(|t| t <= Instant::now()) {
            self.remove_armed = None;
            self.upload_bar(vr);
        }
        if let Some(d) = &self.drag
            && let Some(cp) = vr.device_pose(d.device)
        {
            // Carry the screen like it is held: position and rotation follow the controller
            // (yaw and tilt; roll is dropped so the screen stays level).
            let r = layout::mat_mul(&layout::rotation_of(&cp), &d.rot);
            let c = cp.m;
            if !d.turn_only {
                self.place.pos =
                    [0, 1, 2].map(|r| c[r][3] + (0..3).map(|i| c[r][i] * d.offset[i]).sum::<f32>());
            }
            self.place.set_rotation(&r);
        }
        action
    }

    /// Redraw the bar (× armed or not). Raw uploads are costly for the compositor, so they
    /// only happen on a tap, at most a few times a second.
    fn upload_bar(&mut self, vr: &Vr) {
        self.upload_bar_if(vr, false);
    }

    /// Thumbstick while the move button is held: left/right slides the screen around you (same
    /// distance, still facing you), up/down raises or lowers it.
    fn stick_move(&mut self, vr: &Vr, x: f32, y: f32) {
        let (eye, _) = layout::viewer(vr.hmd_pose().as_ref());
        let p = &mut self.place;
        let (dx, dz) = (p.pos[0] - eye[0], p.pos[2] - eye[2]);
        let a = dx.atan2(dz) + x * STICK_TURN;
        let r = dx.hypot(dz);
        p.pos[0] = eye[0] + a.sin() * r;
        p.pos[2] = eye[2] + a.cos() * r;
        p.pos[1] += y * STICK_LIFT;
        let pitch = p.pitch;
        p.face(eye);
        p.pitch = pitch;
        let _ = self.apply_placement(vr);
        self.nudged = true;
    }

    /// Where this screen's tuck-away button is, in the room (the restore icon goes there).
    fn stash_button_pos(&self) -> [f32; 3] {
        let bar_h = BAR_W_M * BAR_PX.1 as f32 / BAR_PX.0 as f32;
        let m = self.place.bar_transform(self.height_m(), bar_h).m;
        let x = ((ZONE_STASH.0 + ZONE_STASH.1) / 2.0 / BAR_PX.0 as f32 - 0.5) * BAR_W_M;
        // a little in front of the bar, towards you
        [0, 1, 2].map(|r| m[r][3] + m[r][0] * x + m[r][2] * 0.02)
    }

    /// Light/dark changed: draw this screen's controls again (a handful of uploads, once).
    fn retheme(&mut self, vr: &Vr) {
        let _ = vr.set_raw_once(
            self.badge,
            &mut badge_image(display_number(&self.info)),
            BADGE_PX,
            BADGE_PX,
        );
        self.upload_bar_if(vr, true);
        let mut sheet = None;
        for t in [self.tip, self.hint].into_iter().flatten() {
            let (tw, th) = crate::art::TIP_PX;
            let img = sheet.get_or_insert_with(crate::art::tooltip_sheet);
            let _ = vr.set_raw_once(t, img, tw, th * crate::art::TIPS as u32);
        }
        if let Some(cells) = self.size_cells {
            let mut sheet = crate::art::digit_sheet();
            for c in cells {
                let _ = vr.set_raw_once(
                    c,
                    &mut sheet,
                    crate::art::CELL.0 * crate::art::CELLS,
                    crate::art::CELL.1,
                );
            }
        }
    }

    /// `force`: a deliberate tap (the bars button), drawn even if the bar changed just now.
    fn upload_bar_if(&mut self, vr: &Vr, force: bool) {
        if !force && self.last_bar_upload.elapsed() < Duration::from_millis(300) {
            return;
        }
        let removable = self.info.kind == proto::DisplayKind::Virtual;
        let _ = vr.set_raw_once(
            self.bar,
            &mut bar_image(removable, self.remove_armed.is_some()),
            BAR_PX.0,
            BAR_PX.1,
        );
        self.last_bar_upload = Instant::now();
    }

    fn destroy(self, vr: &Vr, gpu: &Gpu) {
        vr.destroy_overlay(self.overlay);
        vr.destroy_overlay(self.bar);
        vr.destroy_overlay(self.badge);
        for c in self
            .size_cells
            .into_iter()
            .flatten()
            .chain(self.tip)
            .chain(self.hint)
        {
            vr.destroy_overlay(c);
        }
        self.conv.destroy(gpu);
    }
}

/// Dragging the restore icon (a quick tap instead brings the screens back).
struct IconDrag {
    device: u32,
    /// The icon's position in the controller's own frame.
    offset: [f32; 3],
    start: [f32; 3],
    t0: Instant,
    moved: bool,
}

/// The restore icon at `pos`, upright, turned to face the headset.
fn place_stash(vr: &Vr, stash: OverlayHandle, pos: [f32; 3]) {
    let (eye, _) = layout::viewer(vr.hmd_pose().as_ref());
    let mut p = Placement::new(pos, STASH_W_M);
    p.face(eye);
    let _ = vr.set_transform(stash, &p.transform());
}

/// Where the restore icon goes beside the menu, out of the play space.
fn icon_beside(menu: &Placement) -> [f32; 3] {
    let m = menu
        .pose([-(crate::menu::MENU_W_M / 2.0 + STASH_W_M / 2.0 + 0.02), 0.0, 0.0])
        .m;
    [0, 1, 2].map(|i| m[i][3])
}

struct GroupDrag {
    device: u32,
    /// Controller position and heading when the drag started.
    c0: [f32; 3],
    yaw0: f32,
    /// Every screen's placement at the start, by layout key.
    start: HashMap<String, Placement>,
    /// The peek zones' and the menu's placements at the start (they move with the screens).
    zones0: Vec<Placement>,
    menu0: Placement,
    /// Fine re-align with the thumbstick: once used, the hand no longer moves things (its
    /// shake would undo the nudges); everything is its start plus this offset.
    nudge: [f32; 3],
    stick: bool,
    /// Which way you face at the start (x, z), for the nudges' left/right and forward.
    facing: [f32; 2],
    t0: Instant,
    moved: bool,
}

/// Which way a controller points, as a yaw about the vertical axis (same convention as
/// `Placement::yaw`).
/// Where a controller's laser points, around you: radians from ahead (-Z) towards the right
/// (+X), as the immersion looks turn.
fn laser_heading(c: &sys::HmdMatrix34_t) -> f32 {
    (-c.m[0][2]).atan2(c.m[2][2])
}

fn controller_yaw(c: &sys::HmdMatrix34_t) -> f32 {
    let (fx, fz) = (-c.m[0][2], -c.m[2][2]);
    fx.atan2(fz)
}

/// Tell the Mac where the screens are around you (unrolled onto a wall at the main screen's
/// distance), so it arranges its displays to match and the mouse crosses where they meet.
fn send_arrangement(
    screens: &[Screen],
    vr: &Vr,
    ctl: &tokio::sync::mpsc::UnboundedSender<ClientMsg>,
) {
    let Some(main) = screens
        .iter()
        .find(|s| s.info.kind == proto::DisplayKind::Mirror)
        .or(screens.first())
    else {
        return;
    };
    let (eye, _) = layout::viewer(vr.hmd_pose().as_ref());
    let polar = |p: &Placement| {
        let (dx, dz) = (p.pos[0] - eye[0], p.pos[2] - eye[2]);
        (dx.atan2(dz), dx.hypot(dz).max(0.2))
    };
    let (a0, r0) = polar(&main.place);
    let wrap = |x: f32| {
        (x + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI
    };
    let rects = screens
        .iter()
        .map(|s| {
            let (a, d) = polar(&s.place);
            let k = r0 / d; // as if it were at the main screen's distance
            proto::ScreenRect {
                display: s.info.id,
                cx: wrap(a0 - a) * r0, // to your right = positive
                cy: (s.place.pos[1] - eye[1]) * k,
                w: s.place.width_m * k,
                h: s.height_m() * k,
            }
        })
        .collect();
    let _ = ctl.send(ClientMsg::Arrangement(rects));
}

#[allow(clippy::too_many_arguments)]
fn show(
    events: Receiver<NetEvent>,
    ctl: tokio::sync::mpsc::UnboundedSender<ClientMsg>,
    cmds: tokio::sync::mpsc::UnboundedSender<NetCmd>,
    direct: Option<SocketAddr>,
    width_m: f32,
    dist: f32,
    seconds: Option<f64>,
    mut snapshot: Option<String>,
) -> Result<()> {
    let vr = Vr::init_overlay()?;
    let gpu = Gpu::new(&vr.vulkan_instance_extensions(), |pd| {
        use ash::vk::Handle;
        vr.vulkan_device_extensions(pd.as_raw() as *mut _)
    })?;
    let mut layouts = Layouts::load();
    if layouts.space != "room" {
        // Saved before screens were pinned to the room: convert once, so nothing jumps.
        layouts.convert_from_standing(&vr.raw_to_standing());
        layouts.save();
        info!("screen layout moved to room space (it no longer follows recentring)");
    }
    let mut host = String::from("Mac");
    let mut screens: Vec<Screen> = Vec::new();
    // Where the last "add display" was pressed, to put the new screen beside it.
    let mut add_anchor: Option<Placement> = None;
    // Moving every screen together (the move-all button).
    let mut group: Option<GroupDrag> = None;
    let mut last_tap: Option<Instant> = None;
    // Turning a display restarts the session; ignore repeat taps meanwhile.
    let mut rotate_sent: Option<Instant> = None;
    // Tucking all screens away behind a restore icon.
    let mut icon_drag: Option<IconDrag> = None;
    let mut hidden = layouts.hidden;
    let mut stash_pos = layouts.stash.unwrap_or([0.0, 1.2, -0.6]);
    let stash = vr.create_overlay("frame-mac-display.stash", "Frame Display (tucked away)")?;
    vr.set_width(stash, STASH_W_M)?;
    vr.enable_mouse(
        stash,
        crate::art::STASH_PX as f32,
        crate::art::STASH_PX as f32,
    )?;
    vr.set_raw_once(
        stash,
        &mut crate::art::stash_icon(),
        crate::art::STASH_PX,
        crate::art::STASH_PX,
    )?;
    if hidden {
        place_stash(&vr, stash, stash_pos);
        vr.show(stash)?;
    }
    // The menu: computers on the network, sessions, connect / disconnect.
    // It opens where you're looking (not where it was left); if the headset isn't tracking
    // yet, it goes there as soon as it is.
    let mut menu = Menu::new(&vr, Menu::default_place(vr.hmd_pose().as_ref()))?;
    let mut menu_placed = vr.hmd_pose().is_some();
    // Peek zones: built for the active session (rebuilt when it changes).
    let mut room_view = RoomView::start();
    let mut zones: Vec<Zone> = Vec::new();
    let mut zones_for: Option<Option<usize>> = None;
    let mut zone_serial: u64 = 0;
    let mut peek_page = false;
    // the immersion page's tab of looks (None: the current look's)
    let mut look_tab: Option<usize> = None;
    // the play areas page (in settings): SteamVR's play areas, read again every few seconds
    // while it's open; the one asked about before removing it; what removing did; the stars
    // removing the last one took (put back with it)
    let area_files = crate::play_areas::Files::home();
    let mut areas_page = false;
    let mut areas: Vec<crate::play_areas::Area> = Vec::new();
    let mut areas_read = Instant::now();
    let mut confirm_area: Option<u64> = None;
    let mut area_note: Option<String> = None;
    let mut area_stars: Vec<(String, layout::SpaceLink)> = Vec::new();
    // Manage zones: frames and controls on the zones (otherwise they're out of the way)
    let mut managing = false;
    // the immersion panel, under the menu while Full immersion is on
    let mut panel: Option<Menu> = None;
    // Looking at a zone (since when), looking away (since when), and Room View asked on.
    let (mut look_since, mut away_since) = (None::<Instant>, None::<Instant>);
    let mut peeking = false;
    // Full immersion (immersion.rs): the surround, while it's on; whether it turned Room View on;
    // a failure to start it (not retried until it's switched on again).
    let mut immersion: Option<crate::immersion::Immersion> = None;
    let mut immersion_room_view = false;
    let mut immersion_failed: Option<String> = None;
    unsafe {
        libc::signal(libc::SIGUSR1, on_usr1 as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_quit as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_quit as *const () as libc::sighandler_t);
    }
    let mut hosts: Vec<(String, SocketAddr)> = Vec::new();
    // Network discovery can miss the Mac (its answer goes to another program on the shared
    // mDNS port): after a few seconds without it, the Mac used last is tried at its last address.
    let started = Instant::now();
    let mut remembered = false;
    let mut sel_host: Option<String> = layouts.last_host.clone();
    let mut sel_session: Option<usize> =
        layouts.active.or_else(|| layouts.recent().first().copied());
    let mut conn = Conn::Idle;
    let mut collapsed = false;
    // The menu opens while pointed at (and for a moment after), folding when you look away;
    // open for a few seconds at start so it can be found.
    let mut menu_focus = Instant::now() + Duration::from_secs(4);
    let mut armed_delete: Option<(usize, Instant)> = None;
    // The session's displays, asked of the Mac on connecting: until they arrive, what the Mac
    // sends isn't recorded as the session's.
    let mut pending_layout: Option<(Vec<u32>, Vec<u32>, Instant)> = None;
    let mut settings_page = false;
    let mut presets_page = false;
    // How many screens the preset was last laid out for (it re-arranges when that changes).
    let mut preset_count = usize::MAX;
    let mut mac_settings: Option<proto::HostSettings> = None;
    let mut autostart = autostart_enabled();
    let updater = crate::update::Updater::start();
    let mut mac_dark: Option<bool> = None;
    let mut headset_only = false;
    // A session picked in the Mac's menu, handled with the menu's own taps.
    let mut mac_pick: Option<Option<u32>> = None;
    // The session list as last sent to the Mac.
    let mut sent_sessions: Option<(Vec<String>, Option<u32>)> = None;
    let headset_look = headset_appearance();
    let mut theme_checked = Instant::now() - Duration::from_secs(60);
    let mut bat = battery();
    let mut away = crate::away::AwayTimer::default();
    let mut worn_checked = Instant::now();
    let mut last_worn: Option<bool> = None;
    let mut bat_checked = Instant::now();
    layouts.save(); // older files: written in the sessions format now
    let mut bring = false;
    // Play spaces (space.rs): the one you're in, and the last one entered: a starred session
    // opens when you enter its space, not again while you stay (you may have picked another).
    let mut space_watch = space::Watch::new();
    let mut last_space: Option<u64> = None;
    // Entered a space with a starred session: open it as soon as it can be (the Mac found, the
    // headset worn). Not after disconnecting by hand.
    let mut open_starred = false;
    let mut hands_off = false;
    // A session from another space picked by hand: arrange it around you once it's there.
    let mut place_around = false;
    // Out of the play space: the screens and zones hide, Full immersion shows the room, and the
    // menu (the restore icon beside it) shows only beside Steam when you open it.
    let mut outing = space::Outing::default();
    // Out of it, the menu shows only beside a Steam window you open (the icon beside it).
    let mut steam_win = crate::steam_window::Watch::new();
    // Steam opened (out of the space): the menu goes to it as soon as it isn't being held.
    let mut to_steam = false;
    let mut opened = false;
    let mut screens_away = false;
    // Turning Full immersion's view: everything else hides; the trigger held on the view (the
    // controller, the laser's heading when pressed and the view's turn then), and whether the
    // screens are hidden for it
    let mut orienting = false;
    let mut orient_drag: Option<(u32, f32, f32)> = None;
    let mut orient_hid = false;
    let mut icon_shown = hidden;
    // The screen you look at gets most of a slow link.
    let mut focus = crate::eyes::Focus::new();
    // Where you left from: the space, and where the menu and the icon were.
    let mut left: Option<(u64, Placement, [f32; 3])> = None;
    let mut sessions_page = false;
    let mut confirm_star: Option<usize> = None;
    let mut space_note: Option<(String, Instant)> = None;
    let mut confirm_delete: Option<usize> = None;
    let mut typing: Option<Typing> = None;
    // Last time anything was happening; while idle (no screens, nothing pointed at or held)
    // the loop wakes far less often, to save battery.
    let mut lively = Instant::now();
    if let Some(a) = direct {
        let i = match sel_session {
            Some(i) => {
                layouts.activate(i);
                i
            }
            None => layouts.new_session(),
        };
        sel_session = Some(i);
        let _ = cmds.send(NetCmd::Connect(a, a.ip().to_string()));
        conn = Conn::Connecting(a.ip().to_string());
    }
    let start = Instant::now();
    let (mut shown, mut stat_t, mut dirty_since) = (0u32, Instant::now(), None::<Instant>);

    let mut last_tick = Instant::now();
    let mut loop_ms: Vec<f32> = Vec::new();
    let result = (|| -> Result<()> {
        loop {
            let frame_dt = last_tick.elapsed().as_secs_f32().min(0.1);
            last_tick = Instant::now();
            if seconds.is_some_and(|s| start.elapsed().as_secs_f64() > s) || vr.poll_quit() {
                return Ok(());
            }
            if QUIT.load(std::sync::atomic::Ordering::Relaxed) {
                info!("asked to stop; closing cleanly");
                return Ok(());
            }
            // Wait briefly for network events, then drain what is queued.
            let mut batch = Vec::new();
            // (Full immersion's holes follow your eyes: never idle while it's on)
            let idle = screens.is_empty()
                && immersion.is_none()
                && lively.elapsed() > Duration::from_secs(2);
            let wait = Duration::from_millis(if idle { 60 } else { 8 });
            match events.recv_timeout(wait) {
                Ok(e) => batch.push(e),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("network thread ended"),
            }
            batch.extend(events.try_iter());
            let work_t = Instant::now();
            // (where a slow pass spent its time: logged when one takes over 100 ms)
            let mut marks: Vec<(&str, Instant)> = Vec::with_capacity(16);
            for ev in batch {
                match ev {
                    NetEvent::SelectSession(p) => mac_pick = Some(p),
                    NetEvent::HeadsetOnly(on) => headset_only = on,
                    NetEvent::Connected(h) => {
                        sent_sessions = None;
                        host = h;
                        conn = Conn::Connected(host.clone());
                        // the menu goes where it was left in this session
                        if !layouts.adrift()
                            && let Some(p) = layouts.active.and_then(|i| layouts.sessions[i].menu) {
                            menu.place = p;
                            let _ = vr.set_transform(menu.overlay, &menu.place.transform());
                        }
                        sel_host = Some(host.clone());
                        layouts.last_host = Some(host.clone());
                        layouts.save();
                        // the session's own displays (the Mac only restarts if they differ)
                        if let Some((slots, portrait, _)) = &pending_layout {
                            let _ = ctl.send(ClientMsg::SetDisplays {
                                slots: slots.clone(),
                                portrait: portrait.clone(),
                            });
                        }
                    }
                    NetEvent::Hosts(list) => {
                        // (discovery found nothing yet: the remembered Mac stays listed)
                        if !(list.is_empty() && remembered) {
                            remembered = false;
                            hosts = list;
                        }
                    }
                    NetEvent::HostSettings(h) => {
                        mac_settings = Some(h);
                    }
                    NetEvent::Appearance(d) => {
                        mac_dark = Some(d);
                        theme_checked = Instant::now() - Duration::from_secs(60);
                    }
                    NetEvent::Failed(why) => {
                        let h = match &conn {
                            Conn::Connecting(h) | Conn::Connected(h) | Conn::Retrying(h, _) => {
                                h.clone()
                            }
                            Conn::Idle => continue,
                        };
                        conn = Conn::Retrying(h, why);
                    }
                    NetEvent::Displays(list) => {
                        focus.reset();
                        // Remember which virtual displays this session uses.
                        let mut slots: Vec<u32> = list
                            .iter()
                            .filter(|d| d.kind == proto::DisplayKind::Virtual)
                            .filter_map(display_number)
                            .collect();
                        let mut portrait: Vec<u32> = list
                            .iter()
                            .filter(|d| d.kind == proto::DisplayKind::Virtual && d.height > d.width)
                            .filter_map(display_number)
                            .collect();
                        slots.sort_unstable();
                        portrait.sort_unstable();
                        let settled = match &pending_layout {
                            Some((ps, pp, t)) if t.elapsed() < Duration::from_secs(20) => {
                                let (mut ps, mut pp) = (ps.clone(), pp.clone());
                                ps.sort_unstable();
                                pp.sort_unstable();
                                ps == slots && pp == portrait
                            }
                            _ => true,
                        };
                        if settled {
                            pending_layout = None;
                            if let Some(i) = layouts.active {
                                layouts.sessions[i].slots = Some(slots);
                                layouts.sessions[i].portrait = portrait;
                                dirty_since.get_or_insert(Instant::now());
                            }
                        }
                        for s in screens.drain(..) {
                            s.destroy(&vr, &gpu);
                        }
                        // in its own play space a session's screens go exactly where they
                        // were: a preset only arranges them when there's one it doesn't know
                        let home = layouts.at_home();
                        let known = list
                            .iter()
                            .all(|d| layouts.screens.contains_key(&Layouts::key(&host, &d.name)));
                        if home && (known || pending_layout.is_some()) {
                            preset_count = list.len();
                        }
                        let widths: Vec<f32> = list.iter().map(|_| width_m).collect();
                        let defaults =
                            layout::default_placements(vr.hmd_pose().as_ref(), &widths, dist);
                        let (eye, _) = layout::viewer(vr.hmd_pose().as_ref());
                        for (d, def) in list.into_iter().zip(defaults) {
                            let key = Layouts::key(&host, &d.name);
                            let place = match (layouts.screens.get(&key), add_anchor) {
                                (Some(p), _) => *p,
                                // A display just added from the headset: beside the screen
                                // whose add button was pressed.
                                (None, Some(a)) => {
                                    let p = a.beside(eye, width_m);
                                    add_anchor = Some(p);
                                    layouts.screens.insert(key.clone(), p);
                                    dirty_since.get_or_insert(Instant::now());
                                    p
                                }
                                (None, None) => {
                                    if home && pending_layout.is_none() {
                                        layouts.screens.insert(key.clone(), def);
                                        dirty_since.get_or_insert(Instant::now());
                                    }
                                    def
                                }
                            };
                            info!(
                                "screen {:?}: {}x{} at {:?}",
                                d.name, d.width, d.height, place.pos
                            );
                            screens.push(Screen::new(&vr, &gpu, d, key, place)?);
                        }
                        add_anchor = None;
                        for s in screens.iter_mut() {
                            if layouts.bars_pinned && !s.pinned {
                                s.pinned = true;
                                s.upload_bar_if(&vr, true);
                            }
                            if hidden || screens_away || orienting {
                                s.set_hidden(&vr, true);
                            }
                        }
                        send_arrangement(&screens, &vr, &ctl);
                    }
                    NetEvent::Frame(f) => {
                        if let Some(s) = screens.iter_mut().find(|s| s.info.id == f.hdr.display)
                            && let Some(ti) = s.on_frame(&vr, &gpu, f, &ctl)?
                        {
                            shown += 1;
                            if snapshot.is_some() && start.elapsed() > Duration::from_secs(4) {
                                let path = snapshot.take().unwrap();
                                save_ppm(
                                    &path,
                                    s.info.width,
                                    s.info.height,
                                    &s.conv.read_back(&gpu, ti)?,
                                )?;
                                info!("snapshot of {:?} saved to {path}", s.info.name);
                            }
                        }
                    }
                    NetEvent::Disconnected(why) => {
                        if let Conn::Connected(h) = &conn {
                            conn = Conn::Connecting(h.clone());
                        }
                        headset_only = false;
                        if why == "disconnected" {
                            conn = Conn::Idle;
                            mac_settings = None;
                            mac_dark = None;
                        }
                        if !screens.is_empty() {
                            info!("disconnected ({why}); screens hidden until the Mac is back");
                        }
                        for s in screens.drain(..) {
                            s.destroy(&vr, &gpu);
                        }
                    }
                }
            }
            marks.push(("events", Instant::now()));
            let mut arrange = false;
            // the arrange button (screen bar or menu): everything around you, facing you
            let mut reset_all = false;
            if place_around && !screens.is_empty() && pending_layout.is_none() {
                place_around = false;
                // (in its own space after all: it's where it belongs)
                reset_all = layouts.adrift();
            }
            // Which play space you're in (not while something is held: it would jump).
            let holding = group.is_some()
                || icon_drag.is_some()
                || menu.dragging()
                || zones.iter().any(Zone::dragging)
                || screens
                    .iter()
                    .any(|s| s.drag.is_some() || s.stick_hold || s.group_device.is_some());
            let mut shift = None;
            if !holding && let Some(change) = space_watch.poll(&vr) {
                let here = space_watch.here.clone();
                match &here {
                    Some(h) => info!(
                        "play space {}: {change:?}, boundary of {} corners{}",
                        h.id,
                        h.corners.len(),
                        match layouts.starred_in(h.id) {
                            Some(i) => format!(", session {:?}", layouts.sessions[i].name),
                            None => String::new(),
                        }
                    ),
                    None => info!("no play space recognised here"),
                }
                shift = layouts.set_here(here.clone());
                if let Some(h) = &here
                    && change == space::Change::Entered
                    && last_space != Some(h.id)
                {
                    last_space = Some(h.id);
                    // a space drawn again is a new one to SteamVR: its session moves to it
                    if layouts.starred_in(h.id).is_none() {
                        let replaced = space::replaced_by(&space::redraws(), h.id);
                        if let Some(name) = layouts.follow_redraw(&replaced) {
                            let note = format!(
                                "This play space was drawn again: “{name}” opens in it now."
                            );
                            info!("play space {}: {note}", h.id);
                            space_note = Some((note, Instant::now()));
                            dirty_since.get_or_insert(Instant::now());
                        }
                    }
                    if let Some(i) = layouts.starred_in(h.id) {
                        sel_session = Some(i);
                        open_starred = layouts.active != Some(i) || conn == Conn::Idle;
                    }
                }
            }
            // Over the boundary, or back inside (here, or in another space).
            let outside = match (&space_watch.here, vr.hmd_pose()) {
                (Some(h), Some(m)) => Some(h.outside_by([0, 1, 2].map(|i| m.m[i][3]))),
                _ => None,
            };
            if !holding {
                outing.update(outside);
            }
            if outing.out
                && left.is_none()
                && let Some(h) = &space_watch.here
            {
                info!("out of the play space: screens hidden; the menu shows beside Steam");
                left = Some((h.id, menu.place, stash_pos));
                layouts.set_out(true);
            }
            if !outing.out
                && let Some((id, menu_was, icon_was)) = left.take()
            {
                info!("in a play space again");
                if space_watch.here.as_ref().is_some_and(|h| h.id == id) {
                    menu.place = menu_was;
                    stash_pos = icon_was;
                } else {
                    // (another one: where they were is out of reach)
                    menu.place = Menu::default_place(vr.hmd_pose().as_ref());
                    stash_pos = icon_beside(&menu.place);
                }
                let _ = vr.set_transform(menu.overlay, &menu.place.transform());
                place_stash(&vr, stash, stash_pos);
                shift = layouts.set_out(false);
            }
            if let Some(shift) = shift {
                // everything back where it is in the real room
                for s in screens.iter_mut() {
                    match layouts.screens.get(&s.key) {
                        Some(p) => s.place = *p,
                        None => {
                            layouts.screens.insert(s.key.clone(), s.place);
                        }
                    }
                    let _ = s.apply_placement(&vr);
                }
                if zones.len() == layouts.zones.len() && zones_for == Some(layouts.active) {
                    for (z, p) in zones.iter_mut().zip(&layouts.zones) {
                        z.set_place(&vr, *p);
                    }
                } else {
                    zones_for = None;
                }
                if matches!(conn, Conn::Connected(_))
                    && let Some(p) = layouts.menu
                {
                    menu.place = p;
                    menu_placed = true;
                    let _ = vr.set_transform(menu.overlay, &menu.place.transform());
                }
                stash_pos = shift.point(stash_pos);
                layouts.stash = Some(stash_pos);
                if hidden {
                    place_stash(&vr, stash, stash_pos);
                }
                if !screens.is_empty() {
                    preset_count = screens.len();
                }
                dirty_since.get_or_insert(Instant::now());
            }
            if outing.hides_screens() != screens_away {
                screens_away = outing.hides_screens();
                for s in screens.iter_mut() {
                    s.set_hidden(&vr, hidden || screens_away || orienting);
                }
            }
            if orienting != orient_hid {
                orient_hid = orienting;
                for s in screens.iter_mut() {
                    s.set_hidden(&vr, hidden || screens_away || orienting);
                }
            }
            // out of the space: the menu (and the icon) only beside an open Steam window
            // Out of the space (also with the screens brought along): every time Steam opens,
            // the menu goes to it, wherever that is.
            let mut beside_steam = false;
            if outing.out {
                if steam_win.poll(&vr) && steam_win.open.is_some() {
                    to_steam = true;
                }
                beside_steam = steam_win.open.is_some();
                if !beside_steam {
                    to_steam = false;
                }
                if to_steam
                    && !menu.dragging()
                    && group.is_none()
                    && let Some((m, w, bar)) = steam_win.open
                {
                    to_steam = false;
                    let mw = crate::menu::MENU_W_M;
                    menu.place = if bar {
                        // under the dashboard's bar, below everything Steam shows (as tall as
                        // it is unfolded: it unfolds up and down from its middle)
                        let h = menu.height_m().max(0.45);
                        crate::steam_window::below(&m, steam_win.bar_h, mw, h, 0.05)
                    } else {
                        crate::steam_window::beside(&m, w, mw, 0.0)
                    };
                    let _ = vr.set_transform(menu.overlay, &menu.place.transform());
                    lively = Instant::now();
                }
                if screens_away && icon_drag.is_none() {
                    let p = icon_beside(&menu.place);
                    if p != stash_pos {
                        stash_pos = p;
                        place_stash(&vr, stash, stash_pos);
                    }
                }
            }
            menu.set_hidden(
                &vr,
                (screens_away && !beside_steam && !menu.dragging()) || orienting,
            );
            let icon_on = if screens_away {
                beside_steam && conn != Conn::Idle
            } else {
                hidden
            };
            if icon_on != icon_shown {
                icon_shown = icon_on;
                if icon_on {
                    place_stash(&vr, stash, stash_pos);
                    let _ = vr.show(stash);
                } else {
                    vr.hide(stash);
                }
            }
            for i in 0..screens.len() {
                screens[i].check_stuck(&ctl);
                let action = screens[i].handle_input(&vr, &ctl);
                if screens[i].drag.is_some() {
                    // free movement: the screen stays exactly where it is held
                    let _ = screens[i].apply_placement(&vr);
                }
                if action == Action::GroupGrab
                    && let Some(dev) = screens[i].group_device
                    && let Some(c) = vr.device_pose(dev)
                {
                    // facing as a unit vector on the floor (yaw 0 looks down +Z)
                    let (_, yaw) = layout::viewer(vr.hmd_pose().as_ref());
                    screens[i].group_stick = [0.0; 2];
                    group = Some(GroupDrag {
                        device: dev,
                        c0: [c.m[0][3], c.m[1][3], c.m[2][3]],
                        yaw0: controller_yaw(&c),
                        start: screens.iter().map(|s| (s.key.clone(), s.place)).collect(),
                        zones0: zones.iter().map(|z| z.place).collect(),
                        menu0: menu.place,
                        nudge: [0.0; 3],
                        stick: false,
                        facing: [yaw.sin(), yaw.cos()],
                        t0: Instant::now(),
                        moved: false,
                    });
                }
                if action == Action::GroupRelease
                    && let Some(g) = group.take()
                {
                    if g.moved || g.stick {
                        // the zones and the menu moved along: save them too
                        for (l, z) in layouts.zones.iter_mut().zip(&zones) {
                            *l = z.place;
                        }
                        layouts.menu = Some(menu.place);
                    }
                    if !g.moved && !g.stick && g.t0.elapsed() < Duration::from_millis(450) {
                        // A tap. Two quick taps: tidy everything into a row.
                        if last_tap.is_some_and(|t| t.elapsed() < Duration::from_millis(700)) {
                            arrange = true;
                            last_tap = None;
                        } else {
                            last_tap = Some(Instant::now());
                        }
                    } else {
                        for s in &screens {
                            layouts.screens.insert(s.key.clone(), s.place);
                        }
                        dirty_since.get_or_insert(Instant::now());
                    }
                }
                if action == Action::AddDisplay {
                    info!("adding a display beside {:?}", screens[i].info.name);
                    add_anchor = Some(screens[i].place);
                    let _ = ctl.send(ClientMsg::AddDisplay);
                }
                if action == Action::Reset {
                    reset_all = true;
                }
                if action == Action::Rotate
                    && rotate_sent.is_none_or(|t| t.elapsed() > Duration::from_secs(4))
                {
                    rotate_sent = Some(Instant::now());
                    let s = &screens[i];
                    let portrait = s.info.width >= s.info.height; // landscape now → portrait
                    info!(
                        "turning {:?} to {}",
                        s.info.name,
                        if portrait { "portrait" } else { "landscape" }
                    );
                    let _ = ctl.send(ClientMsg::SetPortrait {
                        display: s.info.id,
                        portrait,
                    });
                }
                if action == Action::StashPress {
                    // every screen goes; the restore icon stays where the button was
                    stash_pos = screens[i].stash_button_pos();
                    screens[i].stash_device = None;
                    hidden = true;
                    for s in screens.iter_mut() {
                        s.set_hidden(&vr, true);
                    }
                    place_stash(&vr, stash, stash_pos);
                    let _ = vr.show(stash);
                    layouts.hidden = true;
                    layouts.stash = Some(stash_pos);
                    dirty_since.get_or_insert(Instant::now());
                    info!(
                        "screens tucked away; tap the icon to bring them back, drag it to move it"
                    );
                }
                if action == Action::RemoveDisplay {
                    info!("removing {:?}", screens[i].info.name);
                    let _ = ctl.send(ClientMsg::RemoveDisplay {
                        display: screens[i].info.id,
                    });
                }
                if action != Action::None {
                    layouts
                        .screens
                        .insert(screens[i].key.clone(), screens[i].place);
                    dirty_since.get_or_insert(Instant::now());
                }
            }
            // Numbers on every screen while one is being moved, to arrange them by.
            let arranging = group.is_some() || screens.iter().any(|s| s.drag.is_some());
            // The restore icon: a quick tap brings the screens back where they were; held and
            // dragged, it moves (and stays tucked away).
            while let Some(ev) = vr.poll_overlay_event(stash) {
                if ev.eventType == sys::EVREventType_EVREventType_VREvent_MouseButtonDown {
                    let dev = ev.trackedDeviceIndex;
                    if let Some(c) = vr.device_pose(dev) {
                        let cm = c.m;
                        let rel = [0, 1, 2].map(|i| stash_pos[i] - cm[i][3]);
                        icon_drag = Some(IconDrag {
                            device: dev,
                            offset: [0, 1, 2].map(|i| (0..3).map(|r| cm[r][i] * rel[r]).sum()),
                            start: stash_pos,
                            t0: Instant::now(),
                            moved: false,
                        });
                    }
                } else if ev.eventType == sys::EVREventType_EVREventType_VREvent_MouseButtonUp
                    && let Some(d) = icon_drag.take()
                {
                    if screens_away && !d.moved {
                        // out of the play space: the screens come to you here
                        bring = true;
                    } else if screens_away {
                        // (it goes back beside the menu)
                    } else if d.moved || d.t0.elapsed() > Duration::from_millis(500) {
                        layouts.stash = Some(stash_pos);
                        dirty_since.get_or_insert(Instant::now());
                    } else {
                        hidden = false;
                        layouts.hidden = false;
                        vr.hide(stash);
                        for s in screens.iter_mut() {
                            s.set_hidden(&vr, false);
                            s.last_hover = Instant::now();
                        }
                        dirty_since.get_or_insert(Instant::now());
                        info!("screens back");
                    }
                }
            }
            if let Some(d) = &mut icon_drag
                && let Some(c) = vr.device_pose(d.device)
            {
                let cm = c.m;
                stash_pos = [0, 1, 2]
                    .map(|r| cm[r][3] + (0..3).map(|i| cm[r][i] * d.offset[i]).sum::<f32>());
                let shift: f32 = (0..3)
                    .map(|i| (stash_pos[i] - d.start[i]).powi(2))
                    .sum::<f32>()
                    .sqrt();
                d.moved |= shift > 0.015;
                place_stash(&vr, stash, stash_pos);
            }
            for s in screens.iter_mut() {
                let hidden = hidden || screens_away || orienting;
                s.show_badge(&vr, arranging && !hidden);
                s.update_bar(&vr, arranging, hidden, frame_dt);
                s.update_size(&vr, hidden);
                s.update_tip(&vr, hidden);
            }
            if let Some(g) = &mut group
                && let Some(c) = vr.device_pose(g.device)
            {
                // Fine re-align: the thumbstick nudges everything a few millimetres at a time
                // (left/right sideways, up/down further/nearer), and the hand stops counting.
                let stick = screens
                    .iter_mut()
                    .map(|s| std::mem::take(&mut s.group_stick))
                    .fold([0.0f32; 2], |a, b| [a[0] + b[0], a[1] + b[1]]);
                if stick != [0.0; 2] {
                    g.stick = true;
                    let [fx, fz] = g.facing;
                    // right = facing turned clockwise (seen from above)
                    g.nudge[0] += (-fz * stick[0] + fx * stick[1]) * GROUP_NUDGE_M;
                    g.nudge[2] += (fx * stick[0] + fz * stick[1]) * GROUP_NUDGE_M;
                }
                // Move the whole arrangement with the controller: its position, and turning
                // about the vertical axis (so everything stays level).
                let (now, dyaw) = if g.stick {
                    ([0, 1, 2].map(|i| g.c0[i] + g.nudge[i]), 0.0)
                } else {
                    (
                        [c.m[0][3], c.m[1][3], c.m[2][3]],
                        controller_yaw(&c) - g.yaw0,
                    )
                };
                let (sn, cs) = dyaw.sin_cos();
                let shift = (0..3)
                    .map(|i| (now[i] - g.c0[i]).powi(2))
                    .sum::<f32>()
                    .sqrt();
                g.moved |= shift > 0.02 || dyaw.abs() > 0.03;
                for s in screens.iter_mut() {
                    if let Some(p0) = g.start.get(&s.key) {
                        let rel = [0, 1, 2].map(|i| p0.pos[i] - g.c0[i]);
                        let rx = rel[0] * cs + rel[2] * sn;
                        let rz = -rel[0] * sn + rel[2] * cs;
                        s.place.pos = [now[0] + rx, now[1] + rel[1], now[2] + rz];
                        s.place.yaw = p0.yaw + dyaw;
                        let _ = s.apply_placement(&vr);
                    }
                }
                for (z, p0) in zones.iter_mut().zip(&g.zones0) {
                    let rel = [0, 1, 2].map(|i| p0.pos[i] - g.c0[i]);
                    let mut p = *p0;
                    p.pos = [
                        now[0] + rel[0] * cs + rel[2] * sn,
                        now[1] + rel[1],
                        now[2] - rel[0] * sn + rel[2] * cs,
                    ];
                    p.yaw = p0.yaw + dyaw;
                    z.set_place(&vr, p);
                }
                // the menu too (the immersion panel follows the menu)
                let p0 = g.menu0;
                let rel = [0, 1, 2].map(|i| p0.pos[i] - g.c0[i]);
                menu.place.pos = [
                    now[0] + rel[0] * cs + rel[2] * sn,
                    now[1] + rel[1],
                    now[2] - rel[0] * sn + rel[2] * cs,
                ];
                menu.place.yaw = p0.yaw + dyaw;
                let _ = vr.set_transform(menu.overlay, &menu.place.transform());
            }
            marks.push(("screens", Instant::now()));
            // Peek zones: the active session's, shown while peek is on and the screens aren't
            // tucked away (tucked away, they go too: no peeks, no holes, no frames).
            let zones_on = layouts.peek && !hidden && !screens_away && !orienting;
            if zones_for != Some(layouts.active) {
                for z in zones.drain(..) {
                    z.destroy(&vr);
                }
                for &p in &layouts.zones {
                    zone_serial += 1;
                    match Zone::new(&vr, zone_serial, p) {
                        Ok(z) => zones.push(z),
                        Err(e) => warn!("peek zone: {e:#}"),
                    }
                }
                zones_for = Some(layouts.active);
            }
            let mut remove_zone = None;
            for (i, z) in zones.iter_mut().enumerate() {
                z.set_shown(&vr, zones_on);
                z.set_managing(&vr, managing && zones_on);
                if !zones_on {
                    continue;
                }
                match z.handle(&vr, frame_dt) {
                    ZoneAction::Changed => {
                        if let Some(l) = layouts.zones.get_mut(i) {
                            *l = z.place;
                        }
                        dirty_since.get_or_insert(Instant::now());
                    }
                    ZoneAction::Remove => remove_zone = Some(i),
                    ZoneAction::None => {}
                }
                if z.dragging()
                    && let Some(l) = layouts.zones.get_mut(i)
                {
                    *l = z.place;
                }
            }
            if let Some(i) = remove_zone {
                zones.remove(i).destroy(&vr);
                if i < layouts.zones.len() {
                    layouts.zones.remove(i);
                }
                info!("peek zone removed ({} left)", layouts.zones.len());
                dirty_since.get_or_insert(Instant::now());
            }
            room_view.watch(false); // (it showed outlines while Room View was on; they're gone)
            marks.push(("zones", Instant::now()));
            // Full immersion: Room View on, the surround drawn around you with the zones as holes.
            // (peek zones off: still immersed, just no holes)
            // (part of the session: only while connected)
            let connected = matches!(conn, Conn::Connected(_));
            let immersed = connected && layouts.immersion && immersion_failed.is_none();
            if immersed && immersion.is_none() {
                match crate::immersion::Immersion::new(&vr, &gpu) {
                    Ok(im) => {
                        immersion = Some(im);
                        if !peeking {
                            room_view.peek();
                            immersion_room_view = true;
                        }
                    }
                    Err(e) => {
                        warn!("full immersion: {e:#}");
                        immersion_failed = Some(format!("{e:#}"));
                    }
                }
            } else if !immersed && let Some(im) = immersion.take() {
                im.destroy(&vr, &gpu);
                if immersion_room_view {
                    room_view.unpeek();
                    immersion_room_view = false;
                }
            }
            if outing.shows_room() != opened {
                opened = outing.shows_room();
                if let Some(im) = immersion.as_mut() {
                    info!(
                        "full immersion: {}",
                        if opened {
                            "outside the play space, showing the room"
                        } else {
                            "back in the play space"
                        }
                    );
                    if opened {
                        im.open(&vr);
                    }
                }
            }
            // turning the view: only while it's there to see
            if orienting && (immersion.is_none() || opened || screens_away) {
                orienting = false;
                orient_drag = None;
                if let Some(im) = immersion.as_ref() {
                    im.set_grabbable(&vr, false);
                }
            }
            if orienting && let Some(im) = immersion.as_ref() {
                let name = crate::immersion::look_name(layouts.look).to_string();
                let now = layouts
                    .look_turns
                    .get(&name)
                    .copied()
                    .unwrap_or_else(|| im.turn_now(layouts.look));
                for g in im.grabs(&vr) {
                    match g {
                        crate::immersion::Grab::Down(dev) => {
                            orient_drag = vr.device_pose(dev).map(|c| (dev, laser_heading(&c), now));
                        }
                        crate::immersion::Grab::Up => {
                            if orient_drag.take().is_some() {
                                dirty_since.get_or_insert(Instant::now());
                            }
                        }
                        // pushed right: the view goes right
                        crate::immersion::Grab::Stick(x) if orient_drag.is_none() => {
                            let t = layouts.look_turns.get(&name).copied().unwrap_or(now);
                            layouts.look_turns.insert(name.clone(), t - x * STICK_VIEW_TURN);
                            dirty_since.get_or_insert(Instant::now());
                        }
                        crate::immersion::Grab::Stick(_) => {}
                    }
                }
                // held: what was under the laser stays under it
                if let Some((dev, h0, t0)) = orient_drag
                    && let Some(c) = vr.device_pose(dev)
                {
                    let tau = std::f32::consts::TAU;
                    let d = (h0 - laser_heading(&c) + std::f32::consts::PI).rem_euclid(tau)
                        - std::f32::consts::PI;
                    layouts.look_turns.insert(name, t0 + d / tau);
                }
            }
            if !opened && let Some(im) = immersion.as_mut() {
                let places: Vec<_> = if zones_on {
                    zones.iter().map(|z| z.place).collect()
                } else {
                    Vec::new()
                };
                if let Err(e) =
                    im.tick(
                        &vr,
                        &gpu,
                        &places,
                        layouts.look,
                        layouts
                            .look_turns
                            .get(crate::immersion::look_name(layouts.look))
                            .copied(),
                    )
                {
                    warn!("full immersion: {e:#}");
                    immersion_failed = Some(format!("{e:#}"));
                    if let Some(im) = immersion.take() {
                        im.destroy(&vr, &gpu);
                    }
                    if immersion_room_view {
                        room_view.unpeek();
                        immersion_room_view = false;
                    }
                }
            }
            marks.push(("immersion", Instant::now()));
            // Looking at a zone for a moment turns Room View on; looking away for a moment
            // turns it off (only if a peek turned it on). The dashboard being open doesn't
            // matter: on the Frame it's open whenever you use desktop windows.
            let looking = zones_on
                && immersion.is_none()
                && !zones.is_empty()
                && vr.hmd_pose().is_some_and(|h| {
                    let (eye, dir) = peek::gaze(&h);
                    zones
                        .iter()
                        .any(|z| peek::looks_at(eye, dir, &z.place, peek::GAZE_MARGIN_M))
                });
            if looking != look_since.is_some() {
                info!(
                    "peek: {}",
                    if looking {
                        "looking at a zone"
                    } else {
                        "looked away"
                    }
                );
            }
            if looking {
                away_since = None;
                let t = *look_since.get_or_insert(Instant::now());
                if !peeking && t.elapsed() >= Duration::from_millis(300) {
                    room_view.peek();
                    peeking = true;
                }
            } else {
                look_since = None;
                if peeking {
                    let t = *away_since.get_or_insert(Instant::now());
                    if t.elapsed() >= Duration::from_millis(600) {
                        room_view.unpeek();
                        peeking = false;
                        away_since = None;
                    }
                }
            }
            if !screens.is_empty() && !hidden && !screens_away && !orienting && focus.due() {
                let places: Vec<_> = screens.iter().map(|s| (s.info.id, s.place)).collect();
                if let Some(display) = focus.update(&vr, &places) {
                    let _ = ctl.send(ClientMsg::Gaze {
                        display,
                        x: 0.5,
                        y: 0.5,
                    });
                }
            }
            marks.push(("gaze", Instant::now()));
            // The menu panel.
            let mut want_connect = false;
            let mut want_disconnect: Option<&str> = None;
            // a session picked on the Mac: like tapping it in the menu
            match mac_pick.take() {
                Some(Some(i)) if (i as usize) < layouts.sessions.len() => {
                    let i = i as usize;
                    info!("Mac menu: session {:?}", layouts.sessions[i].name);
                    sel_session = Some(i);
                    want_connect |= conn != Conn::Idle && layouts.active != Some(i);
                }
                Some(None) => {
                    info!("Mac menu: new session");
                    sel_session = None;
                    want_connect |= conn != Conn::Idle;
                }
                _ => {}
            }
            // the panel comes and goes with Full immersion
            let immersed_now = immersion.is_some() && !screens_away;
            if immersed_now && panel.is_none() {
                match Menu::new_panel(&vr, &menu) {
                    Ok(p) => panel = Some(p),
                    Err(e) => warn!("immersion panel: {e:#}"),
                }
            } else if !immersed_now
                && let Some(p) = panel.take()
            {
                p.destroy(&vr);
            }
            let mut menu_events = menu.handle(&vr);
            if let Some(p) = panel.as_mut() {
                menu_events.extend(p.handle(&vr));
            }
            for ev in menu_events {
                match ev {
                    // (out of the play space it's only there for now)
                    MenuEvent::MoveAllGrab(dev) => {
                        if let Some(c) = vr.device_pose(dev) {
                            let (_, yaw) = layout::viewer(vr.hmd_pose().as_ref());
                            group = Some(GroupDrag {
                                device: dev,
                                c0: [c.m[0][3], c.m[1][3], c.m[2][3]],
                                yaw0: controller_yaw(&c),
                                start: screens.iter().map(|s| (s.key.clone(), s.place)).collect(),
                                zones0: zones.iter().map(|z| z.place).collect(),
                                menu0: menu.place,
                                nudge: [0.0; 3],
                                stick: false,
                                facing: [yaw.sin(), yaw.cos()],
                                t0: Instant::now(),
                                moved: false,
                            });
                        }
                    }
                    MenuEvent::MoveAllRelease => {
                        if let Some(g) = group.take()
                            && g.moved
                        {
                            for s in &screens {
                                layouts.screens.insert(s.key.clone(), s.place);
                            }
                            for (l, z) in layouts.zones.iter_mut().zip(&zones) {
                                *l = z.place;
                            }
                            if left.is_none() {
                                layouts.menu = Some(menu.place);
                            }
                            dirty_since.get_or_insert(Instant::now());
                            info!("everything moved together (menu's Move all)");
                        }
                    }
                    MenuEvent::Moved if left.is_some() => {}
                    MenuEvent::Moved => {
                        layouts.menu = Some(menu.place);
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::Header) => {}
                    MenuEvent::Tap(Hit::Settings) => settings_page = true,
                    // the play areas page is under settings: back goes there
                    MenuEvent::Tap(Hit::Back) if areas_page => {
                        areas_page = false;
                        confirm_area = None;
                        settings_page = true;
                    }
                    MenuEvent::Tap(Hit::Back) => {
                        sessions_page = false;
                        settings_page = false;
                        presets_page = false;
                        peek_page = false;
                    }
                    MenuEvent::Tap(Hit::AreasPage) => {
                        settings_page = false;
                        areas_page = true;
                        area_note = None;
                        areas = area_files.as_ref().map(|f| f.list()).unwrap_or_default();
                        areas_read = Instant::now();
                        menu_focus = Instant::now() + Duration::from_secs(2); // unfold it
                    }
                    MenuEvent::Tap(Hit::ForgetArea(id)) => confirm_area = Some(id),
                    MenuEvent::Tap(Hit::KeepArea) => confirm_area = None,
                    MenuEvent::Tap(Hit::ConfirmForget(id)) => {
                        confirm_area = None;
                        let here = layouts.here.as_ref().map(|h| h.id);
                        let done = match &area_files {
                            _ if here == Some(id) => {
                                Err(anyhow::anyhow!("you're in it: go to another one first"))
                            }
                            Some(f) => f.forget(id),
                            None => Err(anyhow::anyhow!("no home folder")),
                        };
                        match done {
                            Ok(()) => {
                                info!("play area {id} removed (backed up first)");
                                // the session starred in it loses its star (kept, to put back)
                                area_stars.clear();
                                while let Some(i) = layouts.starred_in(id) {
                                    if let Some(l) = layouts.sessions[i].space.clone() {
                                        area_stars.push((layouts.sessions[i].name.clone(), l));
                                    }
                                    layouts.unstar(i);
                                }
                                dirty_since.get_or_insert(Instant::now());
                                area_note = Some(
                                    "Removed. SteamVR takes up to a minute to let go of it."
                                        .into(),
                                );
                            }
                            Err(e) => {
                                warn!("removing play area {id}: {e:#}");
                                area_note = Some(format!("Couldn't remove it: {e}."));
                            }
                        }
                        areas = area_files.as_ref().map(|f| f.list()).unwrap_or_default();
                        areas_read = Instant::now();
                    }
                    MenuEvent::Tap(Hit::PutBackArea) => {
                        match area_files.as_ref().map(|f| f.put_back()) {
                            Some(Ok(id)) => {
                                info!("play area {id} put back");
                                for (name, link) in area_stars.drain(..) {
                                    if let Some(i) =
                                        layouts.sessions.iter().position(|s| s.name == name)
                                        && layouts.sessions[i].space.is_none()
                                        && layouts.starred_in(id).is_none()
                                    {
                                        layouts.sessions[i].space = Some(link);
                                    }
                                }
                                dirty_since.get_or_insert(Instant::now());
                                area_note = Some(
                                    "Put back. If SteamVR has dropped its map of the room by \
                                     now, it asks you to set the play area up again."
                                        .into(),
                                );
                            }
                            Some(Err(e)) => area_note = Some(format!("Couldn't put it back: {e}.")),
                            None => {}
                        }
                        areas = area_files.as_ref().map(|f| f.list()).unwrap_or_default();
                        areas_read = Instant::now();
                    }
                    MenuEvent::Tap(Hit::Orient) => {
                        if let Some(im) = immersion.as_ref() {
                            orienting = true;
                            orient_drag = None;
                            im.set_grabbable(&vr, true);
                            info!("turning the immersion view");
                        }
                    }
                    MenuEvent::Tap(Hit::OrientDone) => {
                        orienting = false;
                        orient_drag = None;
                        if let Some(im) = immersion.as_ref() {
                            im.set_grabbable(&vr, false);
                        }
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::OrientReset) => {
                        orient_drag = None;
                        layouts
                            .look_turns
                            .remove(crate::immersion::look_name(layouts.look));
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::MenuFade) => {
                        layouts.menu_fade = !layouts.menu_fade;
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::Look(i)) => {
                        layouts.look = i;
                        outing.immerse();
                        if !layouts.immersion && matches!(conn, Conn::Connected(_)) {
                            layouts.immersion = true;
                            immersion_failed = None;
                        }
                        info!("immersion look: {}", crate::immersion::look_name(i));
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::LookTab(t)) => look_tab = Some(t),
                    MenuEvent::Tap(Hit::PeekPage) => {
                        peek_page = true;
                        (sessions_page, settings_page, presets_page) = (false, false, false);
                        (areas_page, confirm_area) = (false, None);
                        menu_focus = Instant::now() + Duration::from_secs(2); // unfold it
                    }
                    // (part of the session: connect first)
                    MenuEvent::Tap(Hit::ImmersionToggle)
                        if !matches!(conn, Conn::Connected(_)) => {}
                    MenuEvent::Tap(Hit::ImmersionToggle) => {
                        layouts.immersion = !layouts.immersion;
                        if layouts.immersion {
                            look_tab = None; // the panel opens on the look's own tab
                            immersion_failed = None; // try again
                            outing.immerse(); // also out of the play space
                        }
                        info!("full immersion {}", if layouts.immersion { "on" } else { "off" });
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::PeekToggle) => {
                        layouts.peek = !layouts.peek;
                        info!("peek zones {}", if layouts.peek { "on" } else { "off" });
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::ManageZones) => {
                        managing = !managing;
                        if managing {
                            layouts.peek = true;
                        }
                        info!("manage zones {}", if managing { "on" } else { "off" });
                    }
                    MenuEvent::Tap(Hit::AddZone) => {
                        managing = true; // place the new one
                        // zones belong to a session: start one if there's none yet
                        if layouts.active.is_none() {
                            let i = layouts.new_session();
                            sel_session = Some(i);
                        }
                        let p = peek::new_zone(vr.hmd_pose().as_ref(), layouts.zones.len());
                        layouts.zones.push(p);
                        layouts.peek = true;
                        if zones_for == Some(layouts.active) {
                            zone_serial += 1;
                            match Zone::new(&vr, zone_serial, p) {
                                Ok(z) => zones.push(z),
                                Err(e) => warn!("peek zone: {e:#}"),
                            }
                        }
                        info!("peek zone added ({} now)", layouts.zones.len());
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::ZonesToMe) => {
                        let hmd = vr.hmd_pose();
                        for (i, z) in zones.iter_mut().enumerate() {
                            z.set_place(&vr, peek::new_zone(hmd.as_ref(), i));
                            if let Some(l) = layouts.zones.get_mut(i) {
                                *l = z.place;
                            }
                        }
                        info!("peek zones brought to you");
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::Presets) => presets_page = true,
                    MenuEvent::Tap(Hit::Preset(i)) => {
                        layouts.preset = layout::Preset::ALL.get(i).copied();
                        layouts.last_preset = layouts.preset.or(layouts.last_preset);
                        info!("preset: {:?}", layouts.preset);
                        arrange = true;
                    }
                    MenuEvent::Tap(Hit::PresetOff) => {
                        layouts.preset = None;
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(
                        h @ (Hit::Mirror
                        | Hit::VirtualMinus
                        | Hit::VirtualPlus
                        | Hit::Resolution
                        | Hit::Quality),
                    ) => {
                        // the Mac's settings: it restarts the stream with them, and the menu
                        // shows the change straight away
                        if let Some(m) = &mut mac_settings {
                            let change = match h {
                                Hit::Mirror => {
                                    m.mirror = !m.mirror;
                                    proto::SettingChange::Mirror(m.mirror)
                                }
                                Hit::VirtualMinus => {
                                    m.virtual_count = m.virtual_count.saturating_sub(1);
                                    proto::SettingChange::VirtualCount(m.virtual_count)
                                }
                                Hit::VirtualPlus => {
                                    m.virtual_count = (m.virtual_count + 1).min(m.max_virtual);
                                    proto::SettingChange::VirtualCount(m.virtual_count)
                                }
                                Hit::Resolution => {
                                    m.resolution =
                                        (m.resolution + 1) % m.resolutions.len().max(1) as u32;
                                    proto::SettingChange::Resolution(m.resolution)
                                }
                                _ => {
                                    m.quality = (m.quality + 1) % m.qualities.len().max(1) as u32;
                                    proto::SettingChange::Quality(m.quality)
                                }
                            };
                            info!("Mac setting: {change:?}");
                            let _ = ctl.send(ClientMsg::ChangeSetting(change));
                        }
                    }
                    MenuEvent::Tap(Hit::Bars) => {
                        layouts.bars_pinned = !layouts.bars_pinned;
                        for s in screens.iter_mut() {
                            s.pinned = layouts.bars_pinned;
                            s.upload_bar_if(&vr, true);
                        }
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::Theme) => {
                        layouts.theme = match layouts.theme.as_str() {
                            "auto" => "light",
                            "light" => "dark",
                            _ => "auto",
                        }
                        .into();
                        theme_checked = Instant::now() - Duration::from_secs(60);
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::Update) => updater.tapped(),
                    MenuEvent::Tap(Hit::Autostart) => {
                        let on = !autostart.unwrap_or(true);
                        set_autostart(on);
                        autostart = autostart_enabled();
                    }
                    MenuEvent::Tap(Hit::Host(h)) => {
                        let switch = conn != Conn::Idle && sel_host.as_deref() != Some(&h);
                        sel_host = Some(h);
                        open_starred = false;
                        want_connect |= switch;
                    }
                    MenuEvent::Tap(Hit::SessionsPage) => {
                        sessions_page = true;
                        menu_focus = Instant::now() + Duration::from_secs(2); // unfold it
                    }
                    MenuEvent::Tap(Hit::Session(i)) => {
                        sessions_page = false;
                        open_starred = false;
                        outing.bring_screens();
                        sel_session = Some(i);
                        want_connect |= conn != Conn::Idle && layouts.active != Some(i);
                    }
                    MenuEvent::Tap(Hit::NewSession) => {
                        sessions_page = false;
                        open_starred = false;
                        outing.bring_screens();
                        sel_session = None;
                        want_connect |= conn != Conn::Idle;
                    }
                    // (it belongs to a play space: the warning first)
                    MenuEvent::Tap(Hit::Delete(i))
                        if layouts.sessions.get(i).is_some_and(|s| s.space.is_some()) =>
                    {
                        confirm_delete = Some(i);
                    }
                    MenuEvent::Tap(Hit::KeepSession) => confirm_delete = None,
                    MenuEvent::Tap(Hit::Delete(i) | Hit::ConfirmDelete(i)) => {
                        let sure = confirm_delete == Some(i)
                            || armed_delete
                                .is_some_and(|(a, t)| a == i && t.elapsed() < REMOVE_CONFIRM);
                        // (not the one in use: the Mac's menu may have just opened it)
                        let in_use = conn != Conn::Idle && layouts.active == Some(i);
                        confirm_delete = None;
                        if i >= layouts.sessions.len() || in_use {
                            continue;
                        }
                        if sure {
                            info!("session {:?} deleted", layouts.sessions[i].name);
                            layouts.delete_session(i);
                            confirm_star = None;
                            if sel_session == Some(i) {
                                open_starred = false;
                            }
                            sel_session = match sel_session {
                                Some(s) if s == i => None,
                                Some(s) if s > i => Some(s - 1),
                                s => s,
                            };
                            armed_delete = None;
                            dirty_since.get_or_insert(Instant::now());
                        } else {
                            armed_delete = Some((i, Instant::now()));
                        }
                    }
                    MenuEvent::Tap(Hit::KeepStar) => confirm_star = None,
                    // starring needs a play space you're inside
                    MenuEvent::Tap(Hit::Star(i))
                        if layouts.sessions.get(i).is_some_and(|s| s.space.is_none())
                            && (layouts.here.is_none() || outing.out) => {}
                    // the space has a session already: ask before moving its star
                    MenuEvent::Tap(Hit::Star(i))
                        if layouts.sessions.get(i).is_some_and(|s| s.space.is_none())
                            && layouts
                                .here
                                .as_ref()
                                .and_then(|h| layouts.starred_in(h.id))
                                .is_some_and(|o| o != i) =>
                    {
                        confirm_star = Some(i);
                    }
                    MenuEvent::Tap(Hit::Star(i) | Hit::ConfirmStar(i))
                        if i < layouts.sessions.len() =>
                    {
                        confirm_star = None;
                        let name = layouts.sessions[i].name.clone();
                        let linked = layouts.sessions[i].space.as_ref().map(|l| l.n);
                        let note = if let Some(n) = linked {
                            layouts.unstar(i);
                            format!("“{name}” no longer opens in play space {n}.")
                        } else if let Some(h) = layouts.here.clone() {
                            if layouts.active == Some(i) {
                                // as it is now, also screens never moved from their first place
                                for s in &screens {
                                    layouts.screens.insert(s.key.clone(), s.place);
                                }
                                if !screens.is_empty() {
                                    layouts.menu = Some(left.map_or(menu.place, |l| l.1));
                                }
                            }
                            let before = layouts
                                .starred_in(h.id)
                                .map(|b| layouts.sessions[b].name.clone());
                            layouts.star(i);
                            match before {
                                Some(b) => format!("“{name}” opens here now, instead of “{b}”."),
                                None => format!("“{name}” opens whenever you enter this space."),
                            }
                        } else {
                            "SteamVR doesn't recognise a play space here. Look around for a \
                             moment, or set one up in SteamVR, then tap the star again."
                                .into()
                        };
                        info!("star: {note}");
                        space_note = Some((note, Instant::now()));
                        dirty_since.get_or_insert(Instant::now());
                    }
                    MenuEvent::Tap(Hit::Star(_) | Hit::ConfirmStar(_)) => {}
                    MenuEvent::Tap(Hit::Rename(i)) => {
                        typing = layouts.sessions.get(i).map(|s| Typing::new(i, &s.name));
                    }
                    MenuEvent::Tap(Hit::CancelRename) => typing = None,
                    MenuEvent::Tap(Hit::SaveName) => {
                        if let Some((t, name)) = typing.as_ref().and_then(|t| Some((t, t.name()?)))
                        {
                            if let Some(s) = layouts.sessions.get_mut(t.session) {
                                info!("session {:?} renamed {name:?}", s.name);
                                s.name = name;
                                dirty_since.get_or_insert(Instant::now());
                            }
                            typing = None;
                        }
                    }
                    MenuEvent::Tap(
                        h @ (Hit::Key(_) | Hit::Shift | Hit::Backspace | Hit::ClearName),
                    ) => {
                        if let Some(t) = typing.as_mut() {
                            match h {
                                Hit::Key(c) => t.key(c),
                                Hit::Shift => t.shift = !t.shift,
                                Hit::Backspace => t.delete(),
                                _ => t.clear(),
                            }
                        }
                    }
                    MenuEvent::Tap(Hit::Recenter) => bring = true,
                    // (held, not tapped: see MoveAllGrab)
                    MenuEvent::Tap(Hit::MoveAll) => {}
                    MenuEvent::Tap(Hit::Arrange) => reset_all = true,
                    MenuEvent::Tap(Hit::Close) => {
                        info!("closed from the menu");
                        return Ok(());
                    }
                    MenuEvent::Tap(Hit::Main) => {
                        away.forget(); // by hand: it doesn't reconnect by itself
                        open_starred = false;
                        hands_off = conn != Conn::Idle;
                        if conn == Conn::Idle {
                            outing.bring_screens();
                            want_connect = true;
                        } else {
                            want_disconnect = Some("menu");
                        }
                    }
                    MenuEvent::Tap(Hit::RemovedToggle) => {
                        layouts.off_when_removed = !layouts.off_when_removed;
                        away.forget();
                        info!("off when taken off: {}", layouts.off_when_removed);
                        dirty_since.get_or_insert(Instant::now());
                    }
                }
            }
            marks.push(("menu-input", Instant::now()));
            // The headset taken off for a while: disconnect (the Mac gets its windows and
            // screens back); put on again: reconnect.
            if layouts.off_when_removed && worn_checked.elapsed() >= Duration::from_millis(500) {
                worn_checked = Instant::now();
                let worn = crate::away::worn(vr.hmd_activity());
                if worn != last_worn {
                    info!("headset worn: {worn:?}");
                    last_worn = worn;
                }
                match away.update(worn, conn != Conn::Idle, Instant::now()) {
                    Some(crate::away::Change::Away) => want_disconnect = Some("headset taken off"),
                    Some(crate::away::Change::Back) => {
                        info!("headset on again: reconnecting");
                        want_connect = true;
                    }
                    None => {}
                }
            }
            // Entered a starred session's play space: open it (on the Mac used last), once the
            // headset is worn and the Mac is found.
            if open_starred && hands_off && conn == Conn::Idle {
                open_starred = false; // only picked: you disconnected yourself
            }
            if open_starred
                && want_disconnect.is_none()
                && crate::away::worn(vr.hmd_activity()) != Some(false)
                && match &sel_host {
                    Some(h) => hosts.iter().any(|(n, _)| n == h),
                    None => !hosts.is_empty(),
                }
            {
                open_starred = false;
                want_connect = true;
                // (tucked away in the other space: the icon is out of reach there)
                if hidden && layouts.active != sel_session {
                    hidden = false;
                    layouts.hidden = false;
                    vr.hide(stash);
                }
            }
            if let Some(why) = want_disconnect.take()
                && conn != Conn::Idle
            {
                info!("disconnecting ({why})");
                let _ = cmds.send(NetCmd::Disconnect);
                conn = Conn::Idle;
                mac_settings = None;
                pending_layout = None;
                for s in screens.drain(..) {
                    s.destroy(&vr, &gpu);
                }
                if hidden {
                    hidden = false;
                    layouts.hidden = false;
                    vr.hide(stash);
                }
                layouts.save();
            }
            if hosts.is_empty()
                && !remembered
                && started.elapsed() > Duration::from_secs(4)
                && let (Some(n), Some(a)) = (layouts.last_host.clone(), layouts.last_addr)
            {
                info!("network discovery hasn't found a Mac yet: trying {n} at {a}, where it was last");
                remembered = true;
                hosts = vec![(n, a)];
            }
            if want_connect {
                let pick = hosts
                    .iter()
                    .find(|(n, _)| sel_host.as_deref() == Some(n))
                    .or(hosts.first())
                    .cloned();
                if let Some((name, addr)) = pick {
                    let i = match sel_session {
                        Some(i) => {
                            layouts.activate(i);
                            i
                        }
                        None => layouts.new_session(),
                    };
                    sel_session = Some(i);
                    sel_host = Some(name.clone());
                    layouts.last_addr = Some(addr);
                    hands_off = false;
                    // it belongs to another play space than the one you're in
                    place_around = layouts.adrift() && layouts.here.is_some();
                    // the menu goes where it was placed for this session (in front of you when
                    // the session is arranged around you; out of the play space, that's where
                    // it goes once you're back)
                    let to = if place_around {
                        Some(Menu::default_place(vr.hmd_pose().as_ref()))
                    } else {
                        layouts.sessions[i].menu
                    };
                    if let Some(p) = to {
                        match left.as_mut() {
                            Some(l) => l.1 = p,
                            None => {
                                menu.place = p;
                                menu_placed = true;
                                let _ = vr.set_transform(menu.overlay, &menu.place.transform());
                            }
                        }
                    }
                    let sess = &layouts.sessions[i];
                    pending_layout = sess
                        .slots
                        .clone()
                        .map(|sl| (sl, sess.portrait.clone(), Instant::now()));
                    info!("connecting to {name} with {:?}", sess.name);
                    for s in screens.drain(..) {
                        s.destroy(&vr, &gpu);
                    }
                    layouts.save();
                    let _ = cmds.send(NetCmd::Connect(addr, name.clone()));
                    conn = Conn::Connecting(name);
                }
            }
            // the session list, for the Mac's menu
            if matches!(conn, Conn::Connected(_)) {
                let now = (
                    layouts
                        .sessions
                        .iter()
                        .map(|s| s.name.clone())
                        .collect::<Vec<_>>(),
                    layouts.active.map(|a| a as u32),
                );
                if sent_sessions.as_ref() != Some(&now) {
                    let _ = ctl.send(ClientMsg::Sessions {
                        names: now.0.clone(),
                        active: now.1,
                    });
                    sent_sessions = Some(now);
                }
            }
            let now_s = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            marks.push(("connection", Instant::now()));
            // light or dark: the setting, else the Mac's, else the headset's, else the clock
            if theme_checked.elapsed() > Duration::from_secs(1) {
                theme_checked = Instant::now();
                let dark = match layouts.theme.as_str() {
                    "light" => false,
                    "dark" => true,
                    _ => mac_dark
                        .or_else(|| headset_pref(&headset_look))
                        .unwrap_or_else(night),
                };
                if dark != crate::art::dark() {
                    info!("theme: {}", if dark { "dark" } else { "light" });
                    crate::art::set_dark(dark);
                    for s in screens.iter_mut() {
                        s.retheme(&vr);
                    }
                    for z in zones.iter_mut() {
                        z.retheme(&vr);
                    }
                }
            }
            if vr.is_hover_target(menu.overlay) || menu.dragging() {
                menu_focus = menu_focus.max(Instant::now());
            }
            collapsed = Instant::now() > menu_focus + Duration::from_millis(900);
            if bat_checked.elapsed() > Duration::from_secs(30) {
                bat_checked = Instant::now();
                bat = battery();
            }
            marks.push(("theme+battery", Instant::now()));
            if areas_page && areas_read.elapsed() > Duration::from_secs(3) {
                areas = area_files.as_ref().map(|f| f.list()).unwrap_or_default();
                areas_read = Instant::now();
            }
            let update_state = updater.state();
            let view = View {
                peek_page,
                peek: layouts.peek,
                zones: layouts.zones.len(),
                peek_problem: room_view.problem(),
                update: update_state.label(),
                update_ready: matches!(update_state, crate::update::State::Available(_)),
                off_when_removed: layouts.off_when_removed,
                zone_windows: false,
                managing,
                immersion: layouts.immersion,
                look: layouts.look,
                look_tab: look_tab.unwrap_or_else(|| crate::immersion::look_tab(layouts.look)),
                immersion_status: immersion.as_ref().and_then(|im| im.status()),
                immersion_problem: immersion_failed.clone(),
                window_problem: None,
                battery: bat,
                hosts: hosts.iter().map(|h| h.0.clone()).collect(),
                host: sel_host
                    .clone()
                    .filter(|h| hosts.iter().any(|x| &x.0 == h))
                    .or_else(|| hosts.first().map(|h| h.0.clone())),
                sessions: layouts
                    .recent()
                    .into_iter()
                    .map(|i| {
                        let s = &layouts.sessions[i];
                        SessionRow {
                            i,
                            name: s.name.clone(),
                            detail: when(now_s, s.last_used),
                            star: match (&s.space, &layouts.here) {
                                (None, _) => Star::None,
                                (Some(l), Some(h)) if l.space.id == h.id => Star::Here(l.n),
                                (Some(l), _) => Star::Elsewhere(l.n),
                            },
                        }
                    })
                    .collect(),
                sessions_page,
                in_space: layouts.here.is_some() && !outing.out,
                starred_here: layouts.here.as_ref().and_then(|h| layouts.starred_in(h.id)),
                star_tip: match menu.hovered() {
                    Some(Hit::Star(i)) if vr.is_hover_target(menu.overlay) => Some(*i),
                    _ => None,
                },
                confirm_star,
                space: match &layouts.here {
                    Some(h) => match layouts
                        .starred_in(h.id)
                        .and_then(|i| layouts.sessions[i].space.as_ref())
                    {
                        Some(l) => format!("In play space {}", l.n),
                        None => "In a new play space".into(),
                    },
                    None => "No play space".into(),
                },
                space_note: space_note
                    .as_ref()
                    .filter(|(_, t)| t.elapsed() < NOTE_FOR)
                    .map(|(n, _)| n.clone()),
                confirm_delete,
                typing: typing.clone(),
                session: sel_session,
                active: layouts.active,
                conn: conn.clone(),
                collapsed,
                armed_delete: armed_delete
                    .filter(|(_, t)| t.elapsed() < REMOVE_CONFIRM)
                    .map(|(i, _)| i),
                settings: settings_page,
                presets: presets_page,
                preset: layouts
                    .preset
                    .and_then(|p| layout::Preset::ALL.iter().position(|q| *q == p)),
                mac: mac_settings.clone(),
                bars_pinned: layouts.bars_pinned,
                menu_fade: layouts.menu_fade,
                orienting,
                look_turned: layouts
                    .look_turns
                    .contains_key(crate::immersion::look_name(layouts.look)),
                areas_page,
                areas: areas
                    .iter()
                    .map(|a| {
                        let star = layouts.starred_in(a.id).map(|i| &layouts.sessions[i]);
                        let n = star.and_then(|s| s.space.as_ref()).map(|l| l.n);
                        crate::menu::AreaRow {
                            id: a.id,
                            name: match n {
                                Some(n) => format!("Play space {n}"),
                                None => format!("Set up {}", a.when()),
                            },
                            detail: match star {
                                Some(s) => format!("“{}” · {}", s.name, a.size_text()),
                                None => format!("{} · no session", a.size_text()),
                            },
                            session: star.map(|s| s.name.clone()),
                            here: layouts.here.as_ref().is_some_and(|h| h.id == a.id),
                        }
                    })
                    .collect(),
                confirm_area,
                area_removed: areas_page
                    && area_files.as_ref().and_then(|f| f.removed()).is_some(),
                area_note: area_note.clone(),
                autostart,
                dark: crate::art::dark(),
                headset_only,
                theme: match layouts.theme.as_str() {
                    "light" => "Light".into(),
                    "dark" => "Dark".into(),
                    _ => format!(
                        "Auto ({})",
                        if crate::art::dark() { "dark" } else { "light" }
                    ),
                },
            };
            marks.push(("view", Instant::now()));
            menu.update(&vr, &view);
            if let Some(p) = panel.as_mut() {
                p.update(&vr, &view);
                p.follow(&vr, &menu);
            }
            marks.push(("menu-draw", Instant::now()));
            let busy = menu.dragging()
                || group.is_some()
                || icon_drag.is_some()
                || zones.iter().any(Zone::dragging)
                || screens
                    .iter()
                    .any(|s| s.drag.is_some() || s.group_device.is_some());
            let on_menu = vr.is_hover_target(menu.overlay)
                || panel.as_ref().is_some_and(|p| vr.is_hover_target(p.overlay));
            menu.fade(&vr, layouts.menu_fade, on_menu, frame_dt);
            if let Some(p) = panel.as_mut() {
                p.fade(&vr, layouts.menu_fade, on_menu, frame_dt);
            }
            let on_ours = vr.is_hover_target(menu.overlay)
                || panel.as_ref().is_some_and(|p| vr.is_hover_target(p.overlay))
                || vr.is_hover_target(stash)
                || zones.iter().any(|z| z.hovered(&vr))
                || screens
                    .iter()
                    .any(|s| vr.is_hover_target(s.overlay) || vr.is_hover_target(s.bar));
            if on_ours || busy {
                lively = Instant::now();
            }
            if MENU_TO_ME.swap(false, std::sync::atomic::Ordering::Relaxed) {
                info!("dashboard entry: menu brought to you");
                menu_placed = false;
                menu_focus = Instant::now() + Duration::from_secs(2);
            }
            if !menu_placed && let Some(h) = vr.hmd_pose() {
                menu_placed = true;
                menu.place = Menu::default_place(Some(&h));
                let _ = vr.set_transform(menu.overlay, &menu.place.transform());
            }
            if reset_all {
                // The screens back to the preset (the one set, else the last one picked), the
                // main screen straight ahead; the peek zones and the menu in front of you.
                let p = layouts
                    .preset
                    .or(layouts.last_preset)
                    .unwrap_or(layout::Preset::Wrap);
                layouts.preset = Some(p);
                layouts.last_preset = Some(p);
                bring = true; // also brings tucked-away screens back
                let hmd = vr.hmd_pose();
                for (i, z) in zones.iter_mut().enumerate() {
                    z.set_place(&vr, peek::new_zone(hmd.as_ref(), i));
                    if let Some(l) = layouts.zones.get_mut(i) {
                        *l = z.place;
                    }
                }
                menu.place = Menu::default_place(hmd.as_ref());
                let _ = vr.set_transform(menu.overlay, &menu.place.transform());
                layouts.menu = Some(left.map_or(menu.place, |l| l.1));
                dirty_since.get_or_insert(Instant::now());
                info!("everything arranged around you ({p:?})");
            }
            if bring {
                bring = false;
                outing.bring_screens(); // also out of the play space
                // lost screens: all of them back in a row in front of you
                if hidden {
                    hidden = false;
                    layouts.hidden = false;
                    icon_drag = None;
                    vr.hide(stash);
                    for s in screens.iter_mut() {
                        s.set_hidden(&vr, false);
                    }
                }
                arrange = true;
                info!("screens brought to you");
            }
            // preset mode: moving a screen yourself means arranging by hand again; screens
            // coming or going re-arrange the rest
            if layouts.preset.is_some()
                && (group.is_some() || screens.iter().any(|s| s.drag.is_some() || s.nudged))
            {
                info!("screen moved by hand: preset off");
                layouts.preset = None;
            }
            for s in screens.iter_mut() {
                s.nudged = false;
            }
            if layouts.preset.is_some() && screens.len() != preset_count && !screens.is_empty() {
                arrange = true;
            }
            if arrange && let Some(preset) = layouts.preset {
                arrange = false;
                preset_count = screens.len();
                // the main screen first: the Mac's own display, then by number
                screens.sort_by_key(|s| display_number(&s.info).unwrap_or(0));
                let now: Vec<layout::Placement> = screens.iter().map(|s| s.place).collect();
                let hmd = vr.hmd_pose();
                for (s, p) in
                    screens
                        .iter_mut()
                        .zip(layout::arrange_preset(preset, hmd.as_ref(), &now, dist))
                {
                    s.place = p;
                    let _ = s.apply_placement(&vr);
                    layouts.screens.insert(s.key.clone(), p);
                }
                dirty_since.get_or_insert(Instant::now());
            }
            if arrange {
                // Keep the screens' current left-to-right order and sizes.
                let hmd = vr.hmd_pose();
                let (eye, fwd) = layout::viewer(hmd.as_ref());
                screens.sort_by(|a, b| {
                    layout::bearing(eye, fwd, b.place.pos).total_cmp(&layout::bearing(
                        eye,
                        fwd,
                        a.place.pos,
                    ))
                });
                let widths: Vec<f32> = screens.iter().map(|s| s.place.width_m).collect();
                let curves: Vec<f32> = screens.iter().map(|s| s.place.curvature).collect();
                for (s, p) in screens.iter_mut().zip(layout::arrange_row(
                    hmd.as_ref(),
                    &widths,
                    dist,
                    &curves,
                )) {
                    s.place = p;
                    let _ = s.apply_placement(&vr);
                    layouts.screens.insert(s.key.clone(), p);
                }
                dirty_since.get_or_insert(Instant::now());
            }
            marks.push(("arrange", Instant::now()));
            if dirty_since.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                layouts.save();
                dirty_since = None;
                // the screens moved: arrange the Mac's displays the same way
                send_arrangement(&screens, &vr, &ctl);
            }
            marks.push(("save", Instant::now()));
            // how long each pass works (not counting the wait for the network): a slow pass
            // holds up the next picture of every screen
            loop_ms.push(work_t.elapsed().as_secs_f32() * 1000.0);
            if work_t.elapsed() > Duration::from_millis(100) {
                let mut prev = work_t;
                let parts: Vec<String> = marks
                    .iter()
                    .map(|(name, t)| {
                        let ms = t.duration_since(prev).as_secs_f32() * 1000.0;
                        prev = *t;
                        format!("{name} {ms:.0}")
                    })
                    .filter(|p| !p.ends_with(" 0"))
                    .collect();
                warn!(
                    "slow pass: {:.0} ms ({})",
                    work_t.elapsed().as_secs_f32() * 1000.0,
                    parts.join(", ")
                );
            }
            if stat_t.elapsed() >= Duration::from_secs(10)
                && !screens.is_empty()
                && !loop_ms.is_empty()
            {
                loop_ms.sort_by(f32::total_cmp);
                let at = |q: f32| loop_ms[((loop_ms.len() - 1) as f32 * q) as usize];
                info!(
                    "{} screens, {:.1} frames/s shown; each pass {:.1} ms (p95 {:.1}, max {:.1})",
                    screens.len(),
                    shown as f32 / stat_t.elapsed().as_secs_f32(),
                    at(0.5),
                    at(0.95),
                    at(1.0)
                );
                (shown, stat_t) = (0, Instant::now());
                loop_ms.clear();
            } else if loop_ms.len() > 20_000 {
                loop_ms.clear();
            }
        }
    })();
    for s in screens.drain(..) {
        s.destroy(&vr, &gpu);
    }
    vr.destroy_overlay(stash);
    for z in zones.drain(..) {
        z.destroy(&vr);
    }
    if let Some(im) = immersion.take() {
        im.destroy(&vr, &gpu);
    }
    // a peek (or Full immersion) that turned Room View on turns it off again
    room_view.stop();
    layouts.menu = Some(left.map_or(menu.place, |l| l.1));
    menu.destroy(&vr);
    if let Some(p) = panel.take() {
        p.destroy(&vr);
    }
    if dirty_since.is_some() {
        layouts.save();
    }
    drop(ctl); // the network thread says goodbye to the Mac
    drop(vr);
    drop(gpu);
    result
}

/// Debug aid: write an RGBA frame as a binary PPM.
fn save_ppm(path: &str, w: u32, h: u32, rgba: &[u8]) -> Result<()> {
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.extend(
        rgba.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]]),
    );
    std::fs::write(path, out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn badge_images_draw() {
        for n in [None, Some(1), Some(7), Some(12)] {
            let img = super::badge_image(n);
            let c = ((super::BADGE_PX / 2 * super::BADGE_PX + 30) * 4) as usize;
            assert_eq!(img[c + 3], 255);
        }
        if let Ok(p) = std::env::var("BADGE_PPM") {
            let (w, n) = (super::BADGE_PX, 4u32);
            let mut out = format!("P6\n{} {w}\n255\n", w * n).into_bytes();
            let imgs: Vec<Vec<u8>> = [None, Some(1), Some(2), Some(3)]
                .into_iter()
                .map(super::badge_image)
                .collect();
            for y in 0..w {
                for img in &imgs {
                    for x in 0..w {
                        let o = ((y * w + x) * 4) as usize;
                        let a = img[o + 3] as u32;
                        out.extend(
                            [0, 1, 2]
                                .map(|k| ((img[o + k] as u32 * a + 120 * (255 - a)) / 255) as u8),
                        );
                    }
                }
            }
            std::fs::write(p, out).unwrap();
        }
    }

    #[test]
    fn bar_image_is_opaque_in_the_middle() {
        // preview only: BAR_DARK draws it dark (the theme is global, so not in normal runs)
        if std::env::var_os("BAR_DARK").is_some() {
            crate::art::set_dark(true);
        }
        let img = super::bar_image(true, std::env::var_os("BAR_ARMED").is_some());
        let (w, h) = super::BAR_PX;
        let mid = (((h / 2) * w + w / 4) * 4) as usize;
        assert_eq!(img[mid + 3], 255);
        assert_eq!(img[3], 0); // top-left corner is transparent
        if let Ok(p) = std::env::var("BAR_PPM") {
            let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
            for px in img.as_chunks::<4>().0 {
                let a = px[3] as u32;
                out.extend([0, 1, 2].map(|k| ((px[k] as u32 * a + 236 * (255 - a)) / 255) as u8));
            }
            std::fs::write(p, out).unwrap();
        }
    }
}
