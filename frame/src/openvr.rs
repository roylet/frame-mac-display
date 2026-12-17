//! Thin OpenVR wrapper: loads SteamVR's `libopenvr_api.so` at runtime and uses the C function
//! tables (`FnTable:IVR...`) from the vendored 2.18.4 header (`frame/openvr`).
//!
//! Safety notes for the Frame (see project notes): never feed video through `SetOverlayRaw`
//! (it allocates a shared-memory block per call and crashed the compositor); video goes through
//! `SetOverlayTexture` with Vulkan images, once per new decoded frame.

#![allow(dead_code)]

use std::ffi::{CStr, CString, c_char};
use std::ptr;

use anyhow::{Context, Result, bail};

/// The sort order every overlay starts with: above Full immersion's faces (0) and their
/// windows (1).
pub const SORT_ABOVE_SURROUND: u32 = 2;

#[allow(
    clippy::all,
    unused_imports,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
pub mod sys {
    include!("../openvr/bindings.rs");
}
use sys::*;

const LIB_PATHS: &[&str] = &[
    "/opt/steamvr/bin/linuxarm64/libopenvr_api.so",
    "libopenvr_api.so",
];

pub type OverlayHandle = VROverlayHandle_t;

/// The space screens live in: SteamVR's raw tracking space, fixed to the room. The standing
/// space would move them whenever you recentre (hold the Steam button).
pub const ROOM: ETrackingUniverseOrigin =
    ETrackingUniverseOrigin_ETrackingUniverseOrigin_TrackingUniverseRawAndUncalibrated;

pub struct Vr {
    _lib: libloading::Library,
    shutdown: unsafe extern "C" fn(),
    pub system: &'static VR_IVRSystem_FnTable,
    pub overlay: &'static VR_IVROverlay_FnTable,
    pub compositor: &'static VR_IVRCompositor_FnTable,
    pub settings: &'static SettingsTable,
    chaperone: &'static ChaperoneSetupTable,
}

/// The start of `IVRChaperoneSetup_007`'s function table (openvr_capi.h), as far as the live
/// bounds: the only one used. The rest would change the play space, which this app never does.
#[repr(C)]
struct ChaperoneSetupTable {
    _before: [usize; 5],
    live_bounds: unsafe extern "C" fn(*mut HmdQuad_t, *mut u32) -> bool,
}

/// Four corners of a wall of the play space's boundary (openvr_capi.h).
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(non_snake_case)]
struct HmdQuad_t {
    vCorners: [HmdVector3_t; 4],
}

/// `IVRSettings_003`'s function table (openvr_capi.h; the generated bindings leave it out).
#[repr(C)]
pub struct SettingsTable {
    error_name: unsafe extern "C" fn(i32) -> *mut c_char,
    set_bool: unsafe extern "C" fn(*mut c_char, *mut c_char, bool, *mut i32),
    set_int32: unsafe extern "C" fn(*mut c_char, *mut c_char, i32, *mut i32),
    set_float: unsafe extern "C" fn(*mut c_char, *mut c_char, f32, *mut i32),
    set_string: unsafe extern "C" fn(*mut c_char, *mut c_char, *mut c_char, *mut i32),
    get_bool: unsafe extern "C" fn(*mut c_char, *mut c_char, *mut i32) -> bool,
    get_int32: unsafe extern "C" fn(*mut c_char, *mut c_char, *mut i32) -> i32,
    get_float: unsafe extern "C" fn(*mut c_char, *mut c_char, *mut i32) -> f32,
    get_string: unsafe extern "C" fn(*mut c_char, *mut c_char, *mut c_char, u32, *mut i32),
    remove_section: unsafe extern "C" fn(*mut c_char, *mut i32),
    remove_key: unsafe extern "C" fn(*mut c_char, *mut c_char, *mut i32),
}

