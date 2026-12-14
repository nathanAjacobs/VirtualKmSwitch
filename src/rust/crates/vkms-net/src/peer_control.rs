//! Requests one paired machine makes of another, outside the input stream.
//!
//! They travel as JSON in a [`FrameType::Control`](crate::codec::FrameType::Control) frame. Only a
//! paired machine can hold a link at all, so arriving is already proof of who sent it. A request
//! this build does not know decodes as [`PeerControl::Unknown`] and is ignored, so a newer machine
//! asking for something new does not break the link.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "Type")]
pub enum PeerControl {
    /// Lock the receiving machine, as Win+L would there.
    LockWorkstation,

    /// Anything this build does not recognise.
    #[serde(other)]
    Unknown,
}

impl PeerControl {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a control message always serialises")
    }

    /// `None` for bytes that are not a control message at all.
    pub fn decode(payload: &[u8]) -> Option<Self> {
        serde_json::from_slice(payload).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wire_shape_is_stable() {
        assert_eq!(br#"{"Type":"LockWorkstation"}"#.as_slice(), PeerControl::LockWorkstation.encode());
        assert_eq!(Some(PeerControl::LockWorkstation), PeerControl::decode(br#"{"Type":"LockWorkstation"}"#));
    }

    #[test]
    fn a_request_from_a_newer_build_is_unknown_rather_than_an_error() {
        assert_eq!(Some(PeerControl::Unknown), PeerControl::decode(br#"{"Type":"Reboot"}"#));
    }

    #[test]
    fn garbage_is_not_a_request() {
        assert_eq!(None, PeerControl::decode(b"not json"));
        assert_eq!(None, PeerControl::decode(br#"{"NoType":1}"#));
    }
}
