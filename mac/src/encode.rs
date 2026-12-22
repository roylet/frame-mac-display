//! Low-latency HEVC encoding with VideoToolbox (the Mac's hardware media engine).
//!
//! Output is Annex B (start codes), with VPS/SPS/PPS in front of every keyframe, which is what
//! the Frame's V4L2 decoder expects.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_HEVC,
};
use objc2_core_video::CVImageBuffer;
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_HEVC_Main_AutoLevel,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

pub struct EncodedFrame {
    pub display: u32,
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub capture_us: u64,
}

struct Ctx {
    display: u32,
    out: UnboundedSender<EncodedFrame>,
}

/// After the picture stops changing it is encoded again this long after the last change: it
/// sharpens what a low bitrate left blurry, and if the last change got lost on the way, the
/// headset notices the gap and asks for a keyframe. Unchanged pictures encode to almost nothing.
const REFRESH: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(400),
    Duration::from_millis(1000),
];

/// The newest captured picture.
struct Latest {
    image: Option<CFRetained<CVImageBuffer>>,
    /// Not encoded yet: it came while the link was busy.
    waiting: bool,
    /// When it last changed (or was last looked at again), and how often it was refreshed since.
    changed: Instant,
    refreshed: usize,
    encoded: Option<Instant>,
    last_us: u64,
}

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    ctx: *mut Ctx,
    force_key: AtomicBool,
    start: Instant,
    latest: Mutex<Latest>,
    /// The link is busy: new pictures wait (only the newest is kept).
    hold: AtomicBool,
    /// At least this long between frames, in µs.
    interval_us: AtomicU64,
    bitrate: AtomicU64,
}

unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

fn dict(pairs: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
    let keys: Vec<&CFString> = pairs.iter().map(|p| p.0).collect();
    let vals: Vec<&CFType> = pairs.iter().map(|p| p.1).collect();
    CFDictionary::from_slices(&keys, &vals)
}

fn set(session: &VTCompressionSession, key: &CFString, value: &CFType) {
    let st = unsafe { VTSessionSetProperty(session, key, Some(value)) };
    if st != 0 {
        tracing::debug!("encoder: setting {key} not supported ({st})");
    }
}

