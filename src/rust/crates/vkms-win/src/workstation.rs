//! Locking the machine.

use windows_sys::Win32::System::Shutdown::LockWorkStation;

use crate::Win32Error;

/// Locks this machine, as Win+L would.
///
/// Works only from a process on the desktop that currently owns input, with a user logged in and
/// the machine not already locked; otherwise Windows refuses and this says why. Returns once the
/// request is made, before the lock screen shows.
pub fn lock() -> Result<(), Win32Error> {
    // SAFETY: takes no arguments and touches no memory of ours.
    if unsafe { LockWorkStation() } == 0 {
        return Err(Win32Error::last("LockWorkStation"));
    }

    Ok(())
}
