//! Wire protocol shared by the Mac host and the Steam Frame client.
//!
//! Control, input and cursor messages travel on a reliable QUIC stream as length-prefixed
//! postcard frames. Video travels in unreliable QUIC datagrams as [`VideoChunk`]s: one encoded
//! frame is split into chunks small enough for one datagram, and a lost chunk drops that frame
//! (the client then asks for a keyframe instead of waiting for a retransmit).

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 4;
/// mDNS service type the Mac advertises.
pub const SERVICE_TYPE: &str = "_framedisplay._udp.local.";
pub const DEFAULT_PORT: u16 = 47_900;

pub type DisplayId = u32;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum DisplayKind {
    /// A real display mirrored as-is (e.g. the Mac's built-in screen).
    Mirror,
    /// A virtual display the host created to extend the desktop.
    Virtual,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: DisplayId,
    pub name: String,
    pub kind: DisplayKind,
    /// Pixel size of the encoded stream.
    pub width: u32,
    pub height: u32,
    /// Size in points (pixels / scale) for HiDPI displays.
    pub scale: f32,
    pub refresh_hz: u32,
    pub codec: Codec,
}

/// A screen as seen from where you sit, unrolled onto a flat wall: centre and size in metres,
/// x to the right, y up. Only relative positions matter.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct ScreenRect {
    pub display: DisplayId,
    pub cx: f32,
    pub cy: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct VirtualDisplayRequest {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub hidpi: bool,
    pub refresh_hz: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Messages from the Frame (client) to the Mac (host).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ClientMsg {
    Hello {
        version: u32,
        device_name: String,
        decoders: Vec<Codec>,
    },
    /// Ask for the set of streamed displays to match this list (creates/removes virtual ones).
    SetVirtualDisplays(Vec<VirtualDisplayRequest>),
    Mirror {
        enabled: bool,
    },
    /// The decoder lost a frame or got stuck: send a keyframe (IDR) soon.
    RequestKeyframe {
        display: DisplayId,
    },
    /// Bitrate/fps hints, e.g. from gaze: the focused display gets full quality.
    Quality {
        display: DisplayId,
        bitrate_kbps: u32,
        max_fps: u32,
    },
    /// The display you're looking at, sent when it changes: on a slow link it gets most of the
    /// bandwidth. The headset app only says which display (x and y are always 0.5): where on it
    /// you look stays on the headset.
    Gaze {
        display: DisplayId,
        x: f32,
        y: f32,
    },
    /// Absolute pointer position, normalised to the display (0..1).
    PointerMove {
        display: DisplayId,
        x: f32,
        y: f32,
    },
    PointerButton {
        display: DisplayId,
        button: MouseButton,
        down: bool,
    },
    Scroll {
        display: DisplayId,
        dx: f32,
        dy: f32,
    },
    Ping {
        t_us: u64,
    },
    /// Add another virtual display (the Mac picks the next free one).
    AddDisplay,
    /// Remove this virtual display (the main display is not removable).
    RemoveDisplay {
        display: DisplayId,
    },
    /// Turn a virtual display to portrait (taller than wide) or back to landscape.
    SetPortrait {
        display: DisplayId,
        portrait: bool,
    },
    /// Where the screens are around you, so the Mac arranges its displays the same way and the
    /// mouse crosses from one to the next where they meet in VR.
    Arrangement(Vec<ScreenRect>),
    /// A session from the headset's menu: the virtual displays it uses ("Frame Display N"
    /// numbers) and which of them are portrait. The Mac switches to exactly these.
    SetDisplays {
        slots: Vec<u32>,
        portrait: Vec<u32>,
    },
    /// A setting changed in the headset's menu.
    ChangeSetting(SettingChange),
    /// The headset's saved sessions (most recent first) and which one is in use, for the
    /// Mac's menu.
    Sessions {
        names: Vec<String>,
        active: Option<u32>,
    },
}

/// Messages from the Mac (host) to the Frame (client).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum HostMsg {
    Welcome {
        version: u32,
        host_name: String,
    },
    Displays(Vec<DisplayInfo>),
    Cursor {
        display: DisplayId,
        x: f32,
        y: f32,
        visible: bool,
    },
    Pong {
        t_us: u64,
    },
    Error(String),
    /// The Mac's settings, for the headset's menu (sent after Welcome).
    Settings(HostSettings),
    /// The Mac's light/dark appearance (sent after Welcome and whenever it changes), so the
    /// headset's controls can match.
    Appearance {
        dark: bool,
    },
    /// Switch to a saved session (index into `ClientMsg::Sessions`), or None for a new one:
    /// picked in the Mac's menu.
    SelectSession {
        index: Option<u32>,
    },
    /// The Mac's own screens are dark while its display is in the headset.
    HeadsetOnly(bool),
}

