//! Text on the clipboard of the window station this process belongs to.
//!
//! Only the session agent can call these usefully. The clipboard belongs to a window station, and
//! the service lives in session 0, whose window station is not the one the user copies into.
//!
//! Writing needs a window: `EmptyClipboard` makes whichever window opened the clipboard its owner,
//! and with no window `SetClipboardData` fails. The owner is then sent `WM_DESTROYCLIPBOARD` when
//! somebody else empties it, which is a *sent* message, so the window's thread must keep pumping or
//! the application copying next hangs. [`crate::message_window::MessageWindow`] does both.

use std::time::Duration;

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};

use crate::Win32Error;

/// `CF_UNICODETEXT`. Windows synthesises the ANSI and OEM text formats from it for readers that ask.
const CF_UNICODETEXT: u32 = 13;

/// Another application can hold the clipboard open, briefly, while it copies or pastes. Waiting a
/// little is usually enough; this bounds how long a request is held up by one that never lets go.
const OPEN_ATTEMPTS: u32 = 20;
const OPEN_RETRY: Duration = Duration::from_millis(10);

/// The clipboard's change counter. It moves every time anybody puts something on the clipboard, and
/// never otherwise, so comparing two readings says whether anything was copied in between.
pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Reads the clipboard's text, or `None` when what is on it is not text.
pub fn read_text() -> Result<Option<String>, Win32Error> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return Ok(None);
    }

    let _open = Opened::open(std::ptr::null_mut())?;

    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        // Gone between the check and the open, or rendered by an owner that failed to.
        return Ok(None);
    }

    // SAFETY: clipboard data is a global memory handle the clipboard owns; it stays valid while
    // the clipboard is open, and is only read here.
    unsafe {
        let data = GlobalLock(handle) as *const u16;
        if data.is_null() {
            return Err(Win32Error::last("GlobalLock failed on the clipboard's text"));
        }

        // Bounded by the allocation rather than trusting the terminator: the text is whatever another
        // application wrote, and need not be terminated at all.
        let units = GlobalSize(handle) / 2;
        let slice = std::slice::from_raw_parts(data, units);
        let length = slice.iter().position(|&unit| unit == 0).unwrap_or(units);
        let text = String::from_utf16_lossy(&slice[..length]);

        GlobalUnlock(handle);
        Ok(Some(text))
    }
}

/// Replaces the clipboard's contents with `text`, owned by `owner`. Returns the sequence number
/// once written, which is the reading that means "nothing copied since".
pub fn write_text(owner: HWND, text: &str) -> Result<u32, Win32Error> {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;

    let open = Opened::open(owner)?;

    unsafe {
        if EmptyClipboard() == 0 {
            return Err(Win32Error::last("EmptyClipboard failed"));
        }

        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if memory.is_null() {
            return Err(Win32Error::last("GlobalAlloc failed for the clipboard's text"));
        }

        let destination = GlobalLock(memory) as *mut u16;
        if destination.is_null() {
            let error = Win32Error::last("GlobalLock failed for the clipboard's text");
            GlobalFree(memory);
            return Err(error);
        }

        std::ptr::copy_nonoverlapping(units.as_ptr(), destination, units.len());
        GlobalUnlock(memory);

        // On success the clipboard owns the memory; on failure it is still ours to free.
        if SetClipboardData(CF_UNICODETEXT, memory as HANDLE).is_null() {
            let error = Win32Error::last("SetClipboardData failed");
            GlobalFree(memory);
            return Err(error);
        }
    }

    // Read once closed. MEASURED: a reading taken while still open was already out of date by the
    // time anybody else looked, so "nothing copied since" always came out false.
    drop(open);
    Ok(sequence_number())
}

/// The clipboard, open, until dropped.
struct Opened;

impl Opened {
    fn open(owner: HWND) -> Result<Self, Win32Error> {
        for attempt in 1..=OPEN_ATTEMPTS {
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(Self);
            }

            if attempt < OPEN_ATTEMPTS {
                std::thread::sleep(OPEN_RETRY);
            }
        }

        Err(Win32Error::last("OpenClipboard failed: another application is holding the clipboard open"))
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}
