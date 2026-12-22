//! The streaming host: advertises itself, waits for the Frame, then streams the main display
//! and the virtual displays to it, and injects the Frame's pointer input.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dispatch2::DispatchQueue;
use proto::{ClientMsg, DisplayInfo, DisplayKind, HostMsg};
use tracing::{info, warn};

use crate::capture::{self, Capture};
use crate::encode::{EncodedFrame, Encoder};
use crate::input::{self, Injector};
use crate::settings::{App, Connection, Settings};
use crate::virtual_display::VirtualDisplay;

/// Close code telling the Frame to reconnect at once (settings changed).
pub const CLOSE_RECONFIGURE: u32 = 1;

pub fn computer_name() -> String {
    std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Mac".into())
}

/// Run the host forever (on its own thread; the main thread runs the menu bar).
pub fn run(app: Arc<App>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async move {
        loop {
            if !app.settings().enabled {
                info!("turned off: not listening");
                app.set_status(|s| s.error = None);
                app.power.notified().await;
                continue;
            }
            if let Err(e) = serve(&app).await {
                warn!("host: {e:#}");
                app.set_status(|s| s.error = Some(format!("{e:#}")));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    });
}

async fn serve(app: &Arc<App>) -> Result<()> {
    let port = app.settings().port;
    let ep = net::server(SocketAddr::from(([0, 0, 0, 0], port)))?;
    let _mdns = advertise(port)
        .map_err(|e| warn!("Bonjour advertising failed: {e:#}"))
        .ok();
    info!("listening on UDP port {port} (QUIC); waiting for the Frame");
    app.set_status(|s| s.error = None);
    loop {
        let incoming = tokio::select! {
            i = ep.accept() => match i { Some(i) => i, None => break },
            _ = app.power.notified() => {
                if app.settings().enabled { continue }
                return Ok(()); // turned off: stop listening and advertising
            }
        };
        let conn = match incoming.await {
            Ok(c) => c,
            Err(e) => {
                warn!("handshake failed: {e}");
                continue;
            }
        };
        info!("Frame connected from {}", conn.remote_address());
        let r = session(app, conn).await;
        app.set_status(|s| {
            s.connection = Connection::Waiting;
            s.displays.clear();
            s.fps = 0.0;
            s.mbps = 0.0;
        });
        match r {
            Ok(()) => info!("session ended"),
            Err(e) => warn!("session ended: {e:#}"),
        }
        if !app.settings().enabled {
            return Ok(());
        }
    }
    Ok(())
}

/// Bonjour registration through the system's mDNSResponder (DNSServiceRegister in libSystem).
/// Kept alive for as long as the host listens.
pub struct Advertisement(*mut std::ffi::c_void);
unsafe impl Send for Advertisement {}

unsafe extern "C" {
    fn DNSServiceRegister(
        sd_ref: *mut *mut std::ffi::c_void,
        flags: u32,
        interface_index: u32,
        name: *const std::ffi::c_char,
        regtype: *const std::ffi::c_char,
        domain: *const std::ffi::c_char,
        host: *const std::ffi::c_char,
        port_be: u16,
        txt_len: u16,
        txt: *const std::ffi::c_void,
        callback: *const std::ffi::c_void,
        context: *mut std::ffi::c_void,
    ) -> i32;
    fn DNSServiceRefDeallocate(sd_ref: *mut std::ffi::c_void);
    fn DNSServiceSetDispatchQueue(
        sd_ref: *mut std::ffi::c_void,
        queue: *const std::ffi::c_void,
    ) -> i32;
}

unsafe extern "C" fn registered(
    _sd: *mut std::ffi::c_void,
    _flags: u32,
    err: i32,
    name: *const std::ffi::c_char,
    _regtype: *const std::ffi::c_char,
    _domain: *const std::ffi::c_char,
    _ctx: *mut std::ffi::c_void,
) {
    let name = if name.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    };
    match err {
        0 => info!("Bonjour: registered as \"{name}\""),
        -65570 => warn!(
            "Bonjour: blocked by macOS. Allow Frame Display under System Settings → Privacy & Security → Local Network"
        ),
        e => warn!("Bonjour registration failed ({e})"),
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) };
    }
}

