//! The one keychain item that holds the key. Security.framework is called directly, not
//! `/usr/bin/security`: that takes a password as an argument, which every program can read.
//!
//! The item is made without any program allowed to read it, this one included, so macOS asks for
//! the login password every time. `trusted` looks at that list before each use: a program somebody
//! once answered 始终允许 for shows up in it.

use std::ffi::{c_char, c_void, CString};
use std::path::Path;
use std::ptr::{null, null_mut};

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFTypeRef, OSStatus, TCFType};
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::string::{CFString, CFStringRef};
use zeroize::Zeroizing;

type Ref = *mut c_void;

#[repr(C)]
struct Attribute {
    tag: u32,
    length: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AttributeList {
    count: u32,
    attr: *mut Attribute,
}

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SecKeychainOpen(path: *const c_char, keychain: *mut Ref) -> OSStatus;
    fn SecKeychainCreate(path: *const c_char, length: u32, password: *const c_void, prompt: u8, access: Ref, keychain: *mut Ref) -> OSStatus;
    fn SecKeychainUnlock(keychain: Ref, length: u32, password: *const c_void, use_password: u8) -> OSStatus;
    fn SecKeychainSetUserInteractionAllowed(state: u8) -> OSStatus;
    fn SecKeychainFindGenericPassword(keychain: CFTypeRef, service_length: u32, service: *const c_char, account_length: u32, account: *const c_char, length: *mut u32, data: *mut *mut c_void, item: *mut Ref) -> OSStatus;
    fn SecKeychainItemCreateFromContent(class: u32, attributes: *mut AttributeList, length: u32, data: *const c_void, keychain: Ref, access: Ref, item: *mut Ref) -> OSStatus;
    fn SecKeychainItemCopyContent(item: Ref, class: *mut u32, attributes: *mut AttributeList, length: *mut u32, data: *mut *mut c_void) -> OSStatus;
    fn SecKeychainItemModifyContent(item: Ref, attributes: *const AttributeList, length: u32, data: *const c_void) -> OSStatus;
    fn SecKeychainItemFreeContent(attributes: *mut AttributeList, data: *mut c_void) -> OSStatus;
    fn SecAccessCreate(description: CFStringRef, trusted: CFArrayRef, access: *mut Ref) -> OSStatus;
    fn SecKeychainItemCopyAccess(item: Ref, access: *mut Ref) -> OSStatus;
    fn SecAccessCopyACLList(access: Ref, list: *mut CFArrayRef) -> OSStatus;
    fn SecACLCopyContents(acl: Ref, programs: *mut CFArrayRef, description: *mut CFStringRef, prompt: *mut u16) -> OSStatus;
    fn SecACLCopyAuthorizations(acl: Ref) -> CFArrayRef;
    fn SecTrustedApplicationCopyData(program: Ref, data: *mut CFDataRef) -> OSStatus;
    fn SecCopyErrorMessageString(status: OSStatus, reserved: *mut c_void) -> CFStringRef;
}

const GENERIC_PASSWORD: u32 = u32::from_be_bytes(*b"genp");
const SERVICE: u32 = u32::from_be_bytes(*b"svce");
const ACCOUNT: u32 = u32::from_be_bytes(*b"acct");
const COMMENT: u32 = u32::from_be_bytes(*b"icmt");
/// The name 钥匙串访问 lists an item by.
const LABEL: u32 = 7;
const NOT_FOUND: OSStatus = -25300;
const DUPLICATE: OSStatus = -25299;

/// What 钥匙串访问 shows; the owner looks for it by this name.
pub const NAME: &str = "DBCubby 更新签名密钥";
pub const ITEM_SERVICE: &str = "dbcubby-update-signing-key";
const ITEM_ACCOUNT: &str = "github.com/cj-fan-fan/dbcubby";

fn check(status: OSStatus) -> Result<(), String> {
    if status == 0 {
        return Ok(());
    }
    // SAFETY: "Copy": the string is ours.
    let text = unsafe {
        let s = SecCopyErrorMessageString(status, null_mut());
        if s.is_null() { String::new() } else { CFString::wrap_under_create_rule(s).to_string() }
    };
    Err(format!("钥匙串：{text}（{status}）"))
}