impl SettingsTable {
    fn check(&self, e: i32, what: &str) -> Result<()> {
        if e == 0 {
            return Ok(());
        }
        let name = unsafe { CStr::from_ptr((self.error_name)(e)) }.to_string_lossy();
        bail!("{what}: {name} ({e})")
    }

    pub fn get_i32(&self, section: &str, key: &str) -> Result<i32> {
        let (s, k) = (CString::new(section)?, CString::new(key)?);
        let mut e = 0;
        let v = unsafe { (self.get_int32)(s.as_ptr() as *mut _, k.as_ptr() as *mut _, &mut e) };
        self.check(e, &format!("get {section}/{key}"))?;
        Ok(v)
    }

    pub fn set_i32(&self, section: &str, key: &str, v: i32) -> Result<()> {
        let (s, k) = (CString::new(section)?, CString::new(key)?);
        let mut e = 0;
        unsafe { (self.set_int32)(s.as_ptr() as *mut _, k.as_ptr() as *mut _, v, &mut e) };
        self.check(e, &format!("set {section}/{key}"))
    }

    pub fn get_bool(&self, section: &str, key: &str) -> Result<bool> {
        let (s, k) = (CString::new(section)?, CString::new(key)?);
        let mut e = 0;
        let v = unsafe { (self.get_bool)(s.as_ptr() as *mut _, k.as_ptr() as *mut _, &mut e) };
        self.check(e, &format!("get {section}/{key}"))?;
        Ok(v)
    }

    pub fn set_bool(&self, section: &str, key: &str, v: bool) -> Result<()> {
        let (s, k) = (CString::new(section)?, CString::new(key)?);
        let mut e = 0;
        unsafe { (self.set_bool)(s.as_ptr() as *mut _, k.as_ptr() as *mut _, v, &mut e) };
        self.check(e, &format!("set {section}/{key}"))
    }

    /// Back to SteamVR's default.
    pub fn remove(&self, section: &str, key: &str) -> Result<()> {
        let (s, k) = (CString::new(section)?, CString::new(key)?);
        let mut e = 0;
        unsafe { (self.remove_key)(s.as_ptr() as *mut _, k.as_ptr() as *mut _, &mut e) };
        self.check(e, &format!("remove {section}/{key}"))
    }
}

macro_rules! call {
    ($table:expr, $f:ident ( $($arg:expr),* )) => {
        unsafe { ($table.$f.expect(concat!(stringify!($f), " missing")))($($arg),*) }
    };
}

fn overlay_err(e: EVROverlayError, what: &str) -> Result<()> {
    if e == 0 {
        Ok(())
    } else {
        bail!("{what}: EVROverlayError {e}")
    }
}

impl Vr {
    /// Connect to the running SteamVR as an overlay application.
    pub fn init_overlay() -> Result<Self> {
        let lib = LIB_PATHS
            .iter()
            .find_map(|p| unsafe { libloading::Library::new(p) }.ok())
            .context("could not load libopenvr_api.so (is SteamVR installed?)")?;
        unsafe {
            let init: libloading::Symbol<
                unsafe extern "C" fn(*mut EVRInitError, EVRApplicationType) -> isize,
            > = lib.get(b"VR_InitInternal\0")?;
            let shutdown: libloading::Symbol<unsafe extern "C" fn()> =
                lib.get(b"VR_ShutdownInternal\0")?;
            let get_iface: libloading::Symbol<
                unsafe extern "C" fn(*const c_char, *mut EVRInitError) -> isize,
            > = lib.get(b"VR_GetGenericInterface\0")?;
            let describe: libloading::Symbol<unsafe extern "C" fn(EVRInitError) -> *const c_char> =
                lib.get(b"VR_GetVRInitErrorAsEnglishDescription\0")?;

            let mut err: EVRInitError = 0;
            init(
                &mut err,
                EVRApplicationType_EVRApplicationType_VRApplication_Overlay,
            );
            if err != 0 {
                bail!(
                    "VR_Init failed: {}",
                    CStr::from_ptr(describe(err)).to_string_lossy()
                );
            }
            let table = |version: &[u8]| -> Result<usize> {
                let v = CStr::from_bytes_with_nul(version)
                    .unwrap()
                    .to_str()
                    .unwrap();
                let name = CString::new(format!("FnTable:{v}")).unwrap();
                let mut err: EVRInitError = 0;
                let p = get_iface(name.as_ptr(), &mut err);
                if err != 0 || p == 0 {
                    bail!(
                        "{v} unavailable: {}",
                        CStr::from_ptr(describe(err)).to_string_lossy()
                    );
                }
                Ok(p as usize)
            };
            let system = &*(table(IVRSystem_Version)? as *const VR_IVRSystem_FnTable);
            let overlay = &*(table(IVROverlay_Version)? as *const VR_IVROverlay_FnTable);
            let compositor = &*(table(IVRCompositor_Version)? as *const VR_IVRCompositor_FnTable);
            let settings = &*(table(IVRSettings_Version)? as *const SettingsTable);
            let chaperone =
                &*(table(IVRChaperoneSetup_Version)? as *const ChaperoneSetupTable);
            let shutdown = *shutdown;
            Ok(Vr {
                _lib: lib,
                shutdown,
                system,
                overlay,
                compositor,
                settings,
                chaperone,
            })
        }
    }

