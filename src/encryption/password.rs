#[cfg(feature = "aes256")]
use std::sync::{Arc, Mutex};

use crate::ByteWriter;

/// Overwrites `bytes` with zeros. The volatile writes and the fence keep the compiler from
/// removing writes to memory that is freed right after.
fn zeroize(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, aligned and exclusive reference to a `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Number of derived keys a password holds. One archive uses one salt and one work factor in
/// almost every case. The limit covers a password that several archives use in turns.
#[cfg(feature = "aes256")]
const MAX_DERIVED_KEYS: usize = 16;

/// Largest salt the properties of an AES coder can hold.
#[cfg(feature = "aes256")]
const MAX_SALT_SIZE: usize = 16;

/// An AES key with the work factor and the salt it was derived with.
#[cfg(feature = "aes256")]
#[derive(Clone, Copy)]
struct DerivedKey {
    num_cycles_power: u8,
    salt: [u8; MAX_SALT_SIZE],
    salt_size: usize,
    key: [u8; 32],
}

/// The derived keys of a password, in a fixed array. A lookup or an insert allocates no memory,
/// which keeps the decoder free of allocations that cannot report a failure.
#[cfg(feature = "aes256")]
#[derive(Default)]
struct DerivedKeys {
    keys: [Option<DerivedKey>; MAX_DERIVED_KEYS],
    /// Index of the slot the next key is written to. The oldest key is replaced first.
    next: usize,
}

#[cfg(feature = "aes256")]
impl DerivedKeys {
    fn find(&self, num_cycles_power: u8, salt: &[u8]) -> Option<[u8; 32]> {
        self.keys
            .iter()
            .flatten()
            .find(|entry| {
                entry.num_cycles_power == num_cycles_power && &entry.salt[..entry.salt_size] == salt
            })
            .map(|entry| entry.key)
    }

    fn insert(&mut self, num_cycles_power: u8, salt: &[u8], key: [u8; 32]) {
        let mut entry = DerivedKey {
            num_cycles_power,
            salt: [0; MAX_SALT_SIZE],
            salt_size: salt.len(),
            key,
        };
        entry.salt[..salt.len()].copy_from_slice(salt);

        self.keys[self.next] = Some(entry);
        self.next = (self.next + 1) % MAX_DERIVED_KEYS;
    }

    fn zeroize(&mut self) {
        for entry in self.keys.iter_mut().flatten() {
            zeroize(&mut entry.key);
        }
    }
}

#[cfg(feature = "aes256")]
impl Drop for DerivedKeys {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// A password used for password protected, encrypted files.
///
/// Use [`Password::empty()`] to create an empty password when no
/// password is used.
///
/// You can convert strings easily into password using the Into/From traits:
///
/// ```rust
/// use sevenz_rust2::Password;
///
/// let password: Password = "a password string".into();
/// ```
///
/// A password keeps the AES keys derived from it, and its clones share them. Create one password
/// and clone it for each use. A new password derives its key again, which takes the full time
/// of the key derivation.
///
/// A dropped password overwrites its bytes with zeros. The AES keys derived from it are
/// overwritten when its last clone is dropped. Copies on the stack and the key schedule of a
/// cipher keep their content, also after the cipher is dropped.
#[derive(Default, Clone)]
pub struct Password {
    bytes: Vec<u8>,
    /// Keys derived from the password. The clones of a password share them, and they are freed
    /// with the last clone. An empty password holds none, and its creation allocates no memory.
    #[cfg(feature = "aes256")]
    derived_keys: Option<Arc<Mutex<DerivedKeys>>>,
}

impl Drop for Password {
    fn drop(&mut self) {
        zeroize(&mut self.bytes);
    }
}

impl PartialEq for Password {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Password {
    /// Creates a new [`Password`] from the given password string.
    ///
    /// Internally a password string is encoded as UTF-16.
    pub fn new(password: &str) -> Self {
        Self::from(password)
    }

    /// Creates a new [`Password`] from the given raw bytes.
    pub fn from_raw(bytes: &[u8]) -> Self {
        Self::from_bytes(bytes.to_vec())
    }

    /// Creates an empty password.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns the byte representation of the password.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns `true` if the password is empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            #[cfg(feature = "aes256")]
            derived_keys: (!bytes.is_empty()).then(Default::default),
            bytes,
        }
    }

    /// Returns the key for the work factor and the salt. Calls `derive` when the password holds
    /// no key for them and keeps the result for later calls.
    #[cfg(feature = "aes256")]
    pub(crate) fn derived_key(
        &self,
        num_cycles_power: u8,
        salt: &[u8],
        derive: impl FnOnce() -> [u8; 32],
    ) -> [u8; 32] {
        let Some(derived_keys) = self.derived_keys.as_ref() else {
            return derive();
        };
        if salt.len() > MAX_SALT_SIZE {
            return derive();
        }

        if let Some(key) = derived_keys.lock().unwrap().find(num_cycles_power, salt) {
            return key;
        }

        // The derivation runs without the lock. Other threads can read keys in the meantime.
        let key = derive();

        let mut derived_keys = derived_keys.lock().unwrap();
        if derived_keys.find(num_cycles_power, salt).is_none() {
            derived_keys.insert(num_cycles_power, salt, key);
        }
        key
    }
}