/// Something of Security's, released when dropped.
struct Held(Ref);

impl Drop for Held {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: made or copied by a call that hands it over.
            unsafe { CFRelease(self.0.cast_const()) };
        }
    }
}

pub struct Keychain(Held);
pub struct Item(Held);

/// Who may read an item without macOS asking.
#[derive(Debug, PartialEq, Eq)]
pub enum Trusted {
    Nobody,
    Everybody,
    These(Vec<String>),
}

impl Keychain {
    pub fn open(path: &Path) -> Result<Self, String> {
        let c = CString::new(path.to_string_lossy().into_owned()).map_err(|e| e.to_string())?;
        let mut k = null_mut();
        // SAFETY: a NUL-terminated path; the reference is ours.
        check(unsafe { SecKeychainOpen(c.as_ptr(), &mut k) })?;
        Ok(Keychain(Held(k)))
    }

    /// Tests: a keychain file of their own, unlocked. It isn't put into the user's list.
    pub fn test(path: &Path, password: &str) -> Result<Self, String> {
        // From here on nothing in this process can put a dialog on the screen.
        check(unsafe { SecKeychainSetUserInteractionAllowed(0) })?;
        let (len, pw) = (password.len() as u32, password.as_ptr().cast());
        if !path.exists() {
            let c = CString::new(path.to_string_lossy().into_owned()).map_err(|e| e.to_string())?;
            let mut k = null_mut();
            // SAFETY: as above; the password is read during the call only.
            check(unsafe { SecKeychainCreate(c.as_ptr(), len, pw, 0, null_mut(), &mut k) })?;
            return Ok(Keychain(Held(k)));
        }
        let k = Self::open(path)?;
        // SAFETY: as above.
        check(unsafe { SecKeychainUnlock(k.0 .0, len, pw, 1) })?;
        Ok(k)
    }

    /// The item, without its contents: nothing is asked.
    pub fn find(&self) -> Result<Option<Item>, String> {
        let mut item = null_mut();
        // SAFETY: lengths and pointers of two constants; no data is asked for.
        let r = unsafe {
            SecKeychainFindGenericPassword(self.0 .0.cast_const(), ITEM_SERVICE.len() as u32, ITEM_SERVICE.as_ptr().cast(), ITEM_ACCOUNT.len() as u32, ITEM_ACCOUNT.as_ptr().cast(), null_mut(), null_mut(), &mut item)
        };
        if r == NOT_FOUND {
            return Ok(None);
        }
        check(r)?;
        Ok(Some(Item(Held(item))))
    }

    /// Adds the item; refuses when there is one. `this_program`: tests, so that they can read it
    /// again without the dialog; otherwise nobody may.
    pub fn add(&self, secret: &str, public: &str, this_program: bool) -> Result<(), String> {
        let mut attributes: Vec<Attribute> = [(LABEL, NAME), (SERVICE, ITEM_SERVICE), (ACCOUNT, ITEM_ACCOUNT), (COMMENT, public)]
            .iter()
            .map(|(tag, v)| Attribute { tag: *tag, length: v.len() as u32, data: v.as_ptr().cast_mut().cast() })
            .collect();
        let mut list = AttributeList { count: attributes.len() as u32, attr: attributes.as_mut_ptr() };
        let nobody = CFArray::<CFString>::from_CFTypes(&[]);
        let trusted = if this_program { null() } else { nobody.as_concrete_TypeRef() };
        let mut access = null_mut();
        // SAFETY: an empty list means nobody, null means this program (SecAccess.h).
        check(unsafe { SecAccessCreate(CFString::new(NAME).as_concrete_TypeRef(), trusted, &mut access) })?;
        let access = Held(access);
        let mut item = null_mut();
        // SAFETY: the texts live through the call, which copies them.
        let r = unsafe { SecKeychainItemCreateFromContent(GENERIC_PASSWORD, &mut list, secret.len() as u32, secret.as_ptr().cast(), self.0 .0, access.0, &mut item) };
        let _item = Held(item);
        if r == DUPLICATE {
            return Err("钥匙串里已经有一把，没有覆盖".into());
        }
        check(r)
    }
}

