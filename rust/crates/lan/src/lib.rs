//! LAN protocol shared by the daemon and the iOS Network.framework adapter.
use sha2::{Digest, Sha256};

pub fn fingerprint(der: &[u8]) -> String {
    format!("{:x}", Sha256::digest(der))
}

pub fn matches_peer(der: &[u8], pin: &str) -> bool {
    !der.is_empty() && fingerprint(der).eq_ignore_ascii_case(pin)
}

// The original iPhone service name stores only the first 128 bits.
// Never allow a truncated pin on a daemon link.
#[cfg(any(target_os = "ios", test))]
fn matches_phone(der: &[u8], name: &str) -> bool {
    let Some((label, pin)) = name.split_once('-') else {
        return false;
    };
    !der.is_empty()
        && (1..=24).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && pin == &fingerprint(der)[..32]
}

pub fn open_request(token: &str) -> Option<String> {
    (!token.is_empty() && token.len() <= 154 && token.bytes().all(|b| b.is_ascii_graphic()))
        .then(|| format!("OPEN {token}\n"))
}

pub const ACCEPTED: &[u8; 3] = b"OK\n";

pub fn accepted(reply: &[u8]) -> bool {
    reply == ACCEPTED
}

// The Swift caller borrows each buffer synchronously for the duration of the call.
#[cfg(any(target_os = "ios", test))]
#[allow(unsafe_code)] // C ABI for Network.framework. No unsafe code in protocol handling.
mod ios {
    use super::*;
    use std::ffi::{CStr, c_char};

    #[unsafe(no_mangle)]
    unsafe extern "C" fn paseo_lan_verify(der: *const u8, len: usize, name: *const c_char) -> bool {
        if der.is_null() || name.is_null() {
            return false;
        }
        // SAFETY: Swift supplies a DER buffer and a NUL-terminated service name.
        let (cert, name) = unsafe { (std::slice::from_raw_parts(der, len), CStr::from_ptr(name)) };
        name.to_str().is_ok_and(|name| matches_phone(cert, name))
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn paseo_lan_open(
        token: *const u8,
        len: usize,
        out: *mut u8,
        capacity: usize,
    ) -> usize {
        if token.is_null() || out.is_null() {
            return 0;
        }
        // SAFETY: the caller supplies len readable bytes and capacity writable bytes.
        let bytes = unsafe { std::slice::from_raw_parts(token, len) };
        let Some(frame) = std::str::from_utf8(bytes).ok().and_then(open_request) else {
            return 0;
        };
        if frame.len() > capacity {
            return 0;
        }
        unsafe { std::ptr::copy_nonoverlapping(frame.as_ptr(), out, frame.len()) };
        frame.len()
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn paseo_lan_accepted(reply: *const u8, len: usize) -> bool {
        // SAFETY: Swift supplies len readable bytes.
        !reply.is_null() && accepted(unsafe { std::slice::from_raw_parts(reply, len) })
    }

    #[test]
    fn phone_and_peer_protocol() {
        let der = b"certificate";
        let pin = fingerprint(der);
        assert!(matches_peer(der, &pin));
        assert!(!matches_peer(der, &pin[..32]));
        let name = std::ffi::CString::new(format!("peer-{}", &pin[..32])).unwrap();
        let mut out = [0; 160];
        unsafe {
            assert!(paseo_lan_verify(der.as_ptr(), der.len(), name.as_ptr()));
            assert!(!paseo_lan_verify(der.as_ptr(), 3, name.as_ptr()));
            for (token, capacity) in [("abc\n", 160), ("abc", 2), ("", 160)] {
                assert_eq!(
                    paseo_lan_open(token.as_ptr(), token.len(), out.as_mut_ptr(), capacity),
                    0
                );
            }
            let n = paseo_lan_open(b"abc".as_ptr(), 3, out.as_mut_ptr(), out.len());
            assert_eq!(&out[..n], b"OPEN abc\n");
            assert!(paseo_lan_accepted(ACCEPTED.as_ptr(), 3));
            assert!(!paseo_lan_accepted(ACCEPTED.as_ptr(), 2));
        }
    }
}
