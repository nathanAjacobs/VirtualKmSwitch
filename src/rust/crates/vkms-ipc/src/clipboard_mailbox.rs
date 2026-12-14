//! Clipboard requests from the service to the session agent, and the agent's replies.
//!
//! The service cannot touch the user's clipboard: it belongs to the interactive window station, and
//! the service lives in session 0. So it asks the agent on the Default desktop, through this.
//!
//! One request at a time, in a shared-memory region beside the input rings, with a pair of events to
//! wake each side. Not a ring, because clipboard text is large and rare where input is small and
//! constant, and not the rings themselves, whose fixed slots are the size of one input event.
//!
//! Ownership of the region passes back and forth through a state word. The service writes only
//! while no request is outstanding, and the agent only while one is, so neither ever reads memory
//! the other is writing. A reply the service stopped waiting for is simply overwritten by the next
//! request; one that arrives late for a request it did not stop waiting for is recognised by its id.

use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use vkms_win::event::NamedEvent;
use vkms_win::security;
use vkms_win::shared_memory::SharedMemoryRegion;
use vkms_win::Win32Error;

/// The most clipboard text carried, in UTF-8 bytes. Text longer than this is not shared: it would
/// take noticeable time to move, and is rarely something anybody means to paste elsewhere.
pub const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;

const MAGIC: i64 = 0x5042_4C43_534D_4B56; // "VKMSCLBP"

const MAGIC_OFFSET: usize = 0;
const CAPACITY_OFFSET: usize = 8;
const STATE_OFFSET: usize = 12;
const REQUEST_ID_OFFSET: usize = 16;
const REPLY_ID_OFFSET: usize = 20;
const OPERATION_OFFSET: usize = 24;
const FLAGS_OFFSET: usize = 28;
const SEQUENCE_OFFSET: usize = 32;
const LENGTH_OFFSET: usize = 36;
const DATA_OFFSET: usize = 64;

/// The service may write a request.
const IDLE: u32 = 0;

/// A request is waiting for the agent, which owns the region until it replies.
const REQUESTED: u32 = 1;

/// A reply is waiting for the service.
const REPLIED: u32 = 2;

const OPERATION_READ: u32 = 1;
const OPERATION_WRITE: u32 = 2;

/// On a request: the sequence number field is meaningful. On a reply: text follows.
const FLAG_PRESENT: u32 = 1;

/// On a reply: the request could not be carried out.
const FLAG_FAILED: u32 = 2;

/// On a reply: the clipboard holds text, but more than [`MAX_TEXT_BYTES`] of it.
const FLAG_TOO_LARGE: u32 = 4;

/// What the service asks of the agent.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ClipboardRequest {
    /// The clipboard's text and sequence number. When `unless_sequence` names the sequence number
    /// the clipboard still has, nothing has been copied since and no text comes back.
    Read { unless_sequence: Option<u32> },

    /// Puts `text` on the clipboard, or, with `None`, leaves it alone. Either way the reply carries
    /// the sequence number afterwards.
    Write { text: Option<String> },
}

/// What the agent found.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ClipboardReply {
    /// The clipboard's sequence number, and its text when the request wants it and there is some.
    Done { sequence: u32, text: Option<String> },

    /// The clipboard holds more text than this carries.
    TooLarge { sequence: u32 },

    /// The clipboard could not be opened, most likely because another application held it.
    Failed,
}

pub struct ClipboardMailbox {
    region: SharedMemoryRegion,
    request_signal: NamedEvent,
    reply_signal: NamedEvent,

    /// Serialises the service's callers: there is one request slot.
    calls: Mutex<u32>,
}

impl ClipboardMailbox {
    /// Creates the mailbox, service side, before the agent is launched.
    pub fn create(name: &str, system_only: bool, global: bool) -> Result<Self, Win32Error> {
        let sddl = if system_only { security::SYSTEM_ONLY_SDDL.to_owned() } else { security::current_user_sddl()? };

        let region = SharedMemoryRegion::create(&object_name(name, global), DATA_OFFSET + MAX_TEXT_BYTES, Some(&sddl))?;
        let request_signal = NamedEvent::create(&format!("{}.Request", object_name(name, global)), Some(&sddl))?;
        let reply_signal = NamedEvent::create(&format!("{}.Reply", object_name(name, global)), Some(&sddl))?;

        let mailbox = Self { region, request_signal, reply_signal, calls: Mutex::new(0) };
        mailbox.word(STATE_OFFSET).store(IDLE, Ordering::Relaxed);
        mailbox.word(CAPACITY_OFFSET).store(MAX_TEXT_BYTES as u32, Ordering::Relaxed);
        mailbox.magic().store(MAGIC, Ordering::Release);

        Ok(mailbox)
    }

