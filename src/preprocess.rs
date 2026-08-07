//! Preprocessing hook: transparent decryption before format detection.
//!
//! Semantics: run the input through the C decrypt SDK once, then let the
//! normal pipeline continue. Non-encrypted input passes through untouched
//! ([`Cow::Borrowed`], zero copy); encrypted input is decrypted in memory
//! (`ctx_decrypt_mem_mt` with `n_threads = 0`: the SDK auto-selects
//! multi-thread when the file is large enough, otherwise falls back to
//! single-thread internally).
//!
//! The C ABI lives in `c/crypto_preprocess.c` (stub shipped; replace the
//! stub bodies with real SDK calls without touching the Rust side).

use std::borrow::Cow;

#[cfg(feature = "c-preprocess")]
use std::cell::RefCell;
#[cfg(feature = "c-preprocess")]
use std::sync::OnceLock;

use crate::error::ConvertError;

/// Run the preprocessing pass over the input.
///
/// With the `c-preprocess` feature off this is a zero-cost identity.
#[cfg(not(feature = "c-preprocess"))]
pub fn preprocess(bytes: &[u8]) -> Result<Cow<'_, [u8]>, ConvertError> {
    Ok(Cow::Borrowed(bytes))
}

/// Run the preprocessing pass over the input: detect, then decrypt in
/// memory when the input carries the SDK's encryption marker.
#[cfg(feature = "c-preprocess")]
pub fn preprocess(bytes: &[u8]) -> Result<Cow<'_, [u8]>, ConvertError> {
    preprocess_with(bytes, crypto::detect, crypto::decrypt)
}

/// Install the decryption key used by the (per-thread) crypto contexts.
///
/// Call once at host initialization (Node/Python bindings). Setting twice
/// is an error; the key is never readable back. Without the `c-preprocess`
/// feature this is a no-op that fails with [`ConvertError::Preprocess`].
#[cfg(feature = "c-preprocess")]
pub fn set_default_key(key: Vec<u8>) -> Result<(), ConvertError> {
    DEFAULT_KEY
        .set(key)
        .map_err(|_| ConvertError::Preprocess { detail: "default key already set".into() })
}

/// See the feature-enabled variant above.
#[cfg(not(feature = "c-preprocess"))]
pub fn set_default_key(_key: Vec<u8>) -> Result<(), ConvertError> {
    Err(ConvertError::Preprocess {
        detail: "the c-preprocess feature is disabled".into(),
    })
}

#[cfg(feature = "c-preprocess")]
static DEFAULT_KEY: OnceLock<Vec<u8>> = OnceLock::new();

/// Testable core: the detect -> decrypt decision with injectable backends.
#[cfg(feature = "c-preprocess")]
fn preprocess_with(
    bytes: &[u8],
    detect: impl Fn(&[u8]) -> Result<bool, ConvertError>,
    decrypt: impl Fn(&[u8]) -> Result<Vec<u8>, ConvertError>,
) -> Result<Cow<'_, [u8]>, ConvertError> {
    if !detect(bytes)? {
        return Ok(Cow::Borrowed(bytes));
    }
    Ok(Cow::Owned(decrypt(bytes)?))
}

/// FFI layer over `c/crypto_preprocess.c`.
#[cfg(feature = "c-preprocess")]
mod crypto {
    use super::*;
    use std::os::raw::{c_int, c_uchar, c_void};

    /// Opaque C SDK context (per-thread; the SDK is not thread-safe).
    #[repr(C)]
    pub struct CryptoCtx {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn anydoc_crypto_ctx_new() -> *mut CryptoCtx;
        fn anydoc_crypto_ctx_set_key(ctx: *mut CryptoCtx, key: *const u8, key_len: usize) -> c_int;
        fn anydoc_crypto_ctx_free(ctx: *mut CryptoCtx);
        fn anydoc_crypto_detect(in_: *const u8, in_len: usize, encrypted: *mut c_int) -> c_int;
        fn anydoc_crypto_decrypt_mem_mt(
            ctx: *mut CryptoCtx,
            in_: *const u8,
            in_len: usize,
            out: *mut *mut c_uchar,
            out_len: *mut usize,
            n_threads: c_int,
        ) -> c_int;
    }

    // Per-thread cached ctx, lazily created with the installed default key.
    thread_local! {
        static CTX: RefCell<Option<*mut CryptoCtx>> = const { RefCell::new(None) };
    }

    pub fn detect(bytes: &[u8]) -> Result<bool, ConvertError> {
        let mut encrypted: c_int = 0;
        let rc = unsafe { anydoc_crypto_detect(bytes.as_ptr(), bytes.len(), &mut encrypted) };
        if rc < 0 {
            return Err(ConvertError::Preprocess { detail: format!("detect rc={rc}") });
        }
        Ok(encrypted != 0)
    }

    pub fn decrypt(bytes: &[u8]) -> Result<Vec<u8>, ConvertError> {
        let key = DEFAULT_KEY
            .get()
            .ok_or_else(|| ConvertError::Preprocess { detail: "no default key installed".into() })?;

        let ctx = CTX.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                let p = unsafe { anydoc_crypto_ctx_new() };
                if p.is_null() {
                    return Err(ConvertError::Preprocess { detail: "ctx_new failed".into() });
                }
                let rc = unsafe { anydoc_crypto_ctx_set_key(p, key.as_ptr(), key.len()) };
                if rc != 0 {
                    unsafe { anydoc_crypto_ctx_free(p) };
                    return Err(ConvertError::Preprocess {
                        detail: format!("ctx_set_key rc={rc}"),
                    });
                }
                *slot = Some(p);
            }
            Ok::<*mut CryptoCtx, ConvertError>(slot.unwrap())
        })?;

        let mut out: *mut c_uchar = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = unsafe {
            anydoc_crypto_decrypt_mem_mt(ctx, bytes.as_ptr(), bytes.len(), &mut out, &mut out_len, 0)
        };
        if rc != 0 || out.is_null() {
            return Err(ConvertError::Preprocess { detail: format!("decrypt rc={rc}") });
        }
        // *out_len is the plaintext length (orig_size); out is malloc'd by C.
        let v = unsafe { std::slice::from_raw_parts(out, out_len) }.to_vec();
        unsafe { libc::free(out as *mut c_void) };
        Ok(v)
    }
}

#[cfg(all(test, feature = "c-preprocess"))]
mod tests {
    use super::*;

    fn ok_detect(_: &[u8]) -> Result<bool, ConvertError> {
        Ok(true)
    }

    #[test]
    fn unencrypted_passes_through_zero_copy() {
        let bytes = b"plain".to_vec();
        let out = preprocess_with(
            &bytes,
            |_| Ok(false),
            |_| panic!("decrypt must not run for unencrypted input"),
        )
        .unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
    }

    #[test]
    fn encrypted_is_decrypted_and_owned() {
        let out = preprocess_with(b"cipher", ok_detect, |_| Ok(b"plain".to_vec())).unwrap();
        assert_eq!(out.as_ref(), b"plain");
        assert!(matches!(out, Cow::Owned(_)));
    }

    #[test]
    fn decrypt_error_propagates() {
        let err = preprocess_with(b"cipher", ok_detect, |_| {
            Err(ConvertError::Preprocess { detail: "boom".into() })
        })
        .unwrap_err();
        assert_eq!(err.code(), "preprocess");
    }
}