    pub fn vulkan_instance_extensions(&self) -> Vec<String> {
        let mut buf = vec![0 as c_char; 4096];
        let n = call!(
            self.compositor,
            GetVulkanInstanceExtensionsRequired(buf.as_mut_ptr(), buf.len() as u32)
        );
        split_exts(&buf, n)
    }

    pub fn vulkan_device_extensions(&self, physical_device: *mut std::ffi::c_void) -> Vec<String> {
        let mut buf = vec![0 as c_char; 4096];
        let n = call!(
            self.compositor,
            GetVulkanDeviceExtensionsRequired(
                physical_device.cast(),
                buf.as_mut_ptr(),
                buf.len() as u32
            )
        );
        split_exts(&buf, n)
    }

    pub fn hmd_pose(&self) -> Option<HmdMatrix34_t> {
        let mut poses: [TrackedDevicePose_t; 1] = unsafe { std::mem::zeroed() };
        call!(
            self.system,
            GetDeviceToAbsoluteTrackingPose(ROOM, 0.0, poses.as_mut_ptr(), 1)
        );
        poses[0]
            .bPoseIsValid
            .then_some(poses[0].mDeviceToAbsoluteTracking)
    }

    /// The headset's pose `seconds` from now (negative: in the past, extrapolated by SteamVR).
    pub fn hmd_pose_at(&self, seconds: f32) -> Option<HmdMatrix34_t> {
        let mut poses: [TrackedDevicePose_t; 1] = unsafe { std::mem::zeroed() };
        call!(
            self.system,
            GetDeviceToAbsoluteTrackingPose(ROOM, seconds, poses.as_mut_ptr(), 1)
        );
        poses[0]
            .bPoseIsValid
            .then_some(poses[0].mDeviceToAbsoluteTracking)
    }

    /// The headset's activity level (EDeviceActivityLevel: 0 idle, 1 in use, 2 in-use timeout,
    /// 3 standby, 4 idle timeout; -1 unknown).
    pub fn hmd_activity(&self) -> i32 {
        call!(self.system, GetTrackedDeviceActivityLevel(0))
    }

    /// Overlays with a higher sort order draw over lower ones where they overlap (equal ones:
    /// farther first). New overlays get `SORT_ABOVE_SURROUND`.
    pub fn set_sort_order(&self, h: OverlayHandle, order: u32) {
        call!(self.overlay, SetOverlaySortOrder(h, order));
    }