    /// Opens the mailbox, agent side, refusing one laid out differently.
    pub fn open(name: &str, global: bool) -> Result<Self, Win32Error> {
        let region = SharedMemoryRegion::open(&object_name(name, global), DATA_OFFSET + MAX_TEXT_BYTES)?;
        let request_signal = NamedEvent::open(&format!("{}.Request", object_name(name, global)))?;
        let reply_signal = NamedEvent::open(&format!("{}.Reply", object_name(name, global)))?;

        let mailbox = Self { region, request_signal, reply_signal, calls: Mutex::new(0) };

        let magic = mailbox.magic().load(Ordering::Acquire);
        let capacity = mailbox.word(CAPACITY_OFFSET).load(Ordering::Relaxed);
        if magic != MAGIC || capacity as usize != MAX_TEXT_BYTES {
            return Err(Win32Error::with_code(
                0,
                format!("'{name}' is not a clipboard mailbox of this build (magic {magic:#x}, capacity {capacity})"),
            ));
        }

        Ok(mailbox)
    }

    // --- Service side ---

    /// Sends a request and waits up to `timeout` for the reply. `None` when no reply came: the agent
    /// is not running, is wedged, or is still busy with a request given up on earlier.
    pub fn call(&self, request: &ClipboardRequest, timeout: Duration) -> Option<ClipboardReply> {
        let mut last_id = self.calls.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let deadline = Instant::now() + timeout;
        let state = self.word(STATE_OFFSET);

        // A request abandoned earlier may still hold the region. Its reply is of no use to anyone,
        // but the region is the agent's until that reply is written.
        while state.load(Ordering::Acquire) == REQUESTED {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn!("the agent is still busy with an earlier clipboard request");
                return None;
            }

            self.reply_signal.wait(left.min(Duration::from_millis(50)));
        }

        let id = last_id.wrapping_add(1);
        *last_id = id;

        let (operation, flags, sequence, text) = match request {
            ClipboardRequest::Read { unless_sequence } => {
                (OPERATION_READ, if unless_sequence.is_some() { FLAG_PRESENT } else { 0 }, unless_sequence.unwrap_or(0), None)
            }
            ClipboardRequest::Write { text } => (OPERATION_WRITE, if text.is_some() { FLAG_PRESENT } else { 0 }, 0, text.as_deref()),
        };

        let text = text.unwrap_or("");
        if text.len() > MAX_TEXT_BYTES {
            return Some(ClipboardReply::TooLarge { sequence: 0 });
        }

        // SAFETY: the state is not REQUESTED, so the agent is not touching the region.
        unsafe { self.write_data(text.as_bytes()) };
        self.word(REQUEST_ID_OFFSET).store(id, Ordering::Relaxed);
        self.word(OPERATION_OFFSET).store(operation, Ordering::Relaxed);
        self.word(FLAGS_OFFSET).store(flags, Ordering::Relaxed);
        self.word(SEQUENCE_OFFSET).store(sequence, Ordering::Relaxed);
        self.word(LENGTH_OFFSET).store(text.len() as u32, Ordering::Relaxed);

        // Release: everything above is visible to the agent before it can see the request.
        state.store(REQUESTED, Ordering::Release);
        self.request_signal.set();

        loop {
            if state.load(Ordering::Acquire) == REPLIED && self.word(REPLY_ID_OFFSET).load(Ordering::Relaxed) == id {
                let reply = self.read_reply();
                state.store(IDLE, Ordering::Release);
                return Some(reply);
            }

            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn!("the agent did not answer a clipboard request within {timeout:?}");
                return None;
            }

