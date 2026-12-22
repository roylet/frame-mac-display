//! frame-display: the Steam Frame side of Frame Mac Display.

#[cfg(target_os = "linux")]
mod art;
#[cfg(target_os = "linux")]
mod away;
#[cfg(target_os = "linux")]
mod camera;
#[cfg(target_os = "linux")]
mod catalog;
#[cfg(target_os = "linux")]
mod client;
#[cfg(target_os = "linux")]
mod codec;
#[cfg(target_os = "linux")]
mod eye_server;
#[cfg(target_os = "linux")]
mod eyes;
#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod immersion;
#[cfg(target_os = "linux")]
mod layout;
#[cfg(target_os = "linux")]
mod menu;
#[cfg(target_os = "linux")]
mod openvr;
#[cfg(target_os = "linux")]
mod peek;
#[cfg(target_os = "linux")]
mod play;
#[cfg(target_os = "linux")]
mod space;
#[cfg(target_os = "linux")]
mod steam_window;
#[cfg(target_os = "linux")]
mod play_areas;
#[cfg(target_os = "linux")]
mod update;
#[cfg(target_os = "linux")]
mod v4l2;
#[cfg(target_os = "linux")]
mod window;

use anyhow::Result;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        #[cfg(target_os = "linux")]
        Some("selftest") => selftest::run(&args[1..]),
        #[cfg(target_os = "linux")]
        Some("play") => play::run(&args[1..]),
        #[cfg(target_os = "linux")]
        Some("connect") => client::run(&args[1..]),
        #[cfg(target_os = "linux")]
        Some("peek") => peek::run_test(&args[1..]),
        Some("camera") => camera::run_test(&args[1..]),
        #[cfg(target_os = "linux")]
        Some("headset") => away::probe(),
        #[cfg(target_os = "linux")]
        Some("eyes") => eyes::probe(),
        #[cfg(target_os = "linux")]
        Some("space") => space::probe(),
        #[cfg(target_os = "linux")]
        Some("steamwin") => steam_window::probe(),
        Some("launch") => launch(),
        _ => {
            eprintln!(
                "frame-display {}\n\nUsage:\n  frame-display launch\n      What the SteamVR dashboard entry runs: start the screens (the frame-display\n      service), or close them if they are already open.\n  frame-display connect [MAC] [--width-m M] [--dist M] [--seconds N] [--snapshot FILE.ppm]\n      Show the Mac's displays as screens around you. Finds the Mac on the network\n      (Frame Display must be running on it) unless an address is given.\n  frame-display selftest [--size WxH] [--frames N] [--out FILE] [--gpu]\n      Encode a test pattern on the hardware encoder, decode it on the hardware\n      decoder and check the pixels (no VR needed). --out saves a clip for `play`.\n  frame-display play CLIP [--size WxH] [--fps N] [--seconds N] [--width-m M] [--dist M]\n      Show a clip on a SteamVR overlay in front of you (decoder → Vulkan → overlay).\n  frame-display peek [on|off]\n      Read Room View's state through the SteamVR dashboard bar (Steam's debug port),\n      or switch it on or off. What peek zones use.\n  frame-display space\n      Print the play space you're in as it changes, for 60 s (read-only).\n  frame-display eyes\n      Print whether eye tracking works, for 10 s.\n  frame-display steamwin\n      Print which of Steam's windows are open in VR and where, as it changes, for 60 s\n      (read-only).",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
    }
}

/// The launcher entry: toggle the `frame-display` user service. It runs outside Steam's
/// cgroup, so the screens survive the launcher process and close cleanly on their own.
fn launch() -> Result<()> {
    const UNIT: &str = "frame-display.service";
    // The user's own systemd, whatever environment the launcher gave us.
    let run = format!("/run/user/{}", unsafe { libc_getuid() });
    // SAFETY: single-threaded at this point.
    unsafe {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={run}/bus"));
        std::env::set_var("XDG_RUNTIME_DIR", run);
    }
    let active = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", UNIT])
        .status()
        .is_ok_and(|s| s.success());
    // Already running: bring its menu in front of you (the menu's × turns it off).
    let args: &[&str] = if active {
        &["--user", "kill", "-s", "USR1", UNIT]
    } else {
        &["--user", "start", UNIT]
    };
    let st = std::process::Command::new("systemctl")
        .args(args)
        .status()?;
    anyhow::ensure!(st.success(), "systemctl {args:?} failed");
    eprintln!(
        "frame-display: {}",
        if active {
            "menu brought to you"
        } else {
            "screens opening"
        }
    );
    Ok(())
}

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

