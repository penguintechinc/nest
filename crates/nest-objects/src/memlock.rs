//! Reviewed `mlock`-backed key buffer isolating DEKs and KEKs from swap.
//! This module is the sole location in `crates/nest-objects` permitted to invoke
//! `libc::mlock` / `libc::munlock` FFI calls under scoped `#[allow(unsafe_code)]`.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use zeroize::{Zeroize, Zeroizing};

use crate::error::{ObjectError, Result};

/// Metric counter tracking `mlock` fallbacks when `CAP_IPC_LOCK` is unavailable
/// under `require_mlock = false` (`nest_objects_mlock_degraded_total`).
static MLOCK_DEGRADED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Returns the cumulative count of degraded (unlocked) key buffer allocations
/// (`nest_objects_mlock_degraded_total`).
#[must_use]
pub fn mlock_degraded_total() -> u64 {
    MLOCK_DEGRADED_TOTAL.load(Ordering::Relaxed)
}

/// Policy controlling whether `libc::mlock` failure is fatal or degrades with telemetry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MlockPolicy {
    /// When `true` (production default), `mlock` failure fails loudly with
    /// [`ObjectError::MemlockRequired`]. When `false` (unprivileged test runners),
    /// logs a warning, increments `nest_objects_mlock_degraded_total`, and continues
    /// with `Zeroizing` memory wiping still active.
    pub require_mlock: bool,
}

impl MlockPolicy {
    /// Strict production policy requiring `CAP_IPC_LOCK` (`require_mlock = true`).
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            require_mlock: true,
        }
    }

    /// Best-effort policy allowing degraded unlocked operation in unprivileged environments.
    #[must_use]
    pub const fn best_effort() -> Self {
        Self {
            require_mlock: false,
        }
    }
}

/// Fixed-size secret key buffer pinned in RAM via `libc::mlock` and wiped with
/// `zeroize` before `libc::munlock` on `Drop`.
pub struct LockedKeyBuffer<const N: usize> {
    /// Heap-boxed so the memory address stays stable across moves while locked.
    buf: Box<Zeroizing<[u8; N]>>,
    /// True only when `libc::mlock` succeeded and must be paired with `munlock`.
    locked: bool,
}

impl<const N: usize> fmt::Debug for LockedKeyBuffer<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockedKeyBuffer")
            .field("len", &N)
            .field("locked", &self.locked)
            .field("bytes", &"<redacted>")
            .finish()
    }
}

impl<const N: usize> LockedKeyBuffer<N> {
    /// Allocates a zeroed key buffer and attempts to lock its pages into RAM.
    /// Fails loudly with [`ObjectError::MemlockRequired`] when `policy.require_mlock`
    /// is set and the OS rejects `mlock`.
    pub fn new_zeroed(policy: MlockPolicy) -> Result<Self> {
        let buf = Box::new(Zeroizing::new([0u8; N]));
        Self::lock_boxed(buf, policy, try_mlock_region)
    }

    /// Moves `bytes` into an `mlock`-protected slab, zeroizing the stack copy.
    /// Enforces `policy.require_mlock` on `libc::mlock` failure.
    pub fn from_array(mut bytes: [u8; N], policy: MlockPolicy) -> Result<Self> {
        let mut locked = Self::new_zeroed(policy)?;
        locked.buf.copy_from_slice(&bytes);
        bytes.zeroize();
        Ok(locked)
    }

    /// Copies a slice of exact length `N` into an `mlock`-protected key buffer.
    /// Returns [`ObjectError::InvalidArgument`] if `slice.len() != N`.
    pub fn from_slice(slice: &[u8], policy: MlockPolicy) -> Result<Self> {
        if slice.len() != N {
            return Err(ObjectError::InvalidArgument(format!(
                "expected key length {N}, got {}",
                slice.len()
            )));
        }
        let mut locked = Self::new_zeroed(policy)?;
        locked.buf.copy_from_slice(slice);
        Ok(locked)
    }

    /// Initializes a locked key buffer in-place via fallible closure `init`.
    /// Zeroizes the buffer automatically if `init` returns an error.
    pub fn try_from_fn<F>(policy: MlockPolicy, init: F) -> Result<Self>
    where
        F: FnOnce(&mut [u8; N]) -> Result<()>,
    {
        let mut locked = Self::new_zeroed(policy)?;
        if let Err(err) = init(&mut locked.buf) {
            locked.buf.zeroize();
            return Err(err);
        }
        Ok(locked)
    }