fn advertise(port: u16) -> Result<Advertisement> {
    // TXT record: length-prefixed "key=value" strings.
    let kv = format!("version={}", proto::PROTOCOL_VERSION);
    let mut txt = vec![kv.len() as u8];
    txt.extend_from_slice(kv.as_bytes());
    let regtype = std::ffi::CString::new(
        proto::SERVICE_TYPE
            .trim_end_matches(".local.")
            .trim_end_matches('.'),
    )?;
    let mut sd = std::ptr::null_mut();
    // name = NULL: use the computer name (and follow renames).
    let err = unsafe {
        DNSServiceRegister(
            &mut sd,
            0,
            0,
            std::ptr::null(),
            regtype.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            port.to_be(),
            txt.len() as u16,
            txt.as_ptr().cast(),
            registered as *const std::ffi::c_void,
            std::ptr::null_mut(),
        )
    };
    if err != 0 {
        bail!("DNSServiceRegister failed ({err})");
    }
    // Deliver replies (and keep the registration alive) on a private serial queue.
    let queue = dispatch2::DispatchQueue::new("frame-display.bonjour", None);
    let err = unsafe {
        DNSServiceSetDispatchQueue(sd, (&*queue as *const dispatch2::DispatchQueue).cast())
    };
    std::mem::forget(queue);
    if err != 0 {
        warn!("DNSServiceSetDispatchQueue failed ({err})");
    }
    info!(
        "advertising \"{}\" via Bonjour ({})",
        computer_name(),
        proto::SERVICE_TYPE
    );
    Ok(Advertisement(sd))
}

/// A display being streamed.
struct Stream {
    info: DisplayInfo,
    cg_id: u32,
    /// Virtual display number, or None for the main display.
    slot: Option<u32>,
    encoder: Arc<Encoder>,
    _capture: Capture,
}

/// Virtual displays must be created and destroyed on the main thread.
struct MainThreadDisplays(Option<Vec<VirtualDisplay>>);

impl Drop for MainThreadDisplays {
    fn drop(&mut self) {
        if let Some(v) = self.0.take() {
            DispatchQueue::main().exec_async(move || drop(v));
        }
    }
}

fn create_virtual_displays(s: &Settings) -> Result<MainThreadDisplays> {
    let (slots, res, fps) = (s.slots(), s.resolution, s.fps);
    let portrait: Vec<bool> = slots.iter().map(|&n| s.is_portrait(n)).collect();
    let made: Arc<Mutex<Option<Result<Vec<VirtualDisplay>>>>> = Arc::default();
    let out = made.clone();
    DispatchQueue::main().exec_sync(move || {
        let r = slots
            .iter()
            .zip(portrait)
            .map(|(&slot, tall)| {
                let (w, h) = if tall {
                    (res.height, res.width)
                } else {
                    (res.width, res.height)
                };
                VirtualDisplay::create(
                    &format!("Frame Display {slot}"),
                    w,
                    h,
                    fps as f64,
                    res.hidpi,
                    0x1000 + slot - 1, // the serial number macOS remembers the arrangement by
                )
            })
            .collect();
        *out.lock().unwrap() = Some(r);
    });
    let r = made
        .lock()
        .unwrap()
        .take()
        .context("virtual display creation did not run")?;
    Ok(MainThreadDisplays(Some(r?)))
}