impl Encoder {
    pub fn new(
        display: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        out: UnboundedSender<EncodedFrame>,
    ) -> Result<Self> {
        let spec = dict(&[(
            unsafe { kVTVideoEncoderSpecification_EnableLowLatencyRateControl },
            CFBoolean::new(true).as_ref(),
        )]);
        let ctx = Box::into_raw(Box::new(Ctx { display, out }));
        let mut session: *mut VTCompressionSession = std::ptr::null_mut();
        let st = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kCMVideoCodecType_HEVC,
                Some(spec.as_opaque()),
                None,
                None,
                Some(output_callback),
                ctx.cast(),
                NonNull::from(&mut session),
            )
        };
        if st != 0 || session.is_null() {
            drop(unsafe { Box::from_raw(ctx) });
            bail!("VTCompressionSessionCreate failed ({st})");
        }
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(session)) };
        unsafe {
            set(
                &session,
                kVTCompressionPropertyKey_RealTime,
                CFBoolean::new(true).as_ref(),
            );
            set(
                &session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                CFBoolean::new(false).as_ref(),
            );
            set(
                &session,
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                CFBoolean::new(true).as_ref(),
            );
            set(
                &session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_HEVC_Main_AutoLevel.as_ref(),
            );
            set(
                &session,
                kVTCompressionPropertyKey_AverageBitRate,
                CFNumber::new_i32(bitrate as i32).as_ref(),
            );
            set(
                &session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                CFNumber::new_i32(fps as i32).as_ref(),
            );
            // Keyframes only on request (stream start, loss): they are large.
            set(
                &session,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                CFNumber::new_i32((fps * 600) as i32).as_ref(),
            );
            session.prepare_to_encode_frames();
        }
        info!(
            "encoder: HEVC {width}x{height} @ {fps} fps, {} kbit/s, low-latency rate control",
            bitrate / 1000
        );
        Ok(Encoder {
            session,
            ctx,
            force_key: AtomicBool::new(true),
            start: Instant::now(),
            latest: Mutex::new(Latest {
                image: None,
                waiting: false,
                changed: Instant::now(),
                refreshed: 0,
                encoded: None,
                last_us: 0,
            }),
            hold: AtomicBool::new(false),
            interval_us: AtomicU64::new(0),
            bitrate: AtomicU64::new(bitrate as u64),
        })
    }

    /// Send a keyframe soon, even if the picture isn't changing.
    pub fn request_keyframe(&self) {
        self.force_key.store(true, Ordering::Relaxed);
    }

    /// This screen's share of the link (tiny bitrate changes are ignored).
    pub fn set_share(&self, share: net::pace::Share) {
        let us = share.interval.as_micros() as u64;
        self.interval_us.store(us, Ordering::Relaxed);
        let old = self.bitrate.load(Ordering::Relaxed);
        let new = share.bitrate as u64;
        if new.abs_diff(old) * 20 > old || (new > old && new.is_multiple_of(1_000_000)) {
            self.bitrate.store(new, Ordering::Relaxed);
            self.set_bitrate(share.bitrate);
        }
    }

    pub fn set_hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::Relaxed);
    }

    /// You're looking at this screen now: sharpen it.
    pub fn looked_at(&self) {
        let mut l = self.latest.lock().unwrap();
        l.changed = Instant::now();
        l.refreshed = 0;
    }

    /// A new picture (called on the capture queue): encoded now, or once the link has room. If
    /// another one comes first it replaces this one, so what is sent is always the newest.
    /// Skipping before the encoder, unlike dropping after it, needs no keyframe.
    pub fn offer(&self, image: CFRetained<CVImageBuffer>) {
        let mut l = self.latest.lock().unwrap();
        l.image = Some(image);
        l.waiting = true;
        l.changed = Instant::now();
        l.refreshed = 0;
        self.advance(&mut l);
    }

    /// Send what is waiting, if there's room now (called every few milliseconds).
    pub fn tick(&self) {
        self.advance(&mut self.latest.lock().unwrap());
    }

    fn advance(&self, l: &mut Latest) {
        let refresh = !l.waiting
            && REFRESH
                .get(l.refreshed)
                .is_some_and(|&d| l.changed.elapsed() >= d);
        if !(l.waiting || refresh || self.force_key.load(Ordering::Relaxed))
            || self.hold.load(Ordering::Relaxed)
        {
            return;
        }
        let interval = Duration::from_micros(self.interval_us.load(Ordering::Relaxed));
        // (a little early is fine: captures come at their own pace)
        if l.encoded
            .is_some_and(|t| t.elapsed() + Duration::from_millis(4) < interval)
        {
            return;
        }
        let Some(image) = l.image.clone() else { return };
        // timestamps must always go up
        let us = (self.start.elapsed().as_micros() as u64).max(l.last_us + 1);
        l.last_us = us;
        l.encoded = Some(Instant::now());
        l.waiting = false;
        if refresh {
            l.refreshed += 1;
        }
        self.encode(&image, unsafe { CMTime::new(us as i64, 1_000_000) }, us);
    }

    fn set_bitrate(&self, bitrate: u32) {
        unsafe {
            set(
                &self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                CFNumber::new_i32(bitrate as i32).as_ref(),
            )
        };
    }

    fn encode(&self, image: &CVImageBuffer, pts: CMTime, capture_us: u64) {
        let props = if self.force_key.swap(false, Ordering::Relaxed) {
            Some(dict(&[(
                unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame },
                CFBoolean::new(true).as_ref(),
            )]))
        } else {
            None
        };
        let mut flags = VTEncodeInfoFlags::empty();
        let st = unsafe {
            self.session.encode_frame(
                image,
                pts,
                kCMTimeInvalid,
                props.as_ref().map(|d| d.as_opaque()),
                capture_us as *mut c_void,
                &mut flags,
            )
        };
        if st != 0 {
            warn!("encoder: encode_frame failed ({st})");
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe extern "C-unwind" fn output_callback(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if status != 0 || sample.is_null() {
        warn!("encoder: frame dropped (status {status})");
        return;
    }
    let ctx = unsafe { &*(refcon as *const Ctx) };
    let sample = unsafe { &*sample };
    match unsafe { to_annex_b(sample) } {
        Ok((data, keyframe)) => {
            let _ = ctx.out.send(EncodedFrame {
                display: ctx.display,
                data,
                keyframe,
                capture_us: frame_refcon as u64,
            });
        }
        Err(e) => warn!("encoder: {e}"),
    }
}

unsafe fn is_keyframe(sample: &CMSampleBuffer) -> bool {
    let Some(arr) = (unsafe { sample.sample_attachments_array(false) }) else {
        return true;
    };
    if arr.count() == 0 {
        return true;
    }
    let d = unsafe { arr.value_at_index(0) } as *const CFDictionary;
    if d.is_null() {
        return true;
    }
    let key: &CFString = unsafe { kCMSampleAttachmentKey_NotSync };
    let not_sync = unsafe { (*d).value(key as *const CFString as *const c_void) };
    not_sync.is_null() || not_sync == (CFBoolean::new(false) as *const CFBoolean as *const c_void)
}

unsafe fn parameter_sets(fd: &CMFormatDescription, out: &mut Vec<u8>) -> Result<()> {
    let mut count = 0usize;
    let st = unsafe {
        CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            fd,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut count,
            std::ptr::null_mut(),
        )
    };
    if st != 0 {
        bail!("no HEVC parameter sets ({st})");
    }
    for i in 0..count {
        let (mut p, mut n) = (std::ptr::null::<u8>(), 0usize);
        let st = unsafe {
            CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                fd,
                i,
                &mut p,
                &mut n,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if st != 0 || p.is_null() {
            bail!("parameter set {i} ({st})");
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(p, n) });
    }
    Ok(())
}

/// VideoToolbox gives length-prefixed NAL units (4-byte big-endian lengths); convert to
/// Annex B start codes, adding parameter sets to keyframes.
unsafe fn to_annex_b(sample: &CMSampleBuffer) -> Result<(Vec<u8>, bool)> {
    let keyframe = unsafe { is_keyframe(sample) };
    let Some(block) = (unsafe { sample.data_buffer() }) else {
        bail!("sample has no data")
    };
    let len = unsafe { block.data_length() };
    let mut avcc = vec![0u8; len];
    let st =
        unsafe { block.copy_data_bytes(0, len, NonNull::new(avcc.as_mut_ptr().cast()).unwrap()) };
    if st != 0 {
        bail!("copy encoded bytes ({st})");
    }
    let mut out = Vec::with_capacity(len + 256);
    if keyframe && let Some(fd) = unsafe { sample.format_description() } {
        unsafe { parameter_sets(&fd, &mut out)? };
    }
    let mut i = 0;
    while i + 4 <= avcc.len() {
        let n = u32::from_be_bytes(avcc[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        if i + n > avcc.len() {
            bail!("malformed NAL length");
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[i..i + n]);
        i += n;
    }
    Ok((out, keyframe))
}