impl AsRef<[u8]> for Password {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl From<&str> for Password {
    fn from(s: &str) -> Self {
        let mut result = Vec::with_capacity(s.len() * 2);
        let utf16 = s.encode_utf16();
        for u in utf16 {
            let _ = result.write_u16(u);
        }
        Self::from_bytes(result)
    }
}

#[cfg(all(test, feature = "aes256"))]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn zeroize_overwrites_all_bytes() {
        let mut bytes = [0xA5_u8; 37];
        zeroize(&mut bytes);
        assert_eq!(bytes, [0; 37]);
    }

    #[test]
    fn derived_keys_are_overwritten() {
        let mut derived_keys = DerivedKeys::default();
        derived_keys.insert(19, b"salt-a", [1; 32]);
        derived_keys.insert(19, b"salt-b", [2; 32]);

        derived_keys.zeroize();

        assert_eq!(derived_keys.find(19, b"salt-a"), Some([0; 32]));
        assert_eq!(derived_keys.find(19, b"salt-b"), Some([0; 32]));
    }

    #[test]
    fn alternating_salts_derive_each_key_once() {
        let password = Password::new("password");
        let clone = password.clone();
        let derivations = Cell::new(0);
        let derive = |key: u8| {
            derivations.set(derivations.get() + 1);
            [key; 32]
        };

        for _ in 0..3 {
            assert_eq!(password.derived_key(19, b"salt-a", || derive(1)), [1; 32]);
            assert_eq!(clone.derived_key(19, b"salt-b", || derive(2)), [2; 32]);
        }

        assert_eq!(derivations.get(), 2);
    }

    #[test]
    fn work_factor_and_salt_select_the_key() {
        let password = Password::new("password");

        assert_eq!(password.derived_key(4, b"salt", || [1; 32]), [1; 32]);
        assert_eq!(password.derived_key(5, b"salt", || [2; 32]), [2; 32]);
        assert_eq!(password.derived_key(4, b"other", || [3; 32]), [3; 32]);
        assert_eq!(password.derived_key(4, b"salt", || [4; 32]), [1; 32]);
    }

    #[test]
    fn oldest_key_is_replaced_at_the_limit() {
        let password = Password::new("password");

        for salt in 0..=MAX_DERIVED_KEYS as u8 {
            password.derived_key(4, &[salt], || [salt; 32]);
        }

        assert_eq!(password.derived_key(4, &[1], || [0xFF; 32]), [1; 32]);
        assert_eq!(password.derived_key(4, &[0], || [0xFF; 32]), [0xFF; 32]);
    }

    #[test]
    fn passwords_with_the_same_bytes_keep_separate_keys() {
        let first = Password::new("password");
        let second = Password::new("password");

        assert!(first == second);
        assert_eq!(first.derived_key(4, b"salt", || [1; 32]), [1; 32]);
        assert_eq!(second.derived_key(4, b"salt", || [2; 32]), [2; 32]);
    }
}