    /// Returns true if SteamVR asked us to quit.
    #[allow(non_upper_case_globals)]
    pub fn poll_quit(&self) -> bool {
        let mut ev: VREvent_t = unsafe { std::mem::zeroed() };
        while call!(
            self.system,
            PollNextEvent(&mut ev, std::mem::size_of::<VREvent_t>() as u32)
        ) {
            match ev.eventType {
                EVREventType_EVREventType_VREvent_Quit => return true,
                // the headset taken off / put on (logged: the away timer polls the level)
                EVREventType_EVREventType_VREvent_TrackedDeviceUserInteractionStarted
                | EVREventType_EVREventType_VREvent_TrackedDeviceUserInteractionEnded
                | EVREventType_EVREventType_VREvent_EnterStandbyMode
                | EVREventType_EVREventType_VREvent_LeaveStandbyMode
                    if ev.trackedDeviceIndex == 0 =>
                {
                    tracing::info!("headset event {}", ev.eventType)
                }
                // Recentring (holding the Steam button) moves the standing/seated spaces, not
                // ROOM: logged to confirm screens stay put.
                EVREventType_EVREventType_VREvent_StandingZeroPoseReset
                | EVREventType_EVREventType_VREvent_SeatedZeroPoseReset
                | EVREventType_EVREventType_VREvent_ChaperoneUniverseHasChanged => {
                    let m = self.raw_to_standing().m;
                    tracing::info!(
                        "SteamVR recentred (event {}); screens stay where they are; \
                         raw->standing now [{:+.4} {:+.4} {:+.4}] yaw {:+.2}°",
                        ev.eventType,
                        m[0][3],
                        m[1][3],
                        m[2][3],
                        m[0][2].atan2(m[2][2]).to_degrees()
                    )
                }
                _ => {}
            }
        }
        false
    }

    /// Standing space in terms of ROOM: maps a raw (room) pose to a standing one. Used once to
    /// move layouts saved in standing space (before ROOM) into the room.
    pub fn raw_to_standing(&self) -> HmdMatrix34_t {
        call!(self.system, GetRawZeroPoseToStandingAbsoluteTrackingPose())
    }

    /// SteamVR's id for the play space it's tracking in (see space.rs).
    pub fn universe_id(&self) -> Option<u64> {
        let mut e = 0;
        let id = call!(
            self.system,
            GetUint64TrackedDeviceProperty(
                0,
                ETrackedDeviceProperty_ETrackedDeviceProperty_Prop_CurrentUniverseId_Uint64,
                &mut e
            )
        );
        (e == 0).then_some(id)
    }

    /// The play space's boundary as SteamVR has it now: its floor corners in standing space, in
    /// the order they were drawn (empty: no boundary).
    pub fn live_bounds(&self) -> Vec<[f32; 3]> {
        let mut n = 0u32;
        unsafe { (self.chaperone.live_bounds)(ptr::null_mut(), &mut n) };
        if n == 0 || n > 4096 {
            return Vec::new();
        }
        let mut quads: Vec<HmdQuad_t> = vec![unsafe { std::mem::zeroed() }; n as usize];
        if !unsafe { (self.chaperone.live_bounds)(quads.as_mut_ptr(), &mut n) } {
            return Vec::new();
        }
        quads.truncate(n as usize);
        quads.iter().map(|q| q.vCorners[0].v).collect()
    }

    pub fn create_overlay(&self, key: &str, name: &str) -> Result<OverlayHandle> {
        let k = CString::new(key)?;
        let n = CString::new(name)?;
        let mut h: OverlayHandle = 0;
        overlay_err(
            call!(
                self.overlay,
                CreateOverlay(k.as_ptr() as *mut _, n.as_ptr() as *mut _, &mut h)
            ),
            "CreateOverlay",
        )?;
        // Full immersion's surround is drawn under everything (sort orders 0 and 1: see
        // immersion.rs), so everything else starts above it.
        self.set_sort_order(h, SORT_ABOVE_SURROUND);
        Ok(h)
    }

    pub fn destroy_overlay(&self, h: OverlayHandle) {
        call!(self.overlay, DestroyOverlay(h));
    }

