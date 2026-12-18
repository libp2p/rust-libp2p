// Copyright 2022 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use std::net::SocketAddr;

pub(crate) use libp2p_webrtc_utils::sdp::random_ufrag;
use libp2p_webrtc_utils::{Fingerprint, sdp::render_description};
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

/// Creates the SDP answer used by the client.
pub(crate) fn answer(
    addr: SocketAddr,
    server_fingerprint: Fingerprint,
    client_ufrag: &str,
) -> RTCSessionDescription {
    RTCSessionDescription::answer(libp2p_webrtc_utils::sdp::answer(
        addr,
        server_fingerprint,
        client_ufrag,
    ))
    .unwrap()
}

/// The prefix of a server ufrag that selects webrtc-direct v2 (no SDP munging).
pub(crate) const V2_PREFIX: &str = "libp2p+webrtc+v2/";

/// RFC 8839, section 5.4: `ice-char = ALPHA / DIGIT / "+" / "/"`.
fn is_ice_chars(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

/// An ICE ufrag: 4 to 256 `ice-char`s.
pub(crate) fn is_ice_ufrag(value: &str) -> bool {
    (4..=256).contains(&value.len()) && is_ice_chars(value)
}

/// An ICE password: 22 to 256 `ice-char`s.
pub(crate) fn is_ice_pwd(value: &str) -> bool {
    (22..=256).contains(&value.len()) && is_ice_chars(value)
}

/// Creates the SDP offer used by the server: the client's ufrag and password as they
/// arrived (equal for v1; for v2 the password comes from our ufrag).
///
/// Certificate verification is disabled which is why we hardcode a dummy fingerprint here.
pub(crate) fn offer(
    addr: SocketAddr,
    client_ufrag: &str,
    client_pwd: &str,
) -> RTCSessionDescription {
    let offer = render_description(
        CLIENT_SESSION_DESCRIPTION,
        addr,
        Fingerprint::FF,
        client_ufrag,
    );
    // `render_description` sets the password to the ufrag (v1); put the real one in.
    let rendered_pwd = format!("a=ice-pwd:{client_ufrag}");
    let offer: String = offer
        .split_inclusive('\n')
        .map(|line| {
            if line.trim_end() == rendered_pwd {
                line.replacen(&rendered_pwd, &format!("a=ice-pwd:{client_pwd}"), 1)
            } else {
                line.to_owned()
            }
        })
        .collect();
    // If the template ever stops rendering that line, fail loudly instead of offering the
    // wrong password.
    assert!(
        client_pwd == client_ufrag || offer.contains(&format!("a=ice-pwd:{client_pwd}")),
        "the SDP template no longer renders `a=ice-pwd:<ufrag>`"
    );

    tracing::trace!(offer=%offer, "Created SDP offer");

    RTCSessionDescription::offer(offer).unwrap()
}

// An SDP message that constitutes the offer.
//
// Main RFC: <https://datatracker.ietf.org/doc/html/rfc8866>
// `sctp-port` and `max-message-size` attrs RFC: <https://datatracker.ietf.org/doc/html/rfc8841>
// `group` and `mid` attrs RFC: <https://datatracker.ietf.org/doc/html/rfc9143>
// `ice-ufrag`, `ice-pwd` and `ice-options` attrs RFC: <https://datatracker.ietf.org/doc/html/rfc8839>
// `setup` attr RFC: <https://datatracker.ietf.org/doc/html/rfc8122>
//
// Short description:
//
// v=<protocol-version> -> always 0
// o=<username> <sess-id> <sess-version> <nettype> <addrtype> <unicast-address>
//
//     <username> identifies the creator of the SDP document. We are allowed to use dummy values
//     (`-` and `0.0.0.0` as <addrtype>) to remain anonymous, which we do. Note that "IN" means
//     "Internet".
//
// s=<session name>
//
//     We are allowed to pass a dummy `-`.
//
// c=<nettype> <addrtype> <connection-address>
//
//     Indicates the IP address of the remote.
//     Note that "IN" means "Internet".
//
// t=<start-time> <stop-time>
//
//     Start and end of the validity of the session. `0 0` means that the session never expires.
//
// m=<media> <port> <proto> <fmt> ...
//
//     A `m=` line describes a request to establish a certain protocol. The protocol in this line
//     (i.e. `TCP/DTLS/SCTP` or `UDP/DTLS/SCTP`) must always be the same as the one in the offer.
//     We know that this is true because we tweak the offer to match the protocol. The `<fmt>`
//     component must always be `webrtc-datachannel` for WebRTC.
//     RFCs: 8839, 8866, 8841
//
// a=mid:<MID>
//
//     Media ID - uniquely identifies this media stream (RFC9143).
//
// a=ice-options:ice2
//
//     Indicates that we are complying with RFC8839 (as opposed to the legacy RFC5245).
//
// a=ice-ufrag:<ICE user>
// a=ice-pwd:<ICE password>
//
//     ICE username and password, which are used for establishing and
//     maintaining the ICE connection. (RFC8839)
//     MUST match ones used by the answerer (server).
//
// a=fingerprint:sha-256 <fingerprint>
//
//     Fingerprint of the certificate that the remote will use during the TLS
//     handshake. (RFC8122)
//
// a=setup:actpass
//
//     The endpoint that is the offerer MUST use the setup attribute value of setup:actpass and be
//     prepared to receive a client_hello before it receives the answer.
//
// a=sctp-port:<value>
//
//     The SCTP port (RFC8841)
//     Note it's different from the "m=" line port value, which indicates the port of the
//     underlying transport-layer protocol (UDP or TCP).
//
// a=max-message-size:<value>
//
//     The maximum SCTP user message size (in bytes). (RFC8841)
const CLIENT_SESSION_DESCRIPTION: &str = "v=0
o=- 0 0 IN {ip_version} {target_ip}
s=-
c=IN {ip_version} {target_ip}
t=0 0

m=application {target_port} UDP/DTLS/SCTP webrtc-datachannel
a=mid:0
a=ice-options:ice2
a=ice-ufrag:{ufrag}
a=ice-pwd:{pwd}
a=fingerprint:{fingerprint_algorithm} {fingerprint_value}
a=setup:actpass
a=sctp-port:5000
a=max-message-size:16384
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_ufrag_and_pwd_grammar() {
        assert!(is_ice_ufrag("abcd"));
        assert!(is_ice_ufrag("libp2p+webrtc+v2/Xy9+/aaaaaaaaaaaaaaaaaaaa"));
        assert!(!is_ice_ufrag("abc"));
        assert!(!is_ice_ufrag("ab:cd"));
        assert!(!is_ice_ufrag("abcd\r\na=x"));
        assert!(!is_ice_ufrag(&"a".repeat(257)));
        assert!(is_ice_pwd(&"a".repeat(22)));
        assert!(!is_ice_pwd(&"a".repeat(21)));
        assert!(!is_ice_pwd("aaaaaaaaaaaaaaaaaaaaa-"));
    }

    #[test]
    fn the_offer_carries_the_client_password() {
        let addr = "192.0.2.1:9001".parse().unwrap();
        let pwd = "PWDpwdPWDpwdPWDpwd1234";
        let offer = offer(addr, "cUfr", pwd).sdp;
        assert!(offer.contains("a=ice-ufrag:cUfr"), "{offer}");
        assert!(offer.contains(&format!("a=ice-pwd:{pwd}")), "{offer}");
        assert!(!offer.contains("a=ice-pwd:cUfr"), "{offer}");
        // v1: password equals the ufrag.
        let v1 = offer_v1(addr);
        assert!(v1.contains("a=ice-pwd:libp2p+webrtc+v1/abcd"), "{v1}");
    }

    fn offer_v1(addr: SocketAddr) -> String {
        offer(addr, "libp2p+webrtc+v1/abcd", "libp2p+webrtc+v1/abcd").sdp
    }
}