async fn session(app: &Arc<App>, conn: quinn::Connection) -> Result<()> {
    // A change made between sessions is already in `s`: drop its leftover restart request.
    let _ = tokio::time::timeout(Duration::ZERO, app.reconfigure.notified()).await;
    let s = app.settings();
    let (mut tx, mut rx) = conn.accept_bi().await.context("control stream")?;
    let hello: ClientMsg = net::recv_msg(&mut rx).await?;
    let device = match &hello {
        ClientMsg::Hello {
            version,
            device_name,
            ..
        } => {
            if *version != proto::PROTOCOL_VERSION {
                let why = format!(
                    "the headset app speaks protocol {version}, this Mac app {}: update both to the same release",
                    proto::PROTOCOL_VERSION
                );
                let _ = net::send_msg(&mut tx, &HostMsg::Error(why.clone())).await;
                bail!("{why}");
            }
            device_name.clone()
        }
        _ => bail!("expected Hello, got {hello:?}"),
    };
    // Without Screen Recording, every ScreenCaptureKit call shows macOS's permission
    // notification again, and the headset reconnects within a second of each failed session.
    // So check quietly first, and send an error: the headset then backs off (up to 5 s) and
    // shows why, and nothing touches ScreenCaptureKit until the app is reopened with it allowed.
    if !capture::screen_recording_allowed() {
        let why = capture::SCREEN_RECORDING_OFF;
        app.set_status(|st| st.error = Some(why.into()));
        let _ = net::send_msg(&mut tx, &HostMsg::Error(why.into())).await;
        bail!("{why}");
    }
    app.set_status(|st| {
        if st.error.as_deref() == Some(capture::SCREEN_RECORDING_OFF) {
            st.error = None;
        }
    });
    info!("client: {hello:?}");
    net::send_msg(
        &mut tx,
        &HostMsg::Welcome {
            version: proto::PROTOCOL_VERSION,
            host_name: computer_name(),
        },
    )
    .await?;
    net::send_msg(&mut tx, &HostMsg::Settings(app.settings().for_headset())).await?;
    let mut dark = mac_is_dark();
    net::send_msg(&mut tx, &HostMsg::Appearance { dark }).await?;
    app.set_status(|st| {
        st.connection = Connection::Connected {
            device: device.clone(),
            address: conn.remote_address().ip().to_string(),
        }
    });

    // Which displays to stream: main (mirror) and the virtual ones.
    let virtuals = create_virtual_displays(&s)?;
    // (display id, name, kind, pixel size, scale, virtual display slot)
    #[allow(clippy::type_complexity)]
    let mut targets: Vec<(u32, String, DisplayKind, (u32, u32), f32, Option<u32>)> = Vec::new();
    if s.mirror_main {
        let id = objc2_core_graphics::CGMainDisplayID();
        let px = capture::display_pixels(id)?;
        targets.push((id, "Mac display".into(), DisplayKind::Mirror, px, 2.0, None));
    }
    for (v, slot) in virtuals
        .0
        .as_deref()
        .unwrap_or_default()
        .iter()
        .zip(s.slots())
    {
        targets.push((
            v.display_id,
            v.name.clone(),
            DisplayKind::Virtual,
            v.pixel_size(),
            if v.hidpi { 2.0 } else { 1.0 },
            Some(slot),
        ));
    }
    if targets.is_empty() {
        bail!("nothing to stream: enable the Mac display or add a virtual display");
    }

    // New virtual displays take a moment to show up in ScreenCaptureKit.
    let content = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let c = capture::shareable_content()?;
            if targets
                .iter()
                .all(|t| capture::find_display(&c, t.0).is_ok())
                || Instant::now() > deadline
            {
                break c;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };

    let (frames_tx, mut frames_rx) = tokio::sync::mpsc::unbounded_channel::<EncodedFrame>();
    let mut streams = Vec::new();
    for (i, (cg_id, name, kind, (pw, ph), scale, slot)) in targets.into_iter().enumerate() {
        // Cap the stream at 4K wide; keep 4:2:0-friendly even sizes.
        let f = (3840.0 / pw as f64).min(1.0);
        let (w, h) = (((pw as f64 * f) as u32) & !1, ((ph as f64 * f) as u32) & !1);
        let display = capture::find_display(&content, cg_id)?;
        let encoder = Arc::new(Encoder::new(
            i as u32,
            w,
            h,
            s.fps,
            s.bitrate_mbps * 1_000_000,
            frames_tx.clone(),
        )?);
        let cap = Capture::start(&display, w, h, s.fps, encoder.clone())?;
        let info = DisplayInfo {
            id: i as u32,
            name,
            kind,
            width: w,
            height: h,
            scale,
            refresh_hz: s.fps,
            codec: proto::Codec::Hevc,
        };
        streams.push(Stream {
            info,
            cg_id,
            slot,
            encoder,
            _capture: cap,
        });
    }
    drop(frames_tx);
    let infos: Vec<DisplayInfo> = streams.iter().map(|s| s.info.clone()).collect();
    app.set_status(|st| {
        st.displays = infos
            .iter()
            .map(|d| format!("{} — {} × {}", d.name, d.width, d.height))
            .collect()
    });
    net::send_msg(&mut tx, &HostMsg::Displays(infos)).await?;

    let payload = net::video_payload(&conn);
    // The screen you're looking at (usize::MAX: not known).
    let focus = Arc::new(AtomicUsize::new(usize::MAX));
    let pacing = {
        let conn = conn.clone();
        let focus = focus.clone();
        let encoders: Vec<_> = streams.iter().map(|s| s.encoder.clone()).collect();
        let quality = s.bitrate_mbps * 1_000_000;
        tokio::spawn(async move { pace(conn, encoders, quality, focus).await })
    };
    let sender = {
        let conn = conn.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let mut frame_no: HashMap<u32, u32> = HashMap::new();
            let (mut n, mut bytes, mut t) = (0u32, 0usize, Instant::now());
            while let Some(f) = frames_rx.recv().await {
                let no = frame_no.entry(f.display).or_default();
                *no = no.wrapping_add(1);
                bytes += f.data.len();
                n += 1;
                for d in
                    proto::chunk_frame(f.display, *no, f.keyframe, f.capture_us, &f.data, payload)
                {
                    if conn.send_datagram(d.into()).is_err() {
                        return;
                    }
                }
                if t.elapsed() >= Duration::from_secs(2) {
                    let secs = t.elapsed().as_secs_f32();
                    let (fps, mbps) = (n as f32 / secs, bytes as f32 * 8.0 / secs / 1e6);
                    app.set_status(|s| {
                        s.fps = fps;
                        s.mbps = mbps;
                    });
                    (n, bytes, t) = (0, 0, Instant::now());
                }
            }
        })
    };

    // Headset only: with the Mac's display in the headset, its own screens go dark.
    let ours: Vec<u32> = streams.iter().map(|s| s.cg_id).collect();
    let headset_only = s
        .mirror_main
        .then(|| crate::blackout::HeadsetOnly::start(&ours));
    app.set_status(|st| st.headset_only = headset_only.is_some());
    let _ = net::send_msg(&mut tx, &HostMsg::HeadsetOnly(headset_only.is_some())).await;

    let trusted = input::accessibility_trusted(false);
    if !trusted {
        warn!("no Accessibility permission: clicks from the headset are ignored");
    }
    let mut injector = Injector::default();
    let mut pointer: HashMap<u32, (f32, f32)> = HashMap::new();
    let cg = |d: u32| streams.get(d as usize).map(|s| s.cg_id);
    let mut look = tokio::time::interval(std::time::Duration::from_secs(5));
    let result = loop {
        tokio::select! {
            _ = look.tick() => {
                // light/dark can change at any time (Auto follows the time of day)
                let now = mac_is_dark();
                if now != dark {
                    dark = now;
                    info!("appearance: {}", if dark { "dark" } else { "light" });
                    let _ = net::send_msg(&mut tx, &HostMsg::Appearance { dark }).await;
                }
            }
            msg = net::recv_msg::<ClientMsg>(&mut rx) => {
                let msg = match msg { Ok(m) => m, Err(e) => break Err(e) };
                match msg {
                    ClientMsg::RequestKeyframe { display } => {
                        if let Some(s) = streams.get(display as usize) { s.encoder.request_keyframe() }
                    }
                    ClientMsg::Ping { t_us } => { let _ = net::send_msg(&mut tx, &HostMsg::Pong { t_us }).await; }
                    ClientMsg::Gaze { display, .. } => focus.store(display as usize, Ordering::Relaxed),
                    ClientMsg::PointerMove { display, x, y } => if let Some(id) = cg(display) {
                        pointer.insert(display, (x, y));
                        injector.move_to(id, x, y);
                    },
                    ClientMsg::PointerButton { display, button, down } => if let Some(id) = cg(display) {
                        let (x, y) = pointer.get(&display).copied().unwrap_or((0.5, 0.5));
                        injector.button(id, button, down, x, y);
                    },
                    ClientMsg::Scroll { dx, dy, .. } => injector.scroll(dx, dy),
                    ClientMsg::AddDisplay => {
                        let mut added = false;
                        app.update_settings(|s| added = s.add_slot());
                        info!("headset: add a display ({})", if added { "ok" } else { "already at the maximum" });
                    }
                    ClientMsg::RemoveDisplay { display } => {
                        if let Some(slot) = streams.get(display as usize).and_then(|s| s.slot) {
                            info!("headset: remove Frame Display {slot}");
                            app.update_settings(|s| s.remove_slot(slot));
                        }
                    }
                    ClientMsg::SetPortrait { display, portrait } => {
                        if let Some(slot) = streams.get(display as usize).and_then(|s| s.slot) {
                            info!("headset: Frame Display {slot} → {}", if portrait { "portrait" } else { "landscape" });
                            app.update_settings(|s| s.set_portrait(slot, portrait));
                        }
                    }
                    ClientMsg::Arrangement(rects) => {
                        let cg_of = |d: u32| streams.get(d as usize).map(|s| s.cg_id);
                        crate::arrange::apply(&rects, cg_of);
                    }
                    ClientMsg::SetDisplays { slots, portrait } => {
                        let changed = {
                            let mut probe = app.settings();
                            probe.set_layout(&slots, &portrait)
                        };
                        if changed {
                            info!("headset session: virtual displays {slots:?}, portrait {portrait:?}");
                            app.update_settings(|s| {
                                s.set_layout(&slots, &portrait);
                            });
                        }
                    }
                    ClientMsg::ChangeSetting(c) => {
                        let changed = app.settings().apply(&c);
                        if changed {
                            info!("headset: {c:?}");
                            app.update_settings(|s| {
                                s.apply(&c);
                            });
                        }
                    }
                    ClientMsg::Sessions { names, active } => {
                        app.set_status(|st| { st.sessions = names; st.active_session = active; });
                    }
                    other => info!("client: {other:?} (not handled yet)"),
                }
            }
            e = conn.closed() => break Err(e.into()),
            _ = app.picked.notified() => {
                let pick = app.pick.lock().unwrap().take();
                if let Some(index) = pick {
                    info!("menu: session {index:?}");
                    let _ = net::send_msg(&mut tx, &HostMsg::SelectSession { index }).await;
                }
            }
            _ = app.power.notified() => {
                if !app.settings().enabled {
                    info!("turned off: ending the session");
                    let _ = net::send_msg(&mut tx, &HostMsg::Error("Frame Display is turned off on the Mac".into())).await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    conn.close(0u32.into(), b"turned off");
                    break Ok(());
                }
            }
            _ = app.reconfigure.notified() => {
                info!("settings changed: restarting the session");
                conn.close(CLOSE_RECONFIGURE.into(), b"reconfigure");
                break Ok(());
            }
        }
    };
    sender.abort();
    pacing.abort();
    drop(headset_only); // the Mac's screens come back
    app.set_status(|st| {
        st.headset_only = false;
        st.sessions.clear();
        st.active_session = None;
    });
    drop(streams); // stop captures before removing the virtual displays
    drop(virtuals);
    result
}

