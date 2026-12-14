//! Text clipboard sharing, done at the moment control moves rather than continuously.
//!
//! * **Driving begins.** This machine reads its own clipboard and shares the text with the machine
//!   it is about to drive, which puts it on its clipboard. Pasting there pastes what was copied here.
//! * **Driving ends.** This machine asks for the clipboard back. The other machine answers only if
//!   something was copied there since the text was shared, judged by the clipboard's sequence
//!   number, and the answer goes on this machine's clipboard. Leaving without copying anything
//!   leaves this machine's clipboard exactly as it was.
//!
//! Switching straight from one machine to another does both: the clipboard comes back from the
//! machine being left, and on to the one being driven next. The machine doing the driving is the
//! hub, so two machines being driven never need to talk to each other.
//!
//! The clipboard itself is out of the service's reach: it belongs to the interactive window
//! station, and the service lives in session 0. Each read or write is a request to the Default
//! desktop's agent, through [`vkms_ipc::ClipboardMailbox`].
//!
//! Everything happens on one task, in order. A share and the collect that follows it must reach the
//! other machine in that order, and the chunks of one transfer must not interleave with another's.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;
use vkms_ipc::clipboard_mailbox::MAX_TEXT_BYTES;
use vkms_ipc::pipe_server::BoxFuture;
use vkms_ipc::{ClipboardReply, ClipboardRequest};

use crate::supervisor::AgentChannels;

/// Raw bytes per wire message. Base64 makes that about 44 KB of JSON, inside the 60 KB a frame
/// carries.
const CHUNK_BYTES: usize = 32 * 1024;

const MAX_PARTS: u32 = MAX_TEXT_BYTES.div_ceil(CHUNK_BYTES) as u32;

/// How long the agent has to answer. Reading or writing the clipboard waits for any application
/// holding it open, which takes milliseconds, not seconds.
const AGENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Sends control payloads to paired machines.
pub trait ClipboardTransport: Send + Sync {
    /// Sends one payload, returning whether it was written.
    fn send(&self, peer: Uuid, payload: Vec<u8>) -> BoxFuture<bool>;
}

/// This machine's own clipboard.
pub trait LocalClipboard: Send + Sync {
    /// Carries out one request. Blocking; `None` when nothing answered.
    fn call(&self, request: &ClipboardRequest) -> Option<ClipboardReply>;

    /// Identifies whoever answers [`Self::call`] right now, so text fetched for one session's
    /// clipboard is not delivered to the next one's. `None` when nobody can.
    fn owner(&self) -> Option<usize>;
}

impl LocalClipboard for AgentChannels {
    fn call(&self, request: &ClipboardRequest) -> Option<ClipboardReply> {
        let channel = self.with(|channels| channels.iter().find(|channel| channel.clipboard.is_some()).cloned())?;
        channel.clipboard.as_ref()?.call(request, AGENT_TIMEOUT)
    }

    fn owner(&self) -> Option<usize> {
        self.with(|channels| {
            channels.iter().find(|channel| channel.clipboard.is_some()).map(|channel| Arc::as_ptr(channel) as usize)
        })
    }
}

/// One clipboard message on the wire, travelling as a control frame.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WireMessage {
    #[serde(rename = "Type")]
    kind: WireKind,

    /// Numbers a transfer, so the parts of different ones are never stitched together.
    #[serde(default)]
    transfer: u32,

    /// Which part this is, from zero, of `parts`. A share with no parts carries no text.
    #[serde(default)]
    part: u32,

    #[serde(default)]
    parts: u32,

    /// This part's bytes of UTF-8 text, base64 encoded.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    data: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
enum WireKind {
    /// From the machine starting to drive: put this text on your clipboard, and remember the
    /// clipboard as it then stands.
    ClipboardShare,

    /// From the machine that has stopped driving: send back your clipboard if anything was copied
    /// since the share.
    ClipboardCollect,

    /// The answer to a collect.
    ClipboardReturn,

    /// Any control message that is not about the clipboard.
    #[serde(other)]
    Other,
}

/// A complete message from another machine.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Received {
    Share(Option<String>),
    Collect,
    Return(String),
}

enum Job {
    /// This machine started driving `peer`.
    Started(Uuid),

    /// This machine stopped driving `peer`.
    Ended(Uuid),

    Received(Uuid, Received),
}