    /// Show only part of the overlay's image (u, v in 0..1): picks a cell of a sprite sheet.
    pub fn set_texture_bounds(&self, h: OverlayHandle, u0: f32, v0: f32, u1: f32, v1: f32) {
        let mut b = VRTextureBounds_t {
            uMin: u0,
            vMin: v0,
            uMax: u1,
            vMax: v1,
        };
        call!(self.overlay, SetOverlayTextureBounds(h, &mut b));
    }

    /// The process with the scene focus (a game), or 0.
    pub fn scene_focus_pid(&self) -> u32 {
        call!(self.compositor, GetCurrentSceneFocusProcess())
    }

    /// Whether the laser is on this overlay right now.
    pub fn is_hover_target(&self, h: OverlayHandle) -> bool {
        call!(self.overlay, IsHoverTargetOverlay(h))
    }

    /// Another app's overlay by its key (Steam's windows: see steam_window.rs), if it exists.
    pub fn find_overlay(&self, key: &str) -> Option<OverlayHandle> {
        let k = CString::new(key).ok()?;
        let mut h: OverlayHandle = 0;
        let e = call!(self.overlay, FindOverlay(k.as_ptr() as *mut _, &mut h));
        (e == 0 && h != 0).then_some(h)
    }

    pub fn overlay_visible(&self, h: OverlayHandle) -> bool {
        call!(self.overlay, IsOverlayVisible(h))
    }

    /// The overlay's mouse area in its own units (Steam's windows: pixels): its aspect.
    pub fn overlay_mouse_scale(&self, h: OverlayHandle) -> Option<[f32; 2]> {
        let mut v = HmdVector2_t { v: [0.0; 2] };
        (call!(self.overlay, GetOverlayMouseScale(h, &mut v)) == 0).then_some(v.v)
    }

    pub fn overlay_width(&self, h: OverlayHandle) -> Option<f32> {
        let mut w = 0.0;
        (call!(self.overlay, GetOverlayWidthInMeters(h, &mut w)) == 0).then_some(w)
    }

    /// Where any overlay is, in ROOM space: placed in the room, or on a tracked device (the
    /// headset, a controller). None for the kinds SteamVR places itself (dashboard tabs, ...).
    /// Read-only.
    pub fn overlay_pose(&self, h: OverlayHandle) -> Option<(HmdMatrix34_t, &'static str)> {
        let mut kind = 0;
        if call!(self.overlay, GetOverlayTransformType(h, &mut kind)) != 0 {
            return None;
        }
        const ABSOLUTE: u32 = VROverlayTransformType_VROverlayTransformType_VROverlayTransform_Absolute as u32;
        const ON_DEVICE: u32 =
            VROverlayTransformType_VROverlayTransformType_VROverlayTransform_TrackedDeviceRelative as u32;
        match kind as u32 {
            ABSOLUTE => {
                let mut origin = 0;
                let mut m: HmdMatrix34_t = unsafe { std::mem::zeroed() };
                if call!(self.overlay, GetOverlayTransformAbsolute(h, &mut origin, &mut m)) != 0 {
                    return None;
                }
                Some(match origin {
                    ROOM => (m, "room"),
                    // standing (or seated) space → raw
                    _ => (mul34(&invert34(&self.raw_to_standing()), &m), "standing"),
                })
            }
            ON_DEVICE => {
                let mut dev = 0;
                let mut m: HmdMatrix34_t = unsafe { std::mem::zeroed() };
                if call!(
                    self.overlay,
                    GetOverlayTransformTrackedDeviceRelative(h, &mut dev, &mut m)
                ) != 0
                {
                    return None;
                }
                Some((mul34(&self.device_pose(dev)?, &m), "on a device"))
            }
            _ => None,
        }
    }

    pub fn dashboard_visible(&self) -> bool {
        call!(self.overlay, IsDashboardVisible())
    }

    pub fn set_alpha(&self, h: OverlayHandle, alpha: f32) {
        let e = call!(self.overlay, SetOverlayAlpha(h, alpha));
        if e != 0 {
            tracing::warn!("SetOverlayAlpha({alpha}): EVROverlayError {e}");
        }
    }