    /// Internal constructor parameterized by lock syscall function for deterministic
    /// unit testing of both `CAP_IPC_LOCK` success and `EPERM`/`ENOMEM` degradation.
    fn lock_boxed<L>(
        mut buf: Box<Zeroizing<[u8; N]>>,
        policy: MlockPolicy,
        locker: L,
    ) -> Result<Self>
    where
        L: FnOnce(*const u8, usize) -> std::result::Result<(), i32>,
    {
        if N == 0 {
            return Ok(Self { buf, locked: false });
        }
        let ptr = buf.as_ptr();
        match locker(ptr, N) {
            Ok(()) => Ok(Self { buf, locked: true }),
            Err(errno) => {
                if policy.require_mlock {
                    buf.zeroize();
                    return Err(ObjectError::MemlockRequired { errno });
                }
                let degraded_total = MLOCK_DEGRADED_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    errno,
                    len = N,
                    nest_objects_mlock_degraded_total = degraded_total,
                    "mlock unavailable (missing CAP_IPC_LOCK); continuing with Zeroizing-only key buffer"
                );
                Ok(Self { buf, locked: false })
            }
        }
    }

    /// Borrows the locked key bytes as a fixed-size array reference.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; N] {
        &self.buf
    }

    /// Borrows the locked key bytes as a byte slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..]
    }

    /// Returns `true` if the backing memory pages are currently `mlock`-pinned.
    #[must_use]
    pub fn is_locked(&self) -> bool {
        self.locked
    }
}

impl<const N: usize> Drop for LockedKeyBuffer<N> {
    fn drop(&mut self) {
        self.buf.zeroize();
        if self.locked && N > 0 {
            try_munlock_region(self.buf.as_ptr(), N);
            self.locked = false;
        }
    }
}

/// Safe wrapper invoking `libc::mlock` over a valid heap-pinned slice `[ptr, ptr + len)`.
#[allow(unsafe_code)]
fn try_mlock_region(ptr: *const u8, len: usize) -> std::result::Result<(), i32> {
    // SAFETY: `ptr` points to a live, heap-allocated `[u8; N]` owned by `Box<Zeroizing<[u8; N]>>`
    // for the full duration until `Drop` calls `munlock`. `len == N > 0`.
    let rc = unsafe { libc::mlock(ptr.cast::<libc::c_void>(), len) };
    if rc == 0 {
        Ok(())
    } else {
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EPERM);
        Err(errno)
    }
}

/// Safe wrapper invoking `libc::munlock` over a previously locked heap-pinned region.
#[allow(unsafe_code)]
fn try_munlock_region(ptr: *const u8, len: usize) {
    // SAFETY: `ptr` and `len` exactly match the prior successful `libc::mlock` call on the
    // still-live heap allocation owned by `self.buf`.
    let rc = unsafe { libc::munlock(ptr.cast::<libc::c_void>(), len) };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        tracing::warn!(errno, len, "munlock failed during key buffer drop");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_array_and_slice_redact_debug_output() {
        let key = LockedKeyBuffer::<32>::from_array([0xA5; 32], MlockPolicy::best_effort())
            .expect("best_effort allocation succeeds");
        assert_eq!(key.as_bytes(), &[0xA5; 32]);
        assert_eq!(key.as_slice().len(), 32);
        let debug_str = format!("{key:?}");
        assert!(debug_str.contains("<redacted>"));
        assert!(!debug_str.contains("165"));

        let err = LockedKeyBuffer::<32>::from_slice(&[1u8; 16], MlockPolicy::best_effort())
            .expect_err("wrong length must fail");
        assert!(matches!(err, ObjectError::InvalidArgument(_)));
    }

    #[test]
    fn strict_policy_fails_loudly_when_mlock_denied() {
        let buf = Box::new(Zeroizing::new([0x5Au8; 32]));
        let err = LockedKeyBuffer::lock_boxed(buf, MlockPolicy::strict(), |_, _| Err(libc::EPERM))
            .expect_err("strict policy must fail when mlock returns EPERM");
        assert!(matches!(
            err,
            ObjectError::MemlockRequired { errno } if errno == libc::EPERM
        ));
    }

    #[test]
    fn best_effort_policy_counts_degraded_metric_on_mlock_denial() {
        let before = mlock_degraded_total();
        let buf = Box::new(Zeroizing::new([0x11u8; 32]));
        let key =
            LockedKeyBuffer::lock_boxed(buf, MlockPolicy::best_effort(), |_, _| Err(libc::ENOMEM))
                .expect("best_effort must degrade cleanly");
        assert!(!key.is_locked());
        assert_eq!(mlock_degraded_total(), before + 1);
    }

    #[test]
    fn try_from_fn_initializes_and_cleans_up_on_error() {
        let ok = LockedKeyBuffer::<16>::try_from_fn(MlockPolicy::best_effort(), |dst| {
            dst.fill(0x7F);
            Ok(())
        })
        .expect("init ok");
        assert_eq!(ok.as_bytes(), &[0x7F; 16]);

        let err = LockedKeyBuffer::<16>::try_from_fn(MlockPolicy::best_effort(), |dst| {
            dst.fill(0x99);
            Err(ObjectError::Crypto("simulated kdf failure".into()))
        })
        .expect_err("init failure propagates");
        assert!(matches!(err, ObjectError::Crypto(_)));
    }
}
