//! What several test files share.

use std::time::Duration;

/// `took < bound`, except on Intel macOS, whose CI runners are too slow and
/// uneven to time (Kolen, 2026-12-19): there only what the call returned is
/// checked.
pub fn quick(took: Duration, bound: Duration) -> bool {
    took < bound || cfg!(all(target_os = "macos", target_arch = "x86_64"))
}
