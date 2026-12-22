//! Display capture with ScreenCaptureKit. Frames arrive as IOSurface-backed NV12 pixel
//! buffers on a dispatch queue and go straight to the hardware encoder (no copies).

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use tracing::info;

use crate::encode::Encoder;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

/// Shown on the Mac's menu and in the headset while Screen Recording isn't allowed.
pub const SCREEN_RECORDING_OFF: &str =
    "Allow Screen Recording for Frame Display (Privacy & Security), then reopen it";

/// True if Screen Recording is allowed for this app. Unlike ScreenCaptureKit, this never shows
/// macOS's permission notification. macOS answers once per process, so a permission granted
/// while the app runs only counts after it is reopened (macOS offers Quit & Reopen).
pub fn screen_recording_allowed() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub struct OutputIvars {
    encoder: Arc<Encoder>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "FMDStreamOutput"]
    #[ivars = OutputIvars]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            if !frame_complete(sample) {
                return; // idle (nothing changed) or blank frames carry no new image
            }
            let Some(image) = (unsafe { sample.image_buffer() }) else {
                return;
            };
            self.ivars().encoder.offer(image);
        }
    }
);

impl StreamOutput {
    fn new(encoder: Arc<Encoder>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { encoder });
        unsafe { msg_send![super(this), init] }
    }
}

fn frame_complete(sample: &CMSampleBuffer) -> bool {
    let Some(arr) = (unsafe { sample.sample_attachments_array(false) }) else {
        return false;
    };
    let arr: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*(&*arr as *const _ as *const NSArray<NSDictionary<NSString, AnyObject>>) };
    let Some(d) = arr.firstObject() else {
        return false;
    };
    let key: &NSString = unsafe { SCStreamFrameInfoStatus };
    let Some(v) = d.objectForKey(key) else {
        return false;
    };
    let Ok(n) = v.downcast::<NSNumber>() else {
        return false;
    };
    n.integerValue() == SCFrameStatus::Complete.0
}

pub fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let r = if content.is_null() {
            let msg = if err.is_null() {
                "unknown error".into()
            } else {
                unsafe { (*err).localizedDescription() }.to_string()
            };
            Err(anyhow!(
                "ScreenCaptureKit: {msg} (grant Screen Recording permission in System Settings → Privacy & Security)"
            ))
        } else {
            Ok(unsafe { Retained::retain(content).unwrap() })
        };
        let _ = tx.send(r);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    rx.recv_timeout(Duration::from_secs(10))
        .context("ScreenCaptureKit did not answer")?
}

pub fn find_display(content: &SCShareableContent, id: u32) -> Result<Retained<SCDisplay>> {
    let displays = unsafe { content.displays() };
    displays
        .iter()
        .find(|d| unsafe { d.displayID() } == id)
        .with_context(|| format!("display {id} not found"))
}

pub struct Capture {
    stream: Retained<SCStream>,
    _output: Retained<StreamOutput>,
}

impl Capture {
    pub fn start(
        display: &SCDisplay,
        width: u32,
        height: u32,
        fps: u32,
        encoder: Arc<Encoder>,
    ) -> Result<Self> {
        unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            );
            let cfg = SCStreamConfiguration::new();
            cfg.setWidth(width as usize);
            cfg.setHeight(height as usize);
            cfg.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            cfg.setMinimumFrameInterval(CMTime::new(1, fps as i32));
            cfg.setQueueDepth(5); // the encoder keeps the newest one
            cfg.setShowsCursor(true);
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &cfg,
                None,
            );
            let output = StreamOutput::new(encoder);
            let queue = DispatchQueue::new("frame-display.capture", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("addStreamOutput: {}", e.localizedDescription()))?;
            let (tx, rx) = mpsc::channel();
            let done = RcBlock::new(move |err: *mut NSError| {
                let r = if err.is_null() {
                    Ok(())
                } else {
                    Err(anyhow!("startCapture: {}", (*err).localizedDescription()))
                };
                let _ = tx.send(r);
            });
            stream.startCaptureWithCompletionHandler(Some(&done));
            rx.recv_timeout(Duration::from_secs(10))
                .context("startCapture did not answer")??;
            info!("capture: started {width}x{height} @ {fps} fps");
            Ok(Capture {
                stream,
                _output: output,
            })
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

/// Pixel size of a display's current mode (Retina displays report points elsewhere).
pub fn display_pixels(id: u32) -> Result<(u32, u32)> {
    use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode};
    let mode = CGDisplayCopyDisplayMode(id).ok_or_else(|| anyhow!("no mode for display {id}"))?;
    let (w, h) = (
        CGDisplayMode::pixel_width(Some(&mode)),
        CGDisplayMode::pixel_height(Some(&mode)),
    );
    if w == 0 || h == 0 {
        bail!("display {id} has no pixel size");
    }
    Ok((w as u32, h as u32))
}
