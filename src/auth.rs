//! Mutual challenge-response session authentication (spec §2.2-3, extended: deviation #21).
//!
//! The server sends a nonce; the client answers with its own nonce and an HMAC over both;
//! the server's successful `HELLO_ACK` carries a proof over both nonces and the ACK itself.
//! Each direction uses its own domain label, so one side's answer is never valid for the other.

use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const CLIENT_DOMAIN: &[u8] = b"TSFT-v2 client auth\0";
const SERVER_DOMAIN: &[u8] = b"TSFT-v2 server proof\0";

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("OS random number generator failed");
    b
}

fn mac(psk: &[u8], domain: &[u8], server_nonce: &[u8; 32], client_nonce: &[u8; 32], extra: &[u8]) -> HmacSha256 {
    let mut m = HmacSha256::new_from_slice(psk).expect("HMAC accepts any key length");
    m.update(domain);
    m.update(server_nonce);
    m.update(client_nonce);
    m.update(extra);
    m
}

/// The client's answer: `HMAC-SHA256(PSK, client domain || server nonce || client nonce)`.
pub fn respond(psk: &[u8], server_nonce: &[u8; 32], client_nonce: &[u8; 32]) -> [u8; 32] {
    mac(psk, CLIENT_DOMAIN, server_nonce, client_nonce, &[]).finalize().into_bytes().into()
}

/// Constant-time verification of a client's answer.
pub fn verify(psk: &[u8], server_nonce: &[u8; 32], client_nonce: &[u8; 32], response: &[u8; 32]) -> bool {
    mac(psk, CLIENT_DOMAIN, server_nonce, client_nonce, &[]).verify_slice(response).is_ok()
}

/// The server's proof: `HMAC-SHA256(PSK, server domain || server nonce || client nonce || ack)`,
/// where `ack` is [`crate::proto::HelloAck::signed_bytes`] (binds the session ID and parameters).
pub fn server_proof(psk: &[u8], server_nonce: &[u8; 32], client_nonce: &[u8; 32], ack: &[u8]) -> [u8; 32] {
    mac(psk, SERVER_DOMAIN, server_nonce, client_nonce, ack).finalize().into_bytes().into()
}

/// Constant-time verification of the server's proof.
pub fn verify_server(
    psk: &[u8],
    server_nonce: &[u8; 32],
    client_nonce: &[u8; 32],
    ack: &[u8],
    proof: &[u8; 32],
) -> bool {
    mac(psk, SERVER_DOMAIN, server_nonce, client_nonce, ack).verify_slice(proof).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_verifies_only_with_same_key() {
        let (ns, nc) = (random_bytes::<32>(), random_bytes::<32>());
        let r = respond(b"0123456789abcdef", &ns, &nc);
        assert!(verify(b"0123456789abcdef", &ns, &nc, &r));
        assert!(!verify(b"0123456789abcdeX", &ns, &nc, &r));
        let other = random_bytes::<32>();
        assert!(!verify(b"0123456789abcdef", &other, &nc, &r));
        assert!(!verify(b"0123456789abcdef", &ns, &other, &r));
    }

    #[test]
    fn server_proof_is_bound_to_both_nonces_and_the_ack() {
        let psk = b"0123456789abcdef";
        let (ns, nc) = (random_bytes::<32>(), random_bytes::<32>());
        let p = server_proof(psk, &ns, &nc, b"ack");
        assert!(verify_server(psk, &ns, &nc, b"ack", &p));
        assert!(!verify_server(b"0123456789abcdeX", &ns, &nc, b"ack", &p));
        assert!(!verify_server(psk, &nc, &ns, b"ack", &p));
        assert!(!verify_server(psk, &ns, &nc, b"acK", &p));
        // A client answer is never a valid server proof (and vice versa).
        let r = respond(psk, &ns, &nc);
        assert!(!verify_server(psk, &ns, &nc, &[], &r));
        assert!(!verify(psk, &ns, &nc, &server_proof(psk, &ns, &nc, &[])));
    }
}
