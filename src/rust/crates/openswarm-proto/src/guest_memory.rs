//! Pure guest memory accounting shared by launch preflight and guest init.
//! These are byte-capacity limits; no model-token or monetary accounting lives here.

/// Runner tmpfs allocation, MiB.
pub const RUNNER_MIB: u64 = 16;
/// Prompt-file allowance per episode, KiB.
pub const PROMPT_KIB: u64 = 32;
/// Default guest process headroom, MiB.
pub const DEFAULT_HEADROOM_MIB: u64 = 128;
/// Default output cap per stdout/stderr stream per episode, KiB.
pub const DEFAULT_OUTPUT_CAP_KIB: u64 = 1024;
/// Minimum guest process headroom, MiB.
pub const MIN_HEADROOM_MIB: u64 = 64;

/// Simultaneously charged guest memory. Files retained from every episode remain charged.
#[derive(Clone, Copy, Debug)]
pub struct MemoryBudget {
    pub mem_mib: u64,
    pub work_mib: u64,
    pub tmp_mib: u64,
    pub episodes: u32,
    pub output_cap_kib: u64,
    pub headroom_mib: u64,
    pub bundle_mib: u64,
}

impl MemoryBudget {
    /// Total charge rounded upward to MiB. Impossible overflowing inputs fail closed at u64::MAX.
    pub fn required_mib(self) -> u64 {
        let files = (u128::from(self.episodes) *
            (u128::from(PROMPT_KIB) + 2 * u128::from(self.output_cap_kib)))
        .div_ceil(1024);
        let total = u128::from(self.mem_mib) +
            u128::from(self.work_mib) +
            u128::from(self.tmp_mib) +
            u128::from(RUNNER_MIB) +
            files +
            u128::from(self.headroom_mib) +
            u128::from(self.bundle_mib);
        total.min(u128::from(u64::MAX)) as u64
    }
}

/// Conservative preflight usable memory: configured RAM minus an 8%, minimum 64 MiB kernel
/// reserve. Guest init still checks against the actual MemTotal after boot.
pub fn available_mib(configured_mib: u64) -> u64 {
    let reserve = ((u128::from(configured_mib) * 8 / 100).max(64)) as u64;
    configured_mib.saturating_sub(reserve)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_episode_outputs_and_bundle_are_charged_without_overflow() {
        let base = MemoryBudget {
            mem_mib: 256,
            work_mib: 32,
            tmp_mib: 32,
            episodes: 2,
            output_cap_kib: DEFAULT_OUTPUT_CAP_KIB,
            headroom_mib: DEFAULT_HEADROOM_MIB,
            bundle_mib: 0,
        };
        assert_eq!(base.required_mib(), 469);
        assert!(base.required_mib() < available_mib(1024));
        assert!(MemoryBudget { episodes: 1000, ..base }.required_mib() > available_mib(1024));
        assert_eq!(MemoryBudget { bundle_mib: 4, ..base }.required_mib(), 473);
        assert_eq!(
            MemoryBudget { mem_mib: u64::MAX, work_mib: u64::MAX, ..base }.required_mib(),
            u64::MAX
        );
        assert_eq!(available_mib(32), 0);
    }
}