impl Item {
    /// The public key, kept beside the secret: read without asking.
    pub fn public(&self) -> Result<String, String> {
        let mut a = Attribute { tag: COMMENT, length: 0, data: null_mut() };
        let mut list = AttributeList { count: 1, attr: &mut a };
        // SAFETY: one attribute to fill in, freed below; no secret is asked for.
        unsafe {
            check(SecKeychainItemCopyContent(self.0 .0, null_mut(), &mut list, null_mut(), null_mut()))?;
            let text = if a.data.is_null() { String::new() } else { String::from_utf8_lossy(std::slice::from_raw_parts(a.data.cast::<u8>(), a.length as usize)).into_owned() };
            SecKeychainItemFreeContent(&mut list, null_mut());
            Ok(text)
        }
    }

    /// Puts it aside to make a new one: it stays, with its secret and who may read it, under a
    /// name [`Keychain::find`] doesn't look for. (Renamed in 钥匙串访问 it would still be found:
    /// what is shown as its name there isn't what it is looked for by.) `now`: date and time, for
    /// more than one on a day.
    pub fn put_aside(&self, now: &str) -> Result<String, String> {
        let name = format!("{NAME}（旧的，{now} 停用）");
        let service = format!("{ITEM_SERVICE}-old-{}", now.replace(' ', "-"));
        let mut attributes: Vec<Attribute> = [(LABEL, &name), (SERVICE, &service)].iter().map(|(tag, v)| Attribute { tag: *tag, length: v.len() as u32, data: v.as_ptr().cast_mut().cast() }).collect();
        let list = AttributeList { count: attributes.len() as u32, attr: attributes.as_mut_ptr() };
        // SAFETY: the texts live through the call, which copies them; no data: the secret stays.
        match unsafe { SecKeychainItemModifyContent(self.0 .0, &list, 0, null()) } {
            DUPLICATE => Err(format!("这一秒里已经停用过一把（{name}），没有再改。再运行一次就好")),
            r => check(r).map(|()| name),
        }
    }

    /// Who may read it without being asked.
    pub fn trusted(&self) -> Result<Trusted, String> {
        let mut found = Vec::new();
        // SAFETY: every reference copied is released by its wrapper; the entries of an array
        // belong to it.
        unsafe {
            let mut access = null_mut();
            check(SecKeychainItemCopyAccess(self.0 .0, &mut access))?;
            let access = Held(access);
            let mut list: CFArrayRef = null();
            check(SecAccessCopyACLList(access.0, &mut list))?;
            let list = CFArray::<CFTypeRef>::wrap_under_create_rule(list);
            for acl in list.iter() {
                let acl = acl.cast_mut();
                let what = CFArray::<CFString>::wrap_under_create_rule(SecACLCopyAuthorizations(acl));
                let reads = what.iter().any(|a| ["ACLAuthorizationDecrypt", "ACLAuthorizationAny"].contains(&a.to_string().as_str()));
                if !reads {
                    continue;
                }
                let (mut programs, mut description, mut prompt): (CFArrayRef, CFStringRef, u16) = (null(), null(), 0);
                check(SecACLCopyContents(acl, &mut programs, &mut description, &mut prompt))?;
                if !description.is_null() {
                    drop(CFString::wrap_under_create_rule(description));
                }
                if programs.is_null() {
                    return Ok(Trusted::Everybody);
                }
                let programs = CFArray::<CFTypeRef>::wrap_under_create_rule(programs);
                for p in programs.iter() {
                    let mut data: CFDataRef = null();
                    check(SecTrustedApplicationCopyData(p.cast_mut(), &mut data))?;
                    let data = CFData::wrap_under_create_rule(data);
                    let path = String::from_utf8_lossy(data.bytes()).trim_end_matches('\0').to_owned();
                    if !found.contains(&path) {
                        found.push(path);
                    }
                }
            }
        }
        Ok(if found.is_empty() { Trusted::Nobody } else { Trusted::These(found) })
    }

