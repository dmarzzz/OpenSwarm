//! The only FFI in resource clock acquisition. No wall-time or private-origin fallback.

#![allow(unsafe_code)]

use crate::{Error, Result};

pub(super) fn monotonic_ns() -> Result<u64> {
    let mut value = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: value is an initialized, aligned timespec with a live exclusive borrow for
    // this call. CLOCK_MONOTONIC needs no owned descriptor. The syscall retains no pointer.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) } != 0 {
        return Err(Error::Io {
            source: "CLOCK_MONOTONIC",
            kind: std::io::Error::last_os_error().kind(),
        });
    }
    super::timespec_ns(i128::from(value.tv_sec), i128::from(value.tv_nsec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_monotonic_is_non_decreasing() {
        assert!(monotonic_ns().unwrap() <= monotonic_ns().unwrap());
    }

    /// Only a syscall probe, not an identity-bound Clock or Reader acceptance path.
    #[test]
    #[ignore = "entry point for an independent process CLOCK_MONOTONIC bracket"]
    fn raw_monotonic_probe() {
        println!("\nRAW_MONOTONIC {}", monotonic_ns().unwrap());
    }
}