/// The Mac's settings as the headset's menu shows them. Lists are the choices, as labels.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct HostSettings {
    /// Show the Mac's own display in the headset.
    pub mirror: bool,
    pub virtual_count: u32,
    pub max_virtual: u32,
    pub resolutions: Vec<String>,
    pub resolution: u32,
    pub qualities: Vec<String>,
    pub quality: u32,
}

/// One change from the headset's settings page.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum SettingChange {
    Mirror(bool),
    VirtualCount(u32),
    /// Index into `HostSettings::resolutions`.
    Resolution(u32),
    /// Index into `HostSettings::qualities`.
    Quality(u32),
}

/// Header of one video datagram. The payload (a slice of the encoded frame) follows.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoChunk {
    pub display: DisplayId,
    pub frame: u32,
    pub chunk: u16,
    pub chunks: u16,
    pub keyframe: bool,
    /// Host capture time (µs, host clock); used for latency stats.
    pub capture_us: u64,
}

pub fn encode<T: Serialize>(msg: &T) -> anyhow::Result<Vec<u8>> {
    Ok(postcard::to_stdvec(msg)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> anyhow::Result<T> {
    Ok(postcard::from_bytes(bytes)?)
}

/// Serialise a video chunk: postcard header, then the raw payload.
pub fn encode_video(hdr: &VideoChunk, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = postcard::to_stdvec(hdr)?;
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn decode_video(bytes: &[u8]) -> anyhow::Result<(VideoChunk, &[u8])> {
    Ok(postcard::take_from_bytes(bytes)?)
}

/// Reassembles chunked frames; incomplete frames are dropped when a newer one completes.
#[derive(Default)]
pub struct Reassembler {
    frame: Option<u32>,
    hdr: Option<VideoChunk>,
    parts: Vec<Option<Vec<u8>>>,
    have: usize,
    /// Frames dropped because chunks never arrived.
    pub dropped: u64,
}

pub struct Frame {
    pub hdr: VideoChunk,
    pub data: Vec<u8>,
}

impl Reassembler {
    pub fn push(&mut self, hdr: VideoChunk, payload: &[u8]) -> Option<Frame> {
        if hdr.chunks == 0 || hdr.chunk >= hdr.chunks {
            return None;
        }
        match self.frame {
            Some(f) if f == hdr.frame => {}
            Some(f) if hdr.frame.wrapping_sub(f) > u32::MAX / 2 => return None, // late chunk of an old frame
            _ => {
                if self.frame.is_some() && self.have < self.parts.len() {
                    self.dropped += 1;
                }
                self.frame = Some(hdr.frame);
                self.hdr = Some(hdr);
                self.parts = vec![None; hdr.chunks as usize];
                self.have = 0;
            }
        }
        let slot = &mut self.parts[hdr.chunk as usize];
        if slot.is_none() {
            *slot = Some(payload.to_vec());
            self.have += 1;
        }
        if self.have == self.parts.len() {
            let data = self.parts.drain(..).flatten().flatten().collect();
            self.have = 0;
            return Some(Frame {
                hdr: self.hdr.take()?,
                data,
            });
        }
        None
    }
}

/// Split an encoded frame into datagram-sized chunks.
pub fn chunk_frame(
    display: DisplayId,
    frame: u32,
    keyframe: bool,
    capture_us: u64,
    data: &[u8],
    max_payload: usize,
) -> Vec<Vec<u8>> {
    let n = data.len().div_ceil(max_payload).max(1);
    data.chunks(max_payload)
        .enumerate()
        .map(|(i, part)| {
            let hdr = VideoChunk {
                display,
                frame,
                chunk: i as u16,
                chunks: n as u16,
                keyframe,
                capture_us,
            };
            encode_video(&hdr, part).expect("serialise video chunk")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_roundtrip() {
        let m = ClientMsg::Gaze {
            display: 2,
            x: 0.25,
            y: 0.75,
        };
        let b = encode(&m).unwrap();
        assert_eq!(decode::<ClientMsg>(&b).unwrap(), m);
    }

    #[test]
    fn chunk_and_reassemble() {
        let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        let chunks = chunk_frame(1, 7, true, 123, &data, 1200);
        let mut r = Reassembler::default();
        let mut out = None;
        // deliver out of order
        for c in chunks.iter().rev() {
            let (h, p) = decode_video(c).unwrap();
            if let Some(f) = r.push(h, p) {
                out = Some(f);
            }
        }
        let f = out.expect("frame complete");
        assert_eq!(f.data, data);
        assert!(f.hdr.keyframe);
    }

    #[test]
    fn incomplete_frame_is_dropped() {
        let a = chunk_frame(1, 1, false, 0, &[1u8; 3000], 1200);
        let b = chunk_frame(1, 2, false, 0, &[2u8; 100], 1200);
        let mut r = Reassembler::default();
        let (h, p) = decode_video(&a[0]).unwrap();
        assert!(r.push(h, p).is_none());
        let (h, p) = decode_video(&b[0]).unwrap();
        assert!(r.push(h, p).is_some());
        assert_eq!(r.dropped, 1);
    }
}