/// Keep the video within what the link can take (`net::pace`), most of it for the screen you're
/// looking at, and send pictures that were waiting for room.
async fn pace(
    conn: quinn::Connection,
    encoders: Vec<Arc<Encoder>>,
    quality: u32,
    focus: Arc<AtomicUsize>,
) {
    let mut pacer = net::pace::Pacer::new(quality, encoders.len(), Instant::now());
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut looked = None;
    let mut logged = (false, Instant::now());
    loop {
        tick.tick().await;
        let link = net::link(&conn);
        let now = Instant::now();
        pacer.update(now, link);
        let at = Some(focus.load(Ordering::Relaxed)).filter(|&f| f < encoders.len());
        for (i, e) in encoders.iter().enumerate() {
            e.set_share(pacer.share(i, at));
            e.set_hold(pacer.hold(i, at, link.queued));
            if at != looked && at == Some(i) && pacer.limited() {
                e.looked_at();
            }
            e.tick();
        }
        looked = at;
        let limited = pacer.limited();
        if limited != logged.0 && now - logged.1 > Duration::from_secs(2)
            || limited && now - logged.1 > Duration::from_secs(10)
        {
            info!(
                "link: {} ({} Mbit/s for {} screens, round trip {} ms, best {} ms, {} of {} packets lost)",
                if limited { "slow" } else { "full quality" },
                pacer.total_bps() / 1_000_000,
                encoders.len(),
                link.rtt.as_millis(),
                link.min_rtt.as_millis(),
                link.lost,
                link.sent
            );
            logged = (limited, now);
        }
    }
}

/// Whether the Mac is in dark mode right now (Auto included: the global
/// `AppleInterfaceStyle` is "Dark" exactly while it shows dark).
fn mac_is_dark() -> bool {
    std::process::Command::new("defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "Dark")
        .unwrap_or(false)
}
