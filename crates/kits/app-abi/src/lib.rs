//! Guest-side plumbing for the wasm app ABI (`wasm-app-server/1`,
//! `wasm-app-ui/1`): the linear-memory input/output buffers and the macros
//! that emit the required `extern "C"` exports.
//!
//! Every guest is a `cdylib` with no imports. The host writes the request
//! JSON at [`in_ptr`], calls an export with the input length, and reads the
//! response JSON at [`out_ptr`] up to the returned length. All exports share
//! the signature `fn(u32) -> u32`; exports that take no meaningful input
//! (`describe`, `snapshot`) still receive the length argument and ignore it.
//!
//! The buffers pre-reserve their full capacity on the first [`in_ptr`] /
//! [`out_ptr`] call, so the addresses the host caches stay valid for the
//! instance's lifetime: later reads and writes never reallocate.
//!
//! # Usage
//!
//! ```ignore
//! use app_abi::server_exports;
//!
//! fn describe(_input: &[u8]) -> Vec<u8> { serde_json::to_vec(&DESC).unwrap() }
//! fn run(input: &[u8]) -> Vec<u8> { /* ... */ Vec::new() }
//! fn snapshot(_input: &[u8]) -> Vec<u8> { Vec::new() }
//! fn restore(_input: &[u8]) -> Vec<u8> { Vec::new() }
//!
//! server_exports!(describe, run, snapshot, restore);
//! ```
//!
//! UI guests use [`ui_exports`] with `describe` and `frame` instead.

/// Capacity of the input buffer in bytes (1 MiB).
pub const IN_CAP: usize = 1 << 20;
/// Capacity of the output buffer in bytes (4 MiB).
pub const OUT_CAP: usize = 4 << 20;

thread_local! {
    static INPUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    static OUTPUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn with_input<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    INPUT.with(|b| f(&mut b.borrow_mut()))
}

fn with_output<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    OUTPUT.with(|b| f(&mut b.borrow_mut()))
}

/// Offset of the input buffer; pass to the host as `in_ptr`.
///
/// Reserves [`IN_CAP`] on first call so the returned address is stable.
pub fn in_ptr() -> u32 {
    with_input(|buf| {
        buf.reserve_exact(IN_CAP);
        buf.as_ptr() as usize as u32
    })
}

/// Offset of the output buffer; pass to the host as `out_ptr`.
///
/// Reserves [`OUT_CAP`] on first call so the returned address is stable.
pub fn out_ptr() -> u32 {
    with_output(|buf| {
        buf.reserve_exact(OUT_CAP);
        buf.as_ptr() as usize as u32
    })
}

/// Copies `len` bytes the host wrote at `in_ptr` into a fresh `Vec`.
///
/// The host wrote straight into the buffer's allocation, bypassing the `Vec`
/// length, so the bytes are read through a raw slice — never through
/// `resize`, which would zero them first. `len` is clamped to [`IN_CAP`];
/// hosts that send more get a truncated (unparseable) input, which the
/// guest's JSON decode rejects.
pub fn read_input(len: u32) -> Vec<u8> {
    let len = (len as usize).min(IN_CAP);
    with_input(|buf| {
        buf.reserve_exact(IN_CAP);
        // SAFETY: the allocation holds IN_CAP bytes after reserve_exact, the
        // host wrote `len <= IN_CAP` bytes at `as_ptr`, and the slice is
        // copied out before the borrow ends.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr(), len) };
        bytes.to_vec()
    })
}

/// Writes `bytes` into the output buffer and returns the length the host
/// should read. Truncates silently above [`OUT_CAP`]; guests must keep
/// responses small (scenes are the largest payload).
pub fn write_output(bytes: &[u8]) -> u32 {
    let n = bytes.len().min(OUT_CAP);
    with_output(|buf| {
        buf.clear();
        buf.extend_from_slice(&bytes[..n]);
    });
    n as u32
}

/// Emits the four server exports (`describe`, `run`, `snapshot`, `restore`)
/// plus `in_ptr`/`out_ptr` from four handler functions `fn(&[u8]) -> Vec<u8>`.
///
/// Each generated export reads the input, calls its handler and writes the
/// handler's bytes to the output buffer.
#[macro_export]
macro_rules! server_exports {
    ($describe:ident, $run:ident, $snapshot:ident, $restore:ident) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn describe(len: u32) -> u32 {
            let input = $crate::read_input(len);
            $crate::write_output(&$describe(&input))
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn run(len: u32) -> u32 {
            let input = $crate::read_input(len);
            $crate::write_output(&$run(&input))
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn snapshot(len: u32) -> u32 {
            let input = $crate::read_input(len);
            $crate::write_output(&$snapshot(&input))
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn restore(len: u32) -> u32 {
            let input = $crate::read_input(len);
            $crate::write_output(&$restore(&input))
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn in_ptr() -> u32 {
            $crate::in_ptr()
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn out_ptr() -> u32 {
            $crate::out_ptr()
        }
    };
}

/// Emits the UI exports (`describe`, `frame`) plus `in_ptr`/`out_ptr` from
/// two handler functions `fn(&[u8]) -> Vec<u8>`.
#[macro_export]
macro_rules! ui_exports {
    ($describe:ident, $frame:ident) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn describe(len: u32) -> u32 {
            let input = $crate::read_input(len);
            $crate::write_output(&$describe(&input))
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn frame(len: u32) -> u32 {
            let input = $crate::read_input(len);
            $crate::write_output(&$frame(&input))
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn in_ptr() -> u32 {
            $crate::in_ptr()
        }
        #[unsafe(no_mangle)]
        pub extern "C" fn out_ptr() -> u32 {
            $crate::out_ptr()
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_are_stable_and_nonzero() {
        assert_ne!(in_ptr(), 0);
        assert_ne!(out_ptr(), 0);
        assert_eq!(in_ptr(), in_ptr());
        assert_eq!(out_ptr(), out_ptr());
    }

    #[test]
    fn caps_match_the_abi() {
        assert_eq!(IN_CAP, 1 << 20);
        assert_eq!(OUT_CAP, 4 << 20);
    }

    #[test]
    fn write_output_returns_len_and_replaces() {
        assert_eq!(write_output(b"hello"), 5);
        // A second write replaces the buffer; it does not append.
        assert_eq!(write_output(b"hi"), 2);
    }

    #[test]
    fn write_output_truncates_above_cap() {
        let big = vec![7u8; OUT_CAP + 10];
        assert_eq!(write_output(&big), OUT_CAP as u32);
    }

    #[test]
    fn read_input_clamps_to_cap() {
        // read_input never sees more than IN_CAP even if the host lies.
        assert!(read_input(u32::MAX).len() <= IN_CAP);
    }
}