    pub fn set_width(&self, h: OverlayHandle, meters: f32) -> Result<()> {
        overlay_err(
            call!(self.overlay, SetOverlayWidthInMeters(h, meters)),
            "SetOverlayWidthInMeters",
        )
    }

    pub fn set_curvature(&self, h: OverlayHandle, curvature: f32) -> Result<()> {
        overlay_err(
            call!(self.overlay, SetOverlayCurvature(h, curvature)),
            "SetOverlayCurvature",
        )
    }

    pub fn set_transform(&self, h: OverlayHandle, m: &HmdMatrix34_t) -> Result<()> {
        let mut m = *m;
        overlay_err(
            call!(self.overlay, SetOverlayTransformAbsolute(h, ROOM, &mut m)),
            "SetOverlayTransformAbsolute",
        )
    }

    pub fn show(&self, h: OverlayHandle) -> Result<()> {
        overlay_err(call!(self.overlay, ShowOverlay(h)), "ShowOverlay")
    }

    pub fn hide(&self, h: OverlayHandle) {
        call!(self.overlay, HideOverlay(h));
    }

    /// Laser-pointer input as mouse events in `w`×`h` units (origin bottom-left), plus smooth
    /// scrolling from the thumbstick.
    pub fn enable_mouse(&self, h: OverlayHandle, w: f32, hgt: f32) -> Result<()> {
        overlay_err(
            call!(
                self.overlay,
                SetOverlayInputMethod(h, VROverlayInputMethod_VROverlayInputMethod_Mouse)
            ),
            "SetOverlayInputMethod",
        )?;
        let mut scale = HmdVector2_t { v: [w, hgt] };
        overlay_err(
            call!(self.overlay, SetOverlayMouseScale(h, &mut scale)),
            "SetOverlayMouseScale",
        )?;
        overlay_err(
            call!(
                self.overlay,
                SetOverlayFlag(
                    h,
                    VROverlayFlags_VROverlayFlags_SendVRSmoothScrollEvents,
                    true
                )
            ),
            "SetOverlayFlag",
        )
    }

    /// No laser input: the laser passes through to what's behind.
    pub fn disable_mouse(&self, h: OverlayHandle) {
        call!(
            self.overlay,
            SetOverlayInputMethod(h, VROverlayInputMethod_VROverlayInputMethod_None)
        );
    }

    /// Side-by-side stereo: the texture's left half is shown to the left eye, its right half to
    /// the right eye (Full immersion's surround, whose holes differ per eye).
    pub fn set_side_by_side(&self, h: OverlayHandle, on: bool) -> Result<()> {
        overlay_err(
            call!(
                self.overlay,
                SetOverlayFlag(h, VROverlayFlags_VROverlayFlags_SideBySide_Parallel, on)
            ),
            "SetOverlayFlag",
        )
    }

    /// Where each eye sits relative to the headset's pose (left, right), metres.
    pub fn eye_offsets(&self) -> [[f32; 3]; 2] {
        [EVREye_EVREye_Eye_Left, EVREye_EVREye_Eye_Right].map(|e| {
            let m = call!(self.system, GetEyeToHeadTransform(e));
            [m.m[0][3], m.m[1][3], m.m[2][3]]
        })
    }

    /// Upload a static RGBA image. Only for images that rarely change: each call allocates a
    /// shared-memory block in the compositor (see the module notes).
    pub fn set_raw_once(&self, h: OverlayHandle, rgba: &mut [u8], w: u32, hgt: u32) -> Result<()> {
        overlay_err(
            call!(
                self.overlay,
                SetOverlayRaw(h, rgba.as_mut_ptr().cast(), w, hgt, 4)
            ),
            "SetOverlayRaw",
        )
    }

