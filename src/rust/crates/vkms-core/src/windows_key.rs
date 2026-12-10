//! How the Windows key is blocked while this machine drives another.
//!
//! Swallowing the Windows key in the low-level hook is not enough. Measured on Windows 11 with a
//! physical keyboard: the hook saw Win down, G down, G up and Win up, swallowed all four, and Xbox
//! Game Bar opened anyway. Injected keys were blocked; physical ones were not. So Windows-key
//! shortcuts leaked to the local machine while every keystroke was also forwarded.
//!
//! So this does what PowerToys does to disable a Windows-key shortcut: **let the key-down through**,
//! and as soon as another key is pressed while it is held, swallow that key and release the Windows
//! key locally at once -- a dummy key down and up first, so the release is not taken as a lone press
//! that opens Start, then the key-up. The physical key-up is swallowed when it comes. A Windows key
//! tapped on its own gets the same quiet release when it comes up.
//!
//! Both halves were measured with a physical Win+G, and each alone failed: swallowing only G while
//! letting Win through still opened Game Bar, whether the release came when Win was lifted or at
//! G. What finally worked was the release injected from inside the hook callback, at G, before the
//! callback returns. Handed to another thread to inject a few milliseconds later, it did not.
//!
//! Which keys need that release is recorded per key-down, not read from the engaged state when the
//! key comes up: control may return to this machine while the key is held, and the release still
//! has to be quiet.
//!
//! Known consequence: Win+L locks this machine as well as the one being driven. Windows handles it
//! before any hook runs, and it now sees the Windows key held.
//!
//! Runs in the hook callback: atomics only, no allocation, no lock.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::hotkeys::{VK_LWIN, VK_RWIN};

/// What the hook does with a key event, as far as the Windows key is concerned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowsKeyAction {
    /// Not a Windows-key event this needs to handle; the ordinary rules apply.
    Ordinary,

    /// A Windows key-down while driving: forward it, and also let it through locally.
    PassThrough,

    /// The release of a key that was let through: swallow it, and have the key released quietly
    /// with [`WindowsKeyGate::take_pending`]. Forwarded too if still driving.
    SwallowAndReleaseQuietly,

    /// The release of a key already released quietly: swallow it, and forward it if still driving.
    Swallow,

    /// Another key pressed while a Windows key that was let through is held: the ordinary rules
    /// apply to this key, and the Windows key is to be released quietly now, before anything else.
    OrdinaryAndReleaseQuietly,
}

#[derive(Default)]
pub struct WindowsKeyGate {
    /// One bit per Windows key let through locally and not yet released.
    passed: AtomicU32,

    /// One bit per Windows key whose quiet release is waiting to be injected.
    pending: AtomicU32,

    /// One bit per Windows key released quietly while still physically held, whose key-up is yet
    /// to come and must be swallowed.
    released_early: AtomicU32,
}

fn bit(virtual_key: u16) -> Option<u32> {
    match virtual_key {
        VK_LWIN => Some(1 << 0),
        VK_RWIN => Some(1 << 1),
        _ => None,
    }
}

const KEYS: [u16; 2] = [VK_LWIN, VK_RWIN];