            self.reply_signal.wait(left.min(Duration::from_millis(50)));
        }
    }

    fn read_reply(&self) -> ClipboardReply {
        let flags = self.word(FLAGS_OFFSET).load(Ordering::Relaxed);
        let sequence = self.word(SEQUENCE_OFFSET).load(Ordering::Relaxed);

        if flags & FLAG_FAILED != 0 {
            return ClipboardReply::Failed;
        }

        if flags & FLAG_TOO_LARGE != 0 {
            return ClipboardReply::TooLarge { sequence };
        }

        // SAFETY: the state is REPLIED, so the agent has finished with the region.
        let text = (flags & FLAG_PRESENT != 0).then(|| unsafe { self.read_text() });
        ClipboardReply::Done { sequence, text }
    }

    // --- Agent side ---

    /// Blocks until a request may be waiting, or the timeout expires.
    pub fn wait_for_request(&self, timeout: Duration) -> bool {
        self.request_signal.wait(timeout)
    }

    /// Answers the waiting request, if there is one, with `handle`. Returns whether there was.
    pub fn serve(&self, handle: impl FnOnce(ClipboardRequest) -> ClipboardReply) -> bool {
        let state = self.word(STATE_OFFSET);
        if state.load(Ordering::Acquire) != REQUESTED {
            return false;
        }

        let id = self.word(REQUEST_ID_OFFSET).load(Ordering::Relaxed);
        let operation = self.word(OPERATION_OFFSET).load(Ordering::Relaxed);
        let flags = self.word(FLAGS_OFFSET).load(Ordering::Relaxed);
        let sequence = self.word(SEQUENCE_OFFSET).load(Ordering::Relaxed);

        let request = match operation {
            OPERATION_READ => Some(ClipboardRequest::Read { unless_sequence: (flags & FLAG_PRESENT != 0).then_some(sequence) }),
            // SAFETY: the state is REQUESTED, so the service has finished writing the region.
            OPERATION_WRITE => Some(ClipboardRequest::Write { text: (flags & FLAG_PRESENT != 0).then(|| unsafe { self.read_text() }) }),
            _ => None,
        };

        let reply = request.map_or(ClipboardReply::Failed, handle);

        let (flags, sequence, text) = match reply {
            ClipboardReply::Done { sequence, text: Some(text) } if text.len() > MAX_TEXT_BYTES => (FLAG_TOO_LARGE, sequence, None),
            ClipboardReply::Done { sequence, text: Some(text) } => (FLAG_PRESENT, sequence, Some(text)),
            ClipboardReply::Done { sequence, text: None } => (0, sequence, None),
            ClipboardReply::TooLarge { sequence } => (FLAG_TOO_LARGE, sequence, None),
            ClipboardReply::Failed => (FLAG_FAILED, 0, None),
        };

        let bytes = text.as_deref().unwrap_or("").as_bytes();
        // SAFETY: still REQUESTED; the region is ours until the store below.
        unsafe { self.write_data(bytes) };
        self.word(LENGTH_OFFSET).store(bytes.len() as u32, Ordering::Relaxed);
        self.word(FLAGS_OFFSET).store(flags, Ordering::Relaxed);
        self.word(SEQUENCE_OFFSET).store(sequence, Ordering::Relaxed);
        self.word(REPLY_ID_OFFSET).store(id, Ordering::Relaxed);

        state.store(REPLIED, Ordering::Release);
        self.reply_signal.set();
        true
    }

    // --- The region ---

    fn magic(&self) -> &AtomicI64 {
        // SAFETY: 8-aligned within a page-aligned view that lives as long as `self`.
        unsafe { &*(self.region.as_ptr().add(MAGIC_OFFSET) as *const AtomicI64) }
    }

    fn word(&self, offset: usize) -> &AtomicU32 {
        // SAFETY: every offset used is 4-aligned and inside the header.
        unsafe { &*(self.region.as_ptr().add(offset) as *const AtomicU32) }
    }

    /// # Safety
    /// The caller must own the region, as the state word decides.
    unsafe fn write_data(&self, bytes: &[u8]) {
        let length = bytes.len().min(MAX_TEXT_BYTES);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.region.as_ptr().add(DATA_OFFSET), length);
    }

    /// # Safety
    /// The caller must own the region, as the state word decides.
    unsafe fn read_text(&self) -> String {
        // Clamped: the length comes from the other process.
        let length = (self.word(LENGTH_OFFSET).load(Ordering::Relaxed) as usize).min(MAX_TEXT_BYTES);
        let bytes = std::slice::from_raw_parts(self.region.as_ptr().add(DATA_OFFSET), length);
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn object_name(name: &str, global: bool) -> String {
    format!(r"{}\VirtualKmSwitch.{name}", if global { "Global" } else { "Local" })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn pair(test: &str) -> (ClipboardMailbox, Arc<ClipboardMailbox>) {
        let name = format!("Test.Clipboard.{test}.{}", std::process::id());
        let service = ClipboardMailbox::create(&name, false, false).expect("create");
        let agent = Arc::new(ClipboardMailbox::open(&name, false).expect("open"));
        (service, agent)
    }

    /// An agent that keeps `text` on a pretend clipboard with sequence number `sequence`.
    fn agent(mailbox: Arc<ClipboardMailbox>, mut text: Option<String>, mut sequence: u32, requests: usize) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut served = 0;
            while served < requests {
                mailbox.wait_for_request(Duration::from_millis(100));
                served += mailbox.serve(|request| match request {
                    ClipboardRequest::Read { unless_sequence } if unless_sequence == Some(sequence) => {
                        ClipboardReply::Done { sequence, text: None }
                    }
                    ClipboardRequest::Read { .. } => ClipboardReply::Done { sequence, text: text.clone() },
                    ClipboardRequest::Write { text: Some(new) } => {
                        text = Some(new);
                        sequence += 1;
                        ClipboardReply::Done { sequence, text: None }
                    }
                    ClipboardRequest::Write { text: None } => ClipboardReply::Done { sequence, text: None },
                }) as usize;
            }
        })
    }

    #[test]
    fn text_travels_both_ways() {
        let (service, mailbox) = pair("both_ways");
        let thread = agent(mailbox, Some("on the clipboard".into()), 7, 3);
        let timeout = Duration::from_secs(5);

        assert_eq!(
            Some(ClipboardReply::Done { sequence: 7, text: Some("on the clipboard".into()) }),
            service.call(&ClipboardRequest::Read { unless_sequence: None }, timeout)
        );

        assert_eq!(
            Some(ClipboardReply::Done { sequence: 8, text: None }),
            service.call(&ClipboardRequest::Write { text: Some("ünïcødé ✓ 📋".into()) }, timeout)
        );

        assert_eq!(
            Some(ClipboardReply::Done { sequence: 8, text: Some("ünïcødé ✓ 📋".into()) }),
            service.call(&ClipboardRequest::Read { unless_sequence: Some(3) }, timeout)
        );

        thread.join().unwrap();
    }

    #[test]
    fn an_unchanged_clipboard_sends_no_text() {
        let (service, mailbox) = pair("unchanged");
        let thread = agent(mailbox, Some("old".into()), 7, 1);

        assert_eq!(
            Some(ClipboardReply::Done { sequence: 7, text: None }),
            service.call(&ClipboardRequest::Read { unless_sequence: Some(7) }, Duration::from_secs(5))
        );

        thread.join().unwrap();
    }

    #[test]
    fn an_agent_that_never_answers_times_out_and_a_late_reply_is_not_mistaken_for_the_next() {
        let (service, mailbox) = pair("late");

        assert_eq!(None, service.call(&ClipboardRequest::Read { unless_sequence: None }, Duration::from_millis(100)));

        // The first request is still outstanding; the next call waits for the region, then gets the
        // reply to its own request rather than to the abandoned one.
        let late = Arc::clone(&mailbox);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            assert!(late.serve(|_| ClipboardReply::Done { sequence: 1, text: Some("stale".into()) }));

            while !late.serve(|_| ClipboardReply::Done { sequence: 2, text: Some("fresh".into()) }) {
                late.wait_for_request(Duration::from_millis(50));
            }
        });

        assert_eq!(
            Some(ClipboardReply::Done { sequence: 2, text: Some("fresh".into()) }),
            service.call(&ClipboardRequest::Read { unless_sequence: None }, Duration::from_secs(5))
        );

        thread.join().unwrap();
    }

    #[test]
    fn text_right_at_the_limit_gets_through() {
        let (service, mailbox) = pair("at_limit");
        let text = "x".repeat(MAX_TEXT_BYTES);
        let thread = agent(mailbox, Some(text.clone()), 1, 1);

        assert_eq!(
            Some(ClipboardReply::Done { sequence: 1, text: Some(text) }),
            service.call(&ClipboardRequest::Read { unless_sequence: None }, Duration::from_secs(5))
        );

        thread.join().unwrap();
    }

    #[test]
    fn failures_and_oversized_text_are_reported() {
        let (service, mailbox) = pair("failures");
        let thread = std::thread::spawn(move || {
            let mut replies = vec![ClipboardReply::Done { sequence: 4, text: Some("x".repeat(MAX_TEXT_BYTES + 1)) }, ClipboardReply::Failed];
            while !replies.is_empty() {
                mailbox.wait_for_request(Duration::from_millis(100));
                mailbox.serve(|_| replies.remove(0));
            }
        });

        let read = ClipboardRequest::Read { unless_sequence: None };
        assert_eq!(Some(ClipboardReply::TooLarge { sequence: 4 }), service.call(&read, Duration::from_secs(5)));
        assert_eq!(Some(ClipboardReply::Failed), service.call(&read, Duration::from_secs(5)));
        thread.join().unwrap();
    }
}