pub struct ClipboardSync {
    jobs: mpsc::UnboundedSender<Job>,
    assembler: Mutex<Assembler>,
}

impl ClipboardSync {
    /// Starts the task that does the work. Must be called inside the runtime.
    ///
    /// `enabled` is asked before each step, so turning the setting off takes effect at once.
    /// `target` names the machine being driven now.
    pub fn start(
        local: Arc<dyn LocalClipboard>,
        transport: Arc<dyn ClipboardTransport>,
        enabled: impl Fn() -> bool + Send + Sync + 'static,
        target: impl Fn() -> Option<Uuid> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let (jobs, received) = mpsc::unbounded_channel();

        let worker = Worker {
            local,
            transport,
            enabled: Box::new(enabled),
            target: Box::new(target),
            shared_with: HashMap::new(),
            collecting: HashMap::new(),
            next_transfer: 0,
        };

        tokio::spawn(worker.run(received));

        Arc::new(Self { jobs, assembler: Mutex::new(Assembler::default()) })
    }

    /// Hears that the machine being driven changed from `previous` to `next`.
    pub fn engagement_changed(&self, previous: Option<Uuid>, next: Option<Uuid>) {
        if previous == next {
            return;
        }

        // Collect before sharing, so text copied on the machine being left reaches the next one.
        if let Some(previous) = previous {
            let _ = self.jobs.send(Job::Ended(previous));
        }

        if let Some(next) = next {
            let _ = self.jobs.send(Job::Started(next));
        }
    }

    /// Hears a control payload from another machine. Ignores anything not about the clipboard.
    pub fn receive(&self, peer: Uuid, payload: &[u8]) {
        let Ok(message) = serde_json::from_slice::<WireMessage>(payload) else {
            return;
        };

        let complete = self.assembler.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).add(peer, message);
        if let Some(complete) = complete {
            let _ = self.jobs.send(Job::Received(peer, complete));
        }
    }
}

struct Worker {
    local: Arc<dyn LocalClipboard>,
    transport: Arc<dyn ClipboardTransport>,
    enabled: Box<dyn Fn() -> bool + Send + Sync>,
    target: Box<dyn Fn() -> Option<Uuid> + Send + Sync>,

    /// While driven: the clipboard's sequence number when each machine driving this one shared its
    /// clipboard. Anything copied since moves it.
    shared_with: HashMap<Uuid, u32>,

    /// While driving: machines asked for their clipboard back, and who answered for this machine's
    /// clipboard at the time.
    collecting: HashMap<Uuid, Option<usize>>,

    next_transfer: u32,
}

impl Worker {
    async fn run(mut self, mut jobs: mpsc::UnboundedReceiver<Job>) {
        while let Some(job) = jobs.recv().await {
            if !(self.enabled)() {
                continue;
            }

            match job {
                Job::Started(peer) => self.share_with(peer, None).await,
                Job::Ended(peer) => self.collect_from(peer).await,
                Job::Received(peer, Received::Share(text)) => self.accept_share(peer, text).await,
                Job::Received(peer, Received::Collect) => self.answer_collect(peer).await,
                Job::Received(peer, Received::Return(text)) => self.accept_return(peer, text).await,
            }
        }
    }

    /// Sends `peer` this machine's clipboard text: `text` if given, otherwise whatever is on it now.
    async fn share_with(&mut self, peer: Uuid, text: Option<String>) {
        let text = match text {
            Some(text) => Some(text),
            None => match self.call(ClipboardRequest::Read { unless_sequence: None }).await {
                Some(ClipboardReply::Done { text, .. }) => text,
                Some(ClipboardReply::TooLarge { .. }) => {
                    log::info!("the clipboard holds more text than is shared; {peer} keeps its own");
                    None
                }
                Some(ClipboardReply::Failed) | None => None,
            },
        };

        // Sent even with no text: the other machine still needs to note its clipboard as it stands,
        // or it could not tell later whether anything was copied there.
        let shared = text.as_ref().map_or(0, |text| text.chars().count());
        if self.send_text(peer, WireKind::ClipboardShare, text.as_deref().unwrap_or("")).await && shared > 0 {
            log::info!("shared {shared} characters of clipboard text with {peer}");
        }
    }

    async fn collect_from(&mut self, peer: Uuid) {
        let owner = self.local.owner();
        self.collecting.insert(peer, owner);
        self.send(peer, &WireMessage { kind: WireKind::ClipboardCollect, transfer: 0, part: 0, parts: 0, data: String::new() }).await;
    }

