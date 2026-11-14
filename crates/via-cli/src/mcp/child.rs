//! The standalone child handle of `delegate` (spec `docs/specs/mcp.md`
//! §3.2): `h_` + base64url, unpadded, of HMAC-SHA-256 keyed by the
//! server's authority over `"via-mcp-child\0" + node + "\0" + key`. The
//! same authority, node and key give the same handle, so a repeated
//! `delegate` sends a byte-identical `spawn` and replays its receipt (C1
//! P4). The handle is never stored, logged or returned.

use sha2::{Digest as _, Sha256};

/// The child handle for `key` under `node`, from the authority's text.
pub(super) fn handle(authority: &str, node: &str, key: &str) -> String {
    let mut message = Vec::with_capacity(16 + node.len() + key.len());
    message.extend_from_slice(b"via-mcp-child\0");
    message.extend_from_slice(node.as_bytes());
    message.push(0);
    message.extend_from_slice(key.as_bytes());
    crate::client::encode_handle(&hmac_sha256(authority.as_bytes(), &message))
}

/// SHA-256's block size, in bytes.
const BLOCK: usize = 64;

/// HMAC-SHA-256 (RFC 2104) of `message` under `key`.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        let digest: [u8; 32] = Sha256::digest(key).into();
        block[..digest.len()].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

#[cfg(test)]
mod tests {
    use super::{handle, hmac_sha256};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut text, byte| {
            let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{byte:02x}"));
            text
        })
    }

    /// RFC 4231 test cases 1, 2 and 6 (a key longer than the block).
    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    /// C1 §2's form, the same for the same inputs, different for another
    /// key, node or authority.
    #[test]
    fn child_handles_are_canonical_and_deterministic() {
        let authority = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
        let one = handle(authority, "r_9c2kq7m1zt4a", "k1");
        assert!(one.starts_with("h_") && one.len() == 45, "{one}");
        assert!(
            one[2..]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        );
        assert_eq!(one, handle(authority, "r_9c2kq7m1zt4a", "k1"));
        assert_ne!(one, handle(authority, "r_9c2kq7m1zt4a", "k2"));
        assert_ne!(one, handle(authority, "s_aaaaaaaaaaaa", "k1"));
        assert_ne!(
            one,
            handle(
                "h_OOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOA",
                "r_9c2kq7m1zt4a",
                "k1"
            )
        );
    }
}