    pub fn poll_overlay_event(&self, h: OverlayHandle) -> Option<VREvent_t> {
        let mut ev: VREvent_t = unsafe { std::mem::zeroed() };
        call!(
            self.overlay,
            PollNextOverlayEvent(h, &mut ev, std::mem::size_of::<VREvent_t>() as u32)
        )
        .then_some(ev)
    }

    /// Pose of any tracked device (controller, headset) in standing space.
    pub fn device_pose(&self, device: u32) -> Option<HmdMatrix34_t> {
        let mut poses: [TrackedDevicePose_t; k_unMaxTrackedDeviceCount as usize] =
            unsafe { std::mem::zeroed() };
        call!(
            self.system,
            GetDeviceToAbsoluteTrackingPose(ROOM, 0.0, poses.as_mut_ptr(), poses.len() as u32)
        );
        let p = poses.get(device as usize)?;
        p.bPoseIsValid.then_some(p.mDeviceToAbsoluteTracking)
    }

    /// Hand a rendered Vulkan image to the compositor. The image must be in
    /// TRANSFER_SRC_OPTIMAL layout and finished rendering.
    pub fn set_texture_vulkan(
        &self,
        h: OverlayHandle,
        data: &mut VRVulkanTextureData_t,
    ) -> Result<()> {
        let mut tex = Texture_t {
            handle: (data as *mut VRVulkanTextureData_t).cast(),
            eType: ETextureType_ETextureType_TextureType_Vulkan,
            eColorSpace: EColorSpace_EColorSpace_ColorSpace_Gamma,
        };
        overlay_err(
            call!(self.overlay, SetOverlayTexture(h, &mut tex)),
            "SetOverlayTexture",
        )
    }
}

impl Drop for Vr {
    fn drop(&mut self) {
        unsafe { (self.shutdown)() };
    }
}

fn split_exts(buf: &[c_char], n: u32) -> Vec<String> {
    if n == 0 {
        return Vec::new();
    }
    let s = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    s.split(' ')
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect()
}

/// A pose `dist` metres in front of the headset, upright and facing it (yaw only).
pub fn in_front_of(hmd: &HmdMatrix34_t, dist: f32) -> HmdMatrix34_t {
    let m = &hmd.m;
    let pos = [m[0][3], m[1][3], m[2][3]];
    // Headset forward is -Z; flatten it onto the floor plane.
    let (mut fx, mut fz) = (-m[0][2], -m[2][2]);
    let len = (fx * fx + fz * fz).sqrt().max(1e-4);
    fx /= len;
    fz /= len;
    let (cx, cy, cz) = (pos[0] + fx * dist, pos[1], pos[2] + fz * dist);
    // Overlay +Z must point back at the viewer: z = -forward, x = up × z.
    let z = [-fx, 0.0, -fz];
    let x = [z[2], 0.0, -z[0]];
    HmdMatrix34_t {
        m: [
            [x[0], 0.0, z[0], cx],
            [x[1], 1.0, z[1], cy],
            [x[2], 0.0, z[2], cz],
        ],
    }
}

/// `a` then `b` (rigid 3×4 transforms): a·b.
pub fn mul34(a: &HmdMatrix34_t, b: &HmdMatrix34_t) -> HmdMatrix34_t {
    let mut m = [[0.0f32; 4]; 3];
    for (r, row) in m.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a.m[r][k] * b.m[k][c]).sum::<f32>()
                + if c == 3 { a.m[r][3] } else { 0.0 };
        }
    }
    HmdMatrix34_t { m }
}

/// The inverse of a rigid transform.
pub fn invert34(a: &HmdMatrix34_t) -> HmdMatrix34_t {
    let mut m = [[0.0f32; 4]; 3];
    for r in 0..3 {
        for c in 0..3 {
            m[r][c] = a.m[c][r];
        }
        m[r][3] = -(0..3).map(|k| a.m[k][r] * a.m[k][3]).sum::<f32>();
    }
    HmdMatrix34_t { m }
}

pub fn null_mut() -> *mut std::ffi::c_void {
    ptr::null_mut()
}