    /// The machine starting to drive this one shared its clipboard.
    async fn accept_share(&mut self, peer: Uuid, text: Option<String>) {
        match self.call(ClipboardRequest::Write { text }).await {
            Some(ClipboardReply::Done { sequence, .. }) => {
                self.shared_with.insert(peer, sequence);
            }
            _ => {
                // Without a reading to compare against, nothing will be sent back. Better that than
                // sending back text the user never copied here.
                self.shared_with.remove(&peer);
                log::warn!("could not take the clipboard shared by {peer}");
            }
        }
    }

    /// The machine that was driving this one wants the clipboard back, if anything was copied.
    async fn answer_collect(&mut self, peer: Uuid) {
        let Some(baseline) = self.shared_with.remove(&peer) else {
            return;
        };

        match self.call(ClipboardRequest::Read { unless_sequence: Some(baseline) }).await {
            Some(ClipboardReply::Done { text: Some(text), .. }) => {
                if self.send_text(peer, WireKind::ClipboardReturn, &text).await {
                    log::info!("returned {} characters of clipboard text to {peer}", text.chars().count());
                }
            }
            Some(ClipboardReply::TooLarge { .. }) => log::info!("text copied here is too large to return to {peer}"),
            _ => {} // nothing copied, or nothing that is text
        }
    }

    /// The machine this one stopped driving sent back text copied there.
    async fn accept_return(&mut self, peer: Uuid, text: String) {
        let Some(owner) = self.collecting.remove(&peer) else {
            return; // never asked for
        };

        // The console may have changed hands since: that text belongs to whoever was here then.
        if owner.is_none() || self.local.owner() != owner {
            log::info!("dropping clipboard text from {peer}: the session it was collected for has ended");
            return;
        }

        if !matches!(self.call(ClipboardRequest::Write { text: Some(text.clone()) }).await, Some(ClipboardReply::Done { .. })) {
            log::warn!("could not put the clipboard text from {peer} on this machine's clipboard");
            return;
        }

        log::info!("took {} characters of clipboard text from {peer}", text.chars().count());

        // Already driving another machine: the text arrived after that one was given the clipboard,
        // so it is given again.
        if let Some(target) = (self.target)().filter(|target| *target != peer) {
            self.share_with(target, Some(text)).await;
        }
    }

    async fn call(&self, request: ClipboardRequest) -> Option<ClipboardReply> {
        let local = Arc::clone(&self.local);
        tokio::task::spawn_blocking(move || local.call(&request)).await.ok().flatten()
    }

    /// Sends text in as many parts as it takes.
    async fn send_text(&mut self, peer: Uuid, kind: WireKind, text: &str) -> bool {
        if text.len() > MAX_TEXT_BYTES {
            return false;
        }

        self.next_transfer = self.next_transfer.wrapping_add(1);
        let transfer = self.next_transfer;
        let chunks: Vec<&[u8]> = text.as_bytes().chunks(CHUNK_BYTES).collect();
        let parts = chunks.len() as u32;

        if chunks.is_empty() {
            return self.send(peer, &WireMessage { kind, transfer, part: 0, parts: 0, data: String::new() }).await;
        }

        for (part, chunk) in chunks.into_iter().enumerate() {
            let message = WireMessage { kind, transfer, part: part as u32, parts, data: BASE64.encode(chunk) };
            if !self.send(peer, &message).await {
                return false;
            }
        }

        true
    }

    async fn send(&self, peer: Uuid, message: &WireMessage) -> bool {
        let Ok(payload) = serde_json::to_vec(message) else {
            return false;
        };

        let sent = self.transport.send(peer, payload).await;
        if !sent {
            log::info!("could not send {:?} to {peer}", message.kind);
        }

        sent
    }
}

/// Stitches multi-part transfers back together, per machine and kind.
#[derive(Default)]
struct Assembler {
    partial: HashMap<(Uuid, WireKind), Partial>,
}

struct Partial {
    transfer: u32,
    parts: u32,
    bytes: Vec<u8>,
    next: u32,
}