impl WindowsKeyGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decides one keyboard event. `engaged` is whether this machine is driving another.
    pub fn on_key(&self, virtual_key: u16, is_up: bool, engaged: bool) -> WindowsKeyAction {
        let Some(bit) = bit(virtual_key) else {
            // A chord in the making. Only while driving: once control has returned, the person is
            // using this machine, and Win+E should work.
            if !is_up && engaged {
                let held = self.passed.swap(0, Ordering::AcqRel);
                if held != 0 {
                    self.released_early.fetch_or(held, Ordering::AcqRel);
                    self.pending.fetch_or(held, Ordering::AcqRel);
                    return WindowsKeyAction::OrdinaryAndReleaseQuietly;
                }
            }
            return WindowsKeyAction::Ordinary;
        };

        if !is_up {
            if !engaged {
                return WindowsKeyAction::Ordinary;
            }

            if self.released_early.load(Ordering::Acquire) & bit != 0 {
                // Auto-repeat after the quiet release: letting it through would press it again.
                return WindowsKeyAction::Swallow;
            }

            // Auto-repeat lands here too, harmlessly: the key is already down locally.
            self.passed.fetch_or(bit, Ordering::AcqRel);
            return WindowsKeyAction::PassThrough;
        }

        if self.released_early.fetch_and(!bit, Ordering::AcqRel) & bit != 0 {
            return WindowsKeyAction::Swallow;
        }

        if self.passed.fetch_and(!bit, Ordering::AcqRel) & bit == 0 {
            // Its key-down was not let through, so neither is anything special about its key-up.
            return WindowsKeyAction::Ordinary;
        }

        self.pending.fetch_or(bit, Ordering::AcqRel);
        WindowsKeyAction::SwallowAndReleaseQuietly
    }

    /// The Windows keys waiting for a quiet release, as virtual keys. Each is returned once.
    pub fn take_pending(&self) -> impl Iterator<Item = u16> {
        let bits = self.pending.swap(0, Ordering::AcqRel);
        KEYS.into_iter().filter(move |&key| bits & bit(key).unwrap_or(0) != 0)
    }

    /// Whether any Windows key is held down locally because it was let through, and not yet
    /// released quietly.
    pub fn any_passed(&self) -> bool {
        self.passed.load(Ordering::Acquire) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u16 = 0x47;

    #[test]
    fn other_keys_are_not_its_business() {
        let gate = WindowsKeyGate::new();
        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(G, false, true));
        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(G, true, true));
    }

    #[test]
    fn while_idle_the_windows_key_behaves_normally() {
        let gate = WindowsKeyGate::new();
        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(VK_LWIN, false, false));
        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(VK_LWIN, true, false));
        assert_eq!(0, gate.take_pending().count());
    }

    #[test]
    fn while_driving_the_key_down_passes_and_the_release_is_quiet() {
        let gate = WindowsKeyGate::new();

        assert_eq!(WindowsKeyAction::PassThrough, gate.on_key(VK_LWIN, false, true));
        assert!(gate.any_passed());

        // A tap with nothing in between needs the dummy as much as a chord does: a lone press and
        // release opens Start.
        assert_eq!(WindowsKeyAction::SwallowAndReleaseQuietly, gate.on_key(VK_LWIN, true, true));
        assert_eq!(vec![VK_LWIN], gate.take_pending().collect::<Vec<_>>());
        assert!(!gate.any_passed());
    }

    #[test]
    fn a_pending_release_is_handed_out_once() {
        let gate = WindowsKeyGate::new();
        gate.on_key(VK_RWIN, false, true);
        gate.on_key(VK_RWIN, true, true);

        assert_eq!(vec![VK_RWIN], gate.take_pending().collect::<Vec<_>>());
        assert_eq!(0, gate.take_pending().count());
    }

    #[test]
    fn auto_repeat_does_not_ask_for_two_releases() {
        let gate = WindowsKeyGate::new();
        gate.on_key(VK_LWIN, false, true);
        gate.on_key(VK_LWIN, false, true);
        gate.on_key(VK_LWIN, false, true);

        assert_eq!(WindowsKeyAction::SwallowAndReleaseQuietly, gate.on_key(VK_LWIN, true, true));
        assert_eq!(1, gate.take_pending().count());
    }

    #[test]
    fn released_after_control_returned_is_still_quiet() {
        let gate = WindowsKeyGate::new();
        gate.on_key(VK_LWIN, false, true);

        // Control comes back to this machine while the key is still held.
        assert_eq!(WindowsKeyAction::SwallowAndReleaseQuietly, gate.on_key(VK_LWIN, true, false));
        assert_eq!(vec![VK_LWIN], gate.take_pending().collect::<Vec<_>>());
    }

    #[test]
    fn pressed_before_driving_started_is_released_as_usual() {
        let gate = WindowsKeyGate::new();
        gate.on_key(VK_LWIN, false, false);

        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(VK_LWIN, true, true));
        assert_eq!(0, gate.take_pending().count());
    }

    #[test]
    fn a_chord_releases_the_windows_key_at_once() {
        let gate = WindowsKeyGate::new();
        assert_eq!(WindowsKeyAction::PassThrough, gate.on_key(VK_LWIN, false, true));

        // G is swallowed by the ordinary rules; the Windows key goes up locally before anything else.
        assert_eq!(WindowsKeyAction::OrdinaryAndReleaseQuietly, gate.on_key(G, false, true));
        assert_eq!(vec![VK_LWIN], gate.take_pending().collect::<Vec<_>>());
        assert!(!gate.any_passed());

        // Further keys in the chord, and the Windows key's auto-repeat, change nothing locally.
        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(G, true, true));
        assert_eq!(WindowsKeyAction::Swallow, gate.on_key(VK_LWIN, false, true));
        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(G, false, true));

        // The physical key-up is swallowed, and asks for no second release.
        assert_eq!(WindowsKeyAction::Swallow, gate.on_key(VK_LWIN, true, true));
        assert_eq!(0, gate.take_pending().count());

        // And the next press starts afresh.
        assert_eq!(WindowsKeyAction::PassThrough, gate.on_key(VK_LWIN, false, true));
    }

    #[test]
    fn once_control_has_returned_a_chord_is_left_alone() {
        let gate = WindowsKeyGate::new();
        gate.on_key(VK_LWIN, false, true);

        assert_eq!(WindowsKeyAction::Ordinary, gate.on_key(G, false, false));
        assert_eq!(WindowsKeyAction::SwallowAndReleaseQuietly, gate.on_key(VK_LWIN, true, false));
    }

    #[test]
    fn the_two_windows_keys_are_independent() {
        let gate = WindowsKeyGate::new();
        gate.on_key(VK_LWIN, false, true);
        gate.on_key(VK_RWIN, false, true);

        assert_eq!(WindowsKeyAction::SwallowAndReleaseQuietly, gate.on_key(VK_RWIN, true, true));
        assert!(gate.any_passed(), "left is still held");
        assert_eq!(vec![VK_RWIN], gate.take_pending().collect::<Vec<_>>());
    }
}
