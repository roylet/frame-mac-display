//! Valve's eye-server (`/dev/shm/eye-server.mmap`): gaze, read the way frameeyeosc does (MIT, konsti219/frameeyeosc;
//! layout from its ABI table). Pull model: set `metadata_requested` under the header mutex, wait on `sequence` with a
//! futex, read the record under the mutex. Nothing else is written. Unknown versions are refused
//! (a SteamOS update may change it: callers fall back to head direction).
//! From FrameHands (same author).
#![allow(dead_code)]

use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::ptr;
use std::time::Duration;

pub const PATH: &str = "/dev/shm/eye-server.mmap";

/// (file size, record offset) for known versions.
fn abi(version: u32) -> Option<(usize, usize)> {
    match version {
        4 => Some((0x4f21a, 0x152)),
        5 => Some((0x4f21f, 0x157)),
        _ => None,
    }
}

const OFF_INITIALIZED: usize = 0x04;
const OFF_MUTEX: usize = 0x08;
const OFF_SEQUENCE: usize = 0x38;
const OFF_REQUESTED: usize = 0x3c;

/// One gaze sample. Directions are head-relative unit vectors, -Z forward, +Y up.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Gaze {
    /// CLOCK_MONOTONIC seconds.
    pub sample_time: f64,
    /// Left, right (after stereo fusion).
    pub dir: [[f32; 3]; 2],
    pub cov: [[f32; 3]; 2],
    /// Head-relative, metres.
    pub fixation: [f32; 3],
    /// Raw lid openness (Valve's scale: ~0.27 shut, ~0.72 open).
    pub openness: [f32; 2],
}

impl Gaze {
    /// Parses a packed record (frameeyeosc's EyeDataMmap). None unless the producer says it's valid.
    pub fn parse(r: &[u8]) -> Option<Gaze> {
        if r.len() < 0x81 {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(r[o..o + 4].try_into().unwrap());
        let f = |o: usize| f32::from_le_bytes(r[o..o + 4].try_into().unwrap());
        let v3 = |o: usize| [f(o), f(o + 4), f(o + 8)];
        if u32_at(0) != 1 {
            return None;
        }
        Some(Gaze {
            sample_time: f64::from_le_bytes(r[5..13].try_into().unwrap()),
            dir: [v3(0x0d), v3(0x19)],
            cov: [v3(0x25), v3(0x31)],
            fixation: v3(0x3d),
            openness: [f(0x79), f(0x7d)],
        })
    }

    /// Both eyes' mean direction, normalised.
    pub fn combined(&self) -> [f32; 3] {
        let [a, b] = self.dir;
        let m = [a[0] + b[0], a[1] + b[1], a[2] + b[2]];
        let n = (m[0] * m[0] + m[1] * m[1] + m[2] * m[2]).sqrt().max(1e-6);
        [m[0] / n, m[1] / n, m[2] / n]
    }
}

pub struct EyeServer {
    base: *mut u8,
    len: usize,
    record: usize,
    pub version: u32,
}

// The mapping is only touched through volatile reads, the shared mutex and futex.
unsafe impl Send for EyeServer {}

impl EyeServer {
    pub fn open() -> io::Result<EyeServer> {
        let file = OpenOptions::new().read(true).write(true).open(PATH)?;
        let len = file.metadata()?.len() as usize;
        if len < 0x40 {
            return Err(io::Error::other("eye-server: too small"));
        }
        // SAFETY: a shared mapping of the whole file; unmapped in Drop.
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mut me = EyeServer {
            base: base.cast(),
            len,
            record: 0,
            version: 0,
        };
        me.version = me.read_u32(0);
        let (size, record) = abi(me.version).ok_or_else(|| {
            io::Error::other(format!("eye-server: unknown version {}", me.version))
        })?;
        if len < size || me.read_u32(OFF_INITIALIZED) != 1 {
            return Err(io::Error::other("eye-server: not initialised or too small"));
        }
        me.record = record;
        Ok(me)
    }

    fn read_u32(&self, off: usize) -> u32 {
        // SAFETY: off + 4 <= len (checked by callers via abi/len), aligned header fields.
        unsafe { ptr::read_volatile(self.base.add(off).cast::<u32>()) }
    }

    fn lock(&self) -> io::Result<Lock> {
        let m: *mut libc::pthread_mutex_t = unsafe { self.base.add(OFF_MUTEX).cast() };
        let code = unsafe { libc::pthread_mutex_lock(m) };
        if code == libc::EOWNERDEAD {
            let r = unsafe { libc::pthread_mutex_consistent(m) };
            if r != 0 {
                unsafe { libc::pthread_mutex_unlock(m) };
                return Err(io::Error::from_raw_os_error(r));
            }
        } else if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(Lock(m))
    }

    /// Requests a sample and waits up to `timeout` for it. Ok(None): nothing new, or not valid.
    pub fn next(&mut self, timeout: Duration) -> io::Result<Option<Gaze>> {
        let seq_ptr: *const u32 = unsafe { self.base.add(OFF_SEQUENCE).cast() };
        let seq = {
            let _g = self.lock()?;
            let s = unsafe { ptr::read_volatile(seq_ptr) };
            unsafe { ptr::write_volatile(self.base.add(OFF_REQUESTED).cast::<u32>(), 1) };
            s
        };
        let ts = libc::timespec {
            tv_sec: timeout.as_secs() as _,
            tv_nsec: timeout.subsec_nanos() as _,
        };
        let r = unsafe {
            libc::syscall(
                libc::SYS_futex,
                seq_ptr,
                libc::FUTEX_WAIT,
                seq,
                &ts as *const libc::timespec,
            )
        };
        if r == -1 {
            let e = io::Error::last_os_error();
            if !matches!(
                e.raw_os_error(),
                Some(libc::EAGAIN | libc::EINTR | libc::ETIMEDOUT)
            ) {
                return Err(e);
            }
        }
        let _g = self.lock()?;
        if unsafe { ptr::read_volatile(seq_ptr) } == seq {
            return Ok(None);
        }
        let mut buf = [0u8; 0x81];
        // SAFETY: record + 0x81 <= size <= len (abi table).
        unsafe {
            ptr::copy_nonoverlapping(self.base.add(self.record), buf.as_mut_ptr(), buf.len())
        };
        Ok(Gaze::parse(&buf))
    }
}

struct Lock(*mut libc::pthread_mutex_t);
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { libc::pthread_mutex_unlock(self.0) };
    }
}

impl Drop for EyeServer {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_packed_record() {
        let mut r = vec![0u8; 0x81];
        r[0..4].copy_from_slice(&1u32.to_le_bytes());
        r[5..13].copy_from_slice(&12.5f64.to_le_bytes());
        for (i, v) in [0.0f32, 0.0, -1.0, 0.1, 0.0, -0.99].iter().enumerate() {
            r[0x0d + i * 4..0x11 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        r[0x79..0x7d].copy_from_slice(&0.7f32.to_le_bytes());
        let g = Gaze::parse(&r).unwrap();
        assert_eq!(g.sample_time, 12.5);
        assert_eq!(g.dir[1], [0.1, 0.0, -0.99]);
        assert_eq!(g.openness[0], 0.7);
        assert!(g.combined()[2] < -0.99);
        r[0] = 0;
        assert!(Gaze::parse(&r).is_none());
    }
}