impl Assembler {
    fn add(&mut self, peer: Uuid, message: WireMessage) -> Option<Received> {
        match message.kind {
            WireKind::Other => return None,
            WireKind::ClipboardCollect => return Some(Received::Collect),
            WireKind::ClipboardShare if message.parts == 0 => {
                self.partial.remove(&(peer, message.kind));
                return Some(Received::Share(None));
            }
            WireKind::ClipboardShare | WireKind::ClipboardReturn => {}
        }

        if message.parts == 0 || message.parts > MAX_PARTS || message.part >= message.parts {
            return None;
        }

        let key = (peer, message.kind);

        if message.part == 0 {
            // A new transfer replaces any unfinished one: parts arrive in order, so an unfinished
            // transfer was abandoned.
            self.partial.insert(key, Partial { transfer: message.transfer, parts: message.parts, bytes: Vec::new(), next: 0 });
        }

        let partial = self.partial.get_mut(&key)?;
        if partial.transfer != message.transfer || partial.parts != message.parts || partial.next != message.part {
            self.partial.remove(&key);
            return None;
        }

        let Ok(bytes) = BASE64.decode(message.data.as_bytes()) else {
            self.partial.remove(&key);
            return None;
        };

        partial.bytes.extend_from_slice(&bytes);
        partial.next += 1;

        if partial.bytes.len() > MAX_TEXT_BYTES {
            self.partial.remove(&key);
            return None;
        }

        if partial.next < partial.parts {
            return None;
        }

        let partial = self.partial.remove(&key)?;
        let text = String::from_utf8_lossy(&partial.bytes).into_owned();

        Some(match message.kind {
            WireKind::ClipboardShare => Received::Share(Some(text)),
            _ => Received::Return(text),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use super::*;

    /// A clipboard in memory, counting sequence numbers the way Windows does.
    struct FakeClipboard {
        state: Mutex<(Option<String>, u32)>,
        owner: Mutex<Option<usize>>,
    }

    impl FakeClipboard {
        fn new(text: Option<&str>) -> Arc<Self> {
            Arc::new(Self { state: Mutex::new((text.map(str::to_owned), 1)), owner: Mutex::new(Some(1)) })
        }

        /// What a person copying does.
        fn copy(&self, text: &str) {
            let mut state = self.state.lock().unwrap();
            *state = (Some(text.to_owned()), state.1 + 1);
        }

        fn text(&self) -> Option<String> {
            self.state.lock().unwrap().0.clone()
        }
    }

    impl LocalClipboard for FakeClipboard {
        fn call(&self, request: &ClipboardRequest) -> Option<ClipboardReply> {
            let mut state = self.state.lock().unwrap();
            Some(match request {
                ClipboardRequest::Read { unless_sequence } if *unless_sequence == Some(state.1) => {
                    ClipboardReply::Done { sequence: state.1, text: None }
                }
                ClipboardRequest::Read { .. } => ClipboardReply::Done { sequence: state.1, text: state.0.clone() },
                ClipboardRequest::Write { text: Some(text) } => {
                    *state = (Some(text.clone()), state.1 + 1);
                    ClipboardReply::Done { sequence: state.1, text: None }
                }
                ClipboardRequest::Write { text: None } => ClipboardReply::Done { sequence: state.1, text: None },
            })
        }

        fn owner(&self) -> Option<usize> {
            *self.owner.lock().unwrap()
        }
    }

    /// Delivers straight to the other machines' [`ClipboardSync`], recording what passed.
    #[derive(Default)]
    struct Network {
        machines: Mutex<HashMap<Uuid, Weak<ClipboardSync>>>,
        sent: Mutex<Vec<(Uuid, Uuid, WireKind)>>,
    }

    struct Link {
        from: Uuid,
        network: Arc<Network>,
    }

    impl ClipboardTransport for Link {
        fn send(&self, peer: Uuid, payload: Vec<u8>) -> BoxFuture<bool> {
            let (from, network) = (self.from, Arc::clone(&self.network));
            Box::pin(async move {
                let message: WireMessage = serde_json::from_slice(&payload).unwrap();
                network.sent.lock().unwrap().push((from, peer, message.kind));

                let Some(machine) = network.machines.lock().unwrap().get(&peer).and_then(Weak::upgrade) else {
                    return false;
                };

                machine.receive(from, &payload);
                true
            })
        }
    }

    struct Machine {
        id: Uuid,
        clipboard: Arc<FakeClipboard>,
        sync: Arc<ClipboardSync>,
        target: Arc<Mutex<Option<Uuid>>>,
    }

    impl Machine {
        fn new(network: &Arc<Network>, text: Option<&str>) -> Self {
            let id = Uuid::new_v4();
            let clipboard = FakeClipboard::new(text);
            let target = Arc::new(Mutex::new(None));
            let reading = Arc::clone(&target);

            let sync = ClipboardSync::start(
                clipboard.clone(),
                Arc::new(Link { from: id, network: Arc::clone(network) }),
                || true,
                move || *reading.lock().unwrap(),
            );

            network.machines.lock().unwrap().insert(id, Arc::downgrade(&sync));
            Self { id, clipboard, sync, target }
        }

        fn drive(&self, next: Option<&Machine>) {
            let next = next.map(|machine| machine.id);
            let previous = std::mem::replace(&mut *self.target.lock().unwrap(), next);
            self.sync.engagement_changed(previous, next);
        }
    }

    /// Lets every queued job, and every job those cause, run to completion.
    async fn settle() {
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn text_copied_here_can_be_pasted_on_the_machine_being_driven() {
        let network = Arc::new(Network::default());
        let (host, remote) = (Machine::new(&network, Some("from the host")), Machine::new(&network, Some("remote's own")));

        host.drive(Some(&remote));
        settle().await;

        assert_eq!(Some("from the host".into()), remote.clipboard.text());
    }

    #[tokio::test]
    async fn text_copied_while_driving_comes_back_on_return() {
        let network = Arc::new(Network::default());
        let (host, remote) = (Machine::new(&network, Some("from the host")), Machine::new(&network, None));

        host.drive(Some(&remote));
        settle().await;
        remote.clipboard.copy("copied on the remote");
        host.drive(None);
        settle().await;

        assert_eq!(Some("copied on the remote".into()), host.clipboard.text());
    }

    #[tokio::test]
    async fn returning_without_copying_anything_leaves_this_clipboard_alone() {
        let network = Arc::new(Network::default());
        let (host, remote) = (Machine::new(&network, Some("from the host")), Machine::new(&network, None));

        host.drive(Some(&remote));
        settle().await;

        // Copied on the host meanwhile, by something other than the person driving.
        host.clipboard.copy("newer on the host");
        host.drive(None);
        settle().await;

        assert_eq!(Some("newer on the host".into()), host.clipboard.text());
        assert!(!network.sent.lock().unwrap().iter().any(|(_, _, kind)| *kind == WireKind::ClipboardReturn));
    }

    #[tokio::test]
    async fn switching_straight_between_machines_carries_text_copied_on_the_first_to_the_second() {
        let network = Arc::new(Network::default());
        let host = Machine::new(&network, Some("from the host"));
        let (first, second) = (Machine::new(&network, None), Machine::new(&network, None));

        host.drive(Some(&first));
        settle().await;
        first.clipboard.copy("copied on the first");
        host.drive(Some(&second));
        settle().await;

        assert_eq!(Some("copied on the first".into()), host.clipboard.text());
        assert_eq!(Some("copied on the first".into()), second.clipboard.text());
    }

    #[tokio::test]
    async fn with_no_text_here_the_machine_being_driven_keeps_its_own() {
        let network = Arc::new(Network::default());
        let (host, remote) = (Machine::new(&network, None), Machine::new(&network, Some("remote's own")));

        host.drive(Some(&remote));
        settle().await;
        assert_eq!(Some("remote's own".into()), remote.clipboard.text());

        // And with nothing copied there, nothing comes back either.
        host.drive(None);
        settle().await;
        assert_eq!(None, host.clipboard.text());
    }

    fn worker(clipboard: &Arc<FakeClipboard>) -> Worker {
        Worker {
            local: clipboard.clone(),
            transport: Arc::new(Link { from: Uuid::new_v4(), network: Arc::new(Network::default()) }),
            enabled: Box::new(|| true),
            target: Box::new(|| None),
            shared_with: HashMap::new(),
            collecting: HashMap::new(),
            next_transfer: 0,
        }
    }

    #[tokio::test]
    async fn text_collected_for_a_session_that_has_ended_is_dropped() {
        let clipboard = FakeClipboard::new(Some("the new user's"));
        let mut worker = worker(&clipboard);
        let peer = Uuid::new_v4();

        worker.collect_from(peer).await;

        // The console changes hands before the answer arrives, so a new agent answers for the
        // clipboard.
        *clipboard.owner.lock().unwrap() = Some(2);
        worker.accept_return(peer, "the previous user's".into()).await;

        assert_eq!(Some("the new user's".into()), clipboard.text());
    }

    #[tokio::test]
    async fn text_nobody_asked_for_is_ignored() {
        let clipboard = FakeClipboard::new(Some("mine"));
        let mut worker = worker(&clipboard);

        worker.accept_return(Uuid::new_v4(), "unsolicited".into()).await;

        assert_eq!(Some("mine".into()), clipboard.text());
    }

    #[tokio::test]
    async fn a_collect_from_a_machine_that_never_shared_is_not_answered() {
        let network = Arc::new(Network::default());
        let (host, remote) = (Machine::new(&network, None), Machine::new(&network, Some("private")));

        // The remote never shared with the host, so it has nothing to compare against.
        remote.sync.jobs.send(Job::Ended(host.id)).unwrap();
        settle().await;

        assert_eq!(None, host.clipboard.text());
        assert!(!network.sent.lock().unwrap().iter().any(|(_, _, kind)| *kind == WireKind::ClipboardReturn));
    }

    #[test]
    fn large_text_is_split_and_reassembled() {
        let peer = Uuid::new_v4();
        let text: String = "0123456789abcdef✓".repeat(10_000);
        let chunks: Vec<&[u8]> = text.as_bytes().chunks(CHUNK_BYTES).collect();
        assert!(chunks.len() > 2);

        let mut assembler = Assembler::default();
        let mut complete = None;

        for (part, chunk) in chunks.iter().enumerate() {
            let message = WireMessage {
                kind: WireKind::ClipboardReturn,
                transfer: 9,
                part: part as u32,
                parts: chunks.len() as u32,
                data: BASE64.encode(chunk),
            };

            // Every part fits in a frame.
            assert!(serde_json::to_vec(&message).unwrap().len() < vkms_net::codec::MAX_PAYLOAD_SIZE);
            complete = assembler.add(peer, message);
        }

        assert_eq!(Some(Received::Return(text)), complete);
    }

    #[test]
    fn text_right_at_the_limit_is_reassembled_and_a_byte_more_is_not() {
        let peer = Uuid::new_v4();
        let send = |assembler: &mut Assembler, text: &[u8]| {
            let chunks: Vec<&[u8]> = text.chunks(CHUNK_BYTES).collect();
            let parts = chunks.len() as u32;
            let mut complete = None;
            for (part, chunk) in chunks.into_iter().enumerate() {
                complete = assembler.add(
                    peer,
                    WireMessage { kind: WireKind::ClipboardShare, transfer: 1, part: part as u32, parts, data: BASE64.encode(chunk) },
                );
            }
            complete
        };

        let at_limit = vec![b'x'; MAX_TEXT_BYTES];
        let mut assembler = Assembler::default();
        assert!(matches!(send(&mut assembler, &at_limit), Some(Received::Share(Some(text))) if text.len() == MAX_TEXT_BYTES));

        let over = vec![b'x'; MAX_TEXT_BYTES + 1];
        assert_eq!(None, send(&mut assembler, &over));
        assert!(assembler.partial.is_empty());
    }

    #[test]
    fn a_part_out_of_order_abandons_the_transfer() {
        let peer = Uuid::new_v4();
        let mut assembler = Assembler::default();
        let part = |part, transfer| WireMessage {
            kind: WireKind::ClipboardShare,
            transfer,
            part,
            parts: 3,
            data: BASE64.encode(b"abc"),
        };

        assert_eq!(None, assembler.add(peer, part(0, 1)));
        assert_eq!(None, assembler.add(peer, part(2, 1)));
        assert_eq!(None, assembler.add(peer, part(1, 1)), "the transfer was abandoned");
        assert!(assembler.partial.is_empty());
    }

    #[test]
    fn control_messages_about_other_things_are_ignored() {
        let mut assembler = Assembler::default();
        let message: WireMessage = serde_json::from_str(r#"{"Type":"SomethingElse"}"#).unwrap();
        assert_eq!(None, assembler.add(Uuid::new_v4(), message));
    }

    #[test]
    fn the_wire_format_is_pascal_case() {
        let message = WireMessage { kind: WireKind::ClipboardShare, transfer: 1, part: 0, parts: 1, data: "aGk=".into() };
        assert_eq!(
            r#"{"Type":"ClipboardShare","Transfer":1,"Part":0,"Parts":1,"Data":"aGk="}"#,
            serde_json::to_string(&message).unwrap()
        );
    }
}