    /// The secret. macOS asks for the login password first.
    pub fn read(&self) -> Result<Zeroizing<String>, String> {
        let (mut length, mut data) = (0u32, null_mut());
        // SAFETY: the bytes are copied, wiped and given back.
        unsafe {
            check(SecKeychainItemCopyContent(self.0 .0, null_mut(), null_mut(), &mut length, &mut data))?;
            let bytes = std::slice::from_raw_parts_mut(data.cast::<u8>(), length as usize);
            let text = std::str::from_utf8(bytes).map(|s| Zeroizing::new(s.to_owned())).map_err(|_| "钥匙串里的内容不是一把更新密钥".to_owned());
            zeroize::Zeroize::zeroize(bytes);
            SecKeychainItemFreeContent(null_mut(), data);
            text
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All in a keychain file of this test's own, with dialogs switched off.
    #[test]
    fn the_item_is_nobodys_to_read_and_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("v118-keychain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let k = Keychain::test(&dir.join("t.keychain-db"), "test").unwrap();
        assert!(k.find().unwrap().is_none());

        k.add("the secret", "RWpublic", false).unwrap();
        let item = k.find().unwrap().unwrap();
        assert_eq!(item.public().unwrap(), "RWpublic");
        // As the owner's is made: nobody on the list, so reading needs the dialog, and without
        // one it is refused, to the program that made it too.
        assert_eq!(item.trusted().unwrap(), Trusted::Nobody);
        let e = item.read().unwrap_err();
        assert!(e.contains("-25308") || e.contains("-25293"), "{e}");
        assert!(!e.contains("the secret"));
        // A second one isn't put over it.
        assert!(k.add("other", "RWother", false).unwrap_err().contains("没有覆盖"));
        assert_eq!(k.find().unwrap().unwrap().public().unwrap(), "RWpublic");

        // 始终允许 for some program: it is on the list.
        let k = Keychain::test(&dir.join("u.keychain-db"), "test").unwrap();
        k.add("the secret", "RWpublic", true).unwrap();
        let item = k.find().unwrap().unwrap();
        let Trusted::These(who) = item.trusted().unwrap() else { panic!("nobody") };
        assert_eq!(who.len(), 1);
        assert_eq!(*item.read().unwrap(), "the secret");

        // Put aside: not found any more, a new one fits beside it, and the old one is as it was.
        assert_eq!(item.put_aside("2026-12-21 21:05:07").unwrap(), "DBCubby 更新签名密钥（旧的，2026-12-21 21:05:07 停用）");
        assert!(k.find().unwrap().is_none());
        k.add("a new secret", "RWnew", true).unwrap();
        let new = k.find().unwrap().unwrap();
        assert_eq!((new.public().unwrap().as_str(), new.read().unwrap().as_str()), ("RWnew", "a new secret"));
        assert_eq!((item.public().unwrap().as_str(), item.read().unwrap().as_str()), ("RWpublic", "the secret"));
        assert!(new.put_aside("2026-12-21 21:05:07").unwrap_err().contains("已经停用过一把"));
        assert!(k.find().unwrap().is_some());
        // Another on the same day, and a third one fits again.
        new.put_aside("2026-12-21 21:05:08").unwrap();
        assert!(k.find().unwrap().is_none());
        k.add("a third secret", "RWthird", true).unwrap();
        assert_eq!((new.public().unwrap().as_str(), item.public().unwrap().as_str()), ("RWnew", "RWpublic"));
        // The one nobody may read: that stays so.
        let k = Keychain::test(&dir.join("t.keychain-db"), "test").unwrap();
        let item = k.find().unwrap().unwrap();
        item.put_aside("2026-12-21 21:05:07").unwrap();
        assert!(k.find().unwrap().is_none() && item.trusted().unwrap() == Trusted::Nobody && item.read().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