#[cfg(target_os = "linux")]
mod selftest {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use tracing::info;

    use crate::codec::{self, Codec, Decoder, Encoder, EncoderConfig};

    const BLOCK: (usize, usize, usize) = (64, 64, 128); // x, y, size of the luma test block
    const CBLOCK: (usize, usize, usize) = (320, 64, 128); // chroma test block
    const U: u8 = 60;
    const V: u8 = 200;

    fn luma_for(i: u64) -> u8 {
        16 + ((i * 37) % 200) as u8
    }

    fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    }

    pub fn run(args: &[String]) -> Result<()> {
        let (w, h) = opt(args, "--size")
            .map(|s| {
                let (a, b) = s.split_once('x').context("--size WxH")?;
                Ok::<_, anyhow::Error>((a.parse()?, b.parse()?))
            })
            .transpose()?
            .unwrap_or((1920u32, 1080u32));
        let frames: u64 = opt(args, "--frames")
            .map(str::parse)
            .transpose()?
            .unwrap_or(120);
        let mut out = opt(args, "--out").map(std::fs::File::create).transpose()?;

        let use_gpu = args.iter().any(|a| a == "--gpu");
        let gpu = if use_gpu {
            Some(crate::gpu::Gpu::new(&[], |_| Vec::new())?)
        } else {
            None
        };
        let mut conv = match &gpu {
            Some(g) => Some(crate::gpu::Converter::new(g, w, h)?),
            None => None,
        };
        let (mut gpu_ms, mut gpu_checked, mut gpu_bad) = (Vec::new(), 0u64, 0u64);
        let mut enc = Encoder::new(&EncoderConfig {
            codec: Codec::Hevc,
            width: w,
            height: h,
            fps: 90,
            bitrate: 30_000_000,
        })?;
        let mut dec = Decoder::new(Codec::Hevc, w, h)?;

        let (mut enc_ms, mut dec_ms, mut bytes, mut checked, mut bad) =
            (Vec::new(), Vec::new(), 0usize, 0u64, 0u64);
        for i in 0..frames {
            let t0 = Instant::now();
            enc.encode(i, |y, uv, stride| {
                for row in 0..h as usize {
                    let line = &mut y[row * stride..row * stride + w as usize];
                    for (x, p) in line.iter_mut().enumerate() {
                        *p = 16 + ((x + row + i as usize * 8) % 220) as u8;
                    }
                }
                let (bx, by, bs) = BLOCK;
                for row in by..by + bs {
                    y[row * stride + bx..row * stride + bx + bs].fill(luma_for(i));
                }
                // Constant mid-grey luma under the chroma block, so its RGB is predictable.
                let (cx, cy, cs) = CBLOCK;
                for row in cy..cy + cs {
                    y[row * stride + cx..row * stride + cx + cs].fill(100);
                }
                for row in 0..(h as usize / 2) {
                    let line = &mut uv[row * stride..row * stride + w as usize];
                    for px in line.chunks_mut(2) {
                        px[0] = 128;
                        px[1] = 128;
                    }
                }
                for row in cy / 2..(cy + cs) / 2 {
                    for x in (cx / 2)..((cx + cs) / 2) {
                        uv[row * stride + x * 2] = U;
                        uv[row * stride + x * 2 + 1] = V;
                    }
                }
            })?;
            let pkt = enc
                .poll_packet(Duration::from_millis(500))?
                .with_context(|| format!("encoder produced nothing for frame {i}"))?;
            enc_ms.push(t0.elapsed().as_secs_f64() * 1e3);
            bytes += pkt.data.len();
            if let Some(f) = out.as_mut() {
                // Clip format: u32 LE length + one access unit, repeated (see `play`).
                f.write_all(&(pkt.data.len() as u32).to_le_bytes())?;
                f.write_all(&pkt.data)?;
            }
            if i == 0 && !pkt.keyframe {
                tracing::warn!("first packet not flagged as keyframe");
            }

            let t1 = Instant::now();
            dec.push(&pkt.data, pkt.timestamp_us)?;
            let Some(frame) = dec.poll_frame(Duration::from_millis(300))? else {
                info!("frame {i}: decoder has no output yet");
                continue;
            };
            dec_ms.push(t1.elapsed().as_secs_f64() * 1e3);
            let (fmt, _) = dec.capture_format().unwrap();
            let (stride, uv_off) = codec::nv12_layout(&fmt);
            let data = dec.capture_plane(frame.index);
            let fi = frame.timestamp_us;
            let (bx, by, bs) = BLOCK;
            let luma = avg(data, stride, 0, bx + 16, by + 16, bs - 32, bs - 32, 1);
            let (cx, cy, cs) = CBLOCK;
            let u = avg(
                data,
                stride,
                uv_off,
                cx + 16,
                (cy + 16) / 2,
                (cs - 32) / 2,
                (cs - 32) / 2,
                2,
            );
            let v = avg(
                data,
                stride,
                uv_off + 1,
                cx + 16,
                (cy + 16) / 2,
                (cs - 32) / 2,
                (cs - 32) / 2,
                2,
            );
            let want = luma_for(fi) as f64;
            checked += 1;
            if (luma - want).abs() > 8.0 || (u - U as f64).abs() > 8.0 || (v - V as f64).abs() > 8.0
            {
                bad += 1;
                if bad <= 5 {
                    info!(
                        "frame {fi}: MISMATCH luma {luma:.1} (want {want}) u {u:.1} (want {U}) v {v:.1} (want {V})"
                    );
                }
            }
            if let (Some(g), Some(c)) = (&gpu, conv.as_mut()) {
                let layout = crate::gpu::Nv12Layout {
                    coded_width: fmt.width,
                    coded_height: fmt.height,
                    stride: stride as u32,
                    uv_offset: uv_off as u32,
                };
                let t2 = Instant::now();
                let target = c.convert(g, frame.generation, frame.index, &layout, || {
                    dec.export_dmabuf(frame.index)
                })?;
                gpu_ms.push(t2.elapsed().as_secs_f64() * 1e3);
                if fi % 10 == 0 {
                    let rgba = c.read_back(g, target)?;
                    let px = |x: usize, y: usize| {
                        let o = (y * w as usize + x) * 4;
                        (rgba[o] as f64, rgba[o + 1] as f64, rgba[o + 2] as f64)
                    };
                    let (r, gr, bl) = px(bx + bs / 2, by + bs / 2);
                    let want = ((luma_for(fi) as f64 - 16.0) * 255.0 / 219.0).clamp(0.0, 255.0);
                    let (cr, cg, _) = px(cx + cs / 2, cy + cs / 2);
                    gpu_checked += 1;
                    if (r - want).abs() > 10.0
                        || (gr - want).abs() > 10.0
                        || (bl - want).abs() > 10.0
                        || cr < cg + 60.0
                    {
                        gpu_bad += 1;
                        info!(
                            "frame {fi}: GPU MISMATCH grey ({r},{gr},{bl}) want {want:.0}; red block ({cr},{cg})"
                        );
                    }
                }
            }
            dec.release(&frame)?;
        }

        let stat = |v: &[f64]| {
            let mut s = v.to_vec();
            s.sort_by(f64::total_cmp);
            if s.is_empty() {
                (0.0, 0.0)
            } else {
                (s[s.len() / 2], s[s.len() * 95 / 100])
            }
        };
        let (em, e95) = stat(&enc_ms);
        let (dm, d95) = stat(&dec_ms);
        println!("selftest {w}x{h} HEVC, {frames} frames");
        println!(
            "  encode: median {em:.2} ms, p95 {e95:.2} ms; avg {:.1} KiB/frame",
            bytes as f64 / frames as f64 / 1024.0
        );
        println!(
            "  decode: median {dm:.2} ms, p95 {d95:.2} ms ({} frames out)",
            dec_ms.len()
        );
        println!("  pixels: {checked} frames checked, {bad} mismatched");
        if use_gpu {
            let (gm, g95) = stat(&gpu_ms);
            println!(
                "  gpu NV12→RGBA: median {gm:.2} ms, p95 {g95:.2} ms; {gpu_checked} read back, {gpu_bad} mismatched"
            );
        }
        if let (Some(g), Some(c)) = (&gpu, conv.take()) {
            c.destroy(g);
        }
        if checked == 0 || bad > 0 || gpu_bad > 0 || (use_gpu && gpu_checked == 0) {
            bail!("selftest FAILED");
        }
        println!("selftest OK");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn avg(
        d: &[u8],
        stride: usize,
        off: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        step: usize,
    ) -> f64 {
        let mut sum = 0u64;
        let mut n = 0u64;
        for row in y..y + h {
            for col in 0..w {
                let px = if step == 2 {
                    (x / 2 + col) * 2
                } else {
                    x + col
                };
                sum += d[off + row * stride + px] as u64;
                n += 1;
            }
        }
        sum as f64 / n as f64
    }
}
