//! The clipboard, for `copy-backup`: the key goes from the keychain to the password manager
//! without another program asking the keychain for it, and without the person copying it by hand.
//!
//! - Marked `org.nspasteboard.ConcealedType` and `TransientType` (nspasteboard.org), which
//!   clipboard history tools leave out, before the text is put there.
//! - Kept on this Mac: Universal Clipboard doesn't hand it to the person's other devices.
//! - Taken back afterwards, unless something else has been copied since: that is somebody's, and
//!   stays.
//!
//! Tests use a clipboard of their own, by name, never the one the person copies with; they make
//! it go again.

use std::ffi::{c_char, c_void, CString};

type Id = *mut c_void;
type Sel = *mut c_void;

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSPasteboardTypeString: Id;
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

/// `[object selector:arguments…]`. `objc_msgSend` has to be called as the method is declared.
macro_rules! send {
    ($object:expr, $selector:literal $(, $arg:expr => $t:ty)* ; $ret:ty) => {{
        let f = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Sel $(, $t)*) -> $ret>(objc_msgSend);
        f($object, sel_registerName(concat!($selector, "\0").as_ptr().cast()) $(, $arg)*)
    }};
}

const CONCEALED: &str = "org.nspasteboard.ConcealedType";
const TRANSIENT: &str = "org.nspasteboard.TransientType";
/// `NSPasteboardContentsCurrentHostOnly`.
const THIS_MAC_ONLY: usize = 1;

/// What was put on a clipboard; [`Put::take_back`] takes it away again.
pub struct Put {
    name: Option<String>,
    /// The clipboard's count of changes right after: another program that copies something
    /// changes it.
    count: isize,
}

/// The name of the clipboard a test keychain's key goes to.
pub fn test_name(keychain: &std::path::Path) -> String {
    format!("dbcubby-update-test {}", keychain.display())
}

/// Puts `text` on the clipboard: the general one, or one of that name.
pub fn put(name: Option<&str>, text: &[u8]) -> Result<Put, String> {
    // SAFETY: the methods are called as AppKit declares them; what they hand back is the pool's,
    // and not used after it.
    pool(|| unsafe {
        let board = board(name);
        if board.is_null() {
            return Err("打不开剪贴板".to_owned());
        }
        let count = send!(board, "prepareForNewContentsWithOptions:", THIS_MAC_ONLY => usize; isize);
        let nothing = send!(objc_getClass(c"NSData".as_ptr()), "data"; Id);
        let data = send!(objc_getClass(c"NSData".as_ptr()), "dataWithBytes:length:", text.as_ptr().cast::<c_void>() => *const c_void, text.len() => usize; Id);
        let mut all = true;
        for (what, kind) in [(nothing, string(CONCEALED)), (nothing, string(TRANSIENT)), (data, NSPasteboardTypeString)] {
            all &= !what.is_null() && !kind.is_null() && send!(board, "setData:forType:", what => Id, kind => Id; u8) != 0;
        }
        if !all {
            send!(board, "clearContents"; isize);
            return Err("没能放进剪贴板".to_owned());
        }
        Ok(Put { name: name.map(str::to_owned), count })
    })
}

impl Put {
    /// Empties the clipboard if what is on it is still what was put there. Whether it was.
    pub fn take_back(&self) -> bool {
        // SAFETY: as in `put`.
        pool(|| unsafe {
            let board = board(self.name.as_deref());
            let ours = !board.is_null() && send!(board, "changeCount"; isize) == self.count;
            if ours {
                send!(board, "clearContents"; isize);
            }
            ours
        })
    }
}

/// What is on a clipboard of that name: the text, and whether it is marked concealed.
#[cfg(test)]
pub fn read(name: &str) -> (Option<Vec<u8>>, bool) {
    // SAFETY: as in `put`; the bytes are copied before the pool goes.
    pool(|| unsafe {
        let board = board(Some(name));
        let data = |kind: Id| {
            let d = send!(board, "dataForType:", kind => Id; Id);
            (!d.is_null()).then(|| {
                let (at, length) = (send!(d, "bytes"; *const u8), send!(d, "length"; usize));
                if length == 0 { Vec::new() } else { std::slice::from_raw_parts(at, length).to_vec() }
            })
        };
        (data(NSPasteboardTypeString), data(string(CONCEALED)).is_some())
    })
}

/// A clipboard of that name is gone. Not done by the tool: a test looks at it afterwards.
#[cfg(test)]
pub fn release(name: &str) {
    // SAFETY: as in `put`.
    pool(|| unsafe { send!(board(Some(name)), "releaseGlobally"; ()) })
}

/// SAFETY: in a [`pool`]; what comes back belongs to it.
unsafe fn board(name: Option<&str>) -> Id {
    let class = objc_getClass(c"NSPasteboard".as_ptr());
    match name {
        None => send!(class, "generalPasteboard"; Id),
        Some(n) => send!(class, "pasteboardWithName:", string(n) => Id; Id),
    }
}

/// SAFETY: in a [`pool`]; what comes back belongs to it. Not for the key: an NSString can't be
/// wiped.
unsafe fn string(text: &str) -> Id {
    let Ok(c) = CString::new(text) else { return std::ptr::null_mut() };
    send!(objc_getClass(c"NSString".as_ptr()), "stringWithUTF8String:", c.as_ptr() => *const c_char; Id)
}

/// What AppKit makes to hand back goes when `f` is done.
fn pool<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: pushed and popped on this thread, in this order.
    unsafe {
        let p = objc_autoreleasePoolPush();
        let r = f();
        objc_autoreleasePoolPop(p);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_marked_and_taken_back() {
        let name = format!("dbcubby-update-test clipboard {}", std::process::id());
        let text = "a long line of text: é 中".as_bytes();
        let p = put(Some(&name), text).unwrap();
        assert_eq!(read(&name), (Some(text.to_vec()), true));
        assert!(p.take_back());
        assert_eq!(read(&name).0.unwrap_or_default(), b"");

        // Something else copied in between is somebody's, and stays.
        let first = put(Some(&name), b"first").unwrap();
        let other = put(Some(&name), b"other").unwrap();
        assert!(!first.take_back());
        assert_eq!(read(&name).0.unwrap(), b"other");
        assert!(other.take_back());
        assert_eq!(read(&name).0.unwrap_or_default(), b"");
        release(&name);
    }
}
