//! Answers the service's clipboard requests, on the Default desktop's agent only.
//!
//! The work happens on a message window's thread. Putting text on the clipboard makes a window its
//! owner, and Windows later *sends* that window `WM_DESTROYCLIPBOARD` when somebody else copies; a
//! thread that is not pumping would hang that application until it did. A second thread waits on
//! the mailbox and hands each request to the window.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use vkms_ipc::{AgentChannel, ClipboardReply, ClipboardRequest};
use vkms_win::clipboard;
use vkms_win::message_window::MessageWindow;
use vkms_win::Win32Error;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;

/// Posted to the window: a request is waiting in the mailbox.
const WM_APP_SERVE: u32 = WM_APP + 0x10;

pub struct ClipboardServant {
    stop: Arc<AtomicBool>,
    waiter: Option<JoinHandle<()>>,
    _window: Arc<MessageWindow>,
}

impl ClipboardServant {
    /// Starts answering, if this agent's channel carries the clipboard. `None` when it does not.
    pub fn start(channel: &Arc<AgentChannel>) -> Result<Option<Self>, Win32Error> {
        if channel.clipboard.is_none() {
            return Ok(None);
        }

        let serving = Arc::clone(channel);
        let window = Arc::new(MessageWindow::new(
            "Clipboard",
            false,
            Box::new(move |hwnd, message, _, _| {
                if message != WM_APP_SERVE {
                    return None;
                }

                if let Some(mailbox) = &serving.clipboard {
                    mailbox.serve(|request| answer(hwnd, request));
                }

                Some(0)
            }),
        )?);

        let stop = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (stop, window, channel) = (Arc::clone(&stop), Arc::clone(&window), Arc::clone(channel));

            std::thread::Builder::new()
                .name("VirtualKmSwitch.Agent.ClipboardWait".into())
                .spawn(move || {
                    let Some(mailbox) = &channel.clipboard else {
                        return;
                    };

                    while !stop.load(Ordering::Acquire) {
                        if mailbox.wait_for_request(Duration::from_millis(100)) {
                            window.post(WM_APP_SERVE, 0, 0);
                        }
                    }
                })
                .map_err(|error| Win32Error::with_code(0, format!("could not start the clipboard thread: {error}")))?
        };

        log::info!("answering clipboard requests");
        Ok(Some(Self { stop, waiter: Some(waiter), _window: window }))
    }
}

impl Drop for ClipboardServant {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
    }
}

fn answer(owner: HWND, request: ClipboardRequest) -> ClipboardReply {
    match request {
        ClipboardRequest::Read { unless_sequence } => {
            let sequence = clipboard::sequence_number();
            if unless_sequence == Some(sequence) {
                return ClipboardReply::Done { sequence, text: None };
            }

            match clipboard::read_text() {
                Ok(text) => ClipboardReply::Done { sequence, text },
                Err(error) => {
                    log::warn!("could not read the clipboard: {error}");
                    ClipboardReply::Failed
                }
            }
        }

        ClipboardRequest::Write { text: None } => ClipboardReply::Done { sequence: clipboard::sequence_number(), text: None },

        ClipboardRequest::Write { text: Some(text) } => match clipboard::write_text(owner, &text) {
            Ok(sequence) => {
                log::info!("put {} characters of text on the clipboard", text.chars().count());
                ClipboardReply::Done { sequence, text: None }
            }
            Err(error) => {
                log::warn!("could not write the clipboard: {error}");
                ClipboardReply::Failed
            }
        },
    }
}
