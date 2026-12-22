//! Locked, zeroized buffers for passwords and other secrets, and process hardening.
//!
//! A secret lives in one fixed-size heap buffer that is locked into memory with `mlock`, so it is
//! never written to swap, and overwritten with zeros when it is dropped. The buffer never grows,
//! so no reallocation leaves a copy behind. Neither type implements `Display`, and `Debug` prints
//! only the length, so a secret cannot end up in a log by accident.
use std::fmt;
use zeroize::Zeroize;

/// The most bytes one secret holds. Longer input is refused rather than reallocated.
pub const CAPACITY: usize = 1024;

/// Bytes that must not leak: a PIN, a QR payload or the raw form of a [`SecretString`].
pub struct SecretBytes {
    buffer: Box<[u8; CAPACITY]>,
    len: usize,
    locked: bool,
}

impl SecretBytes {
    /// An empty secret.
    pub fn new() -> Self {
        let mut buffer = Box::new([0_u8; CAPACITY]);
        let locked = lock(buffer.as_mut_slice());
        Self {
            buffer,
            len: 0,
            locked,
        }
    }

    /// A secret holding `bytes`, or `None` when they exceed [`CAPACITY`].
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        let mut secret = Self::new();
        secret.extend(bytes).then_some(secret)
    }

    /// Appends `bytes`. Returns `false` and changes nothing when they would not fit.
    pub fn extend(&mut self, bytes: &[u8]) -> bool {
        let Some(end) = self
            .len
            .checked_add(bytes.len())
            .filter(|end| *end <= CAPACITY)
        else {
            return false;
        };
        self.buffer[self.len..end].copy_from_slice(bytes);
        self.len = end;
        true
    }

    /// The bytes held.
    pub fn as_slice(&self) -> &[u8] {
        &self.buffer[..self.len]
    }

    /// How many bytes are held.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing is held.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Forgets the contents, overwriting them.
    pub fn clear(&mut self) {
        self.buffer[..self.len].zeroize();
        self.len = 0;
    }

    fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.buffer[len..self.len].zeroize();
            self.len = len;
        }
    }
}

impl Default for SecretBytes {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for SecretBytes {
    fn clone(&self) -> Self {
        let mut copy = Self::new();
        copy.extend(self.as_slice());
        copy
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.buffer.zeroize();
        if self.locked {
            unlock(self.buffer.as_mut_slice());
        }
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretBytes({} bytes)", self.len)
    }
}

impl PartialEq for SecretBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// UTF-8 text that must not leak, such as a password being typed.
#[derive(Clone, Default, PartialEq)]
pub struct SecretString(SecretBytes);

impl SecretString {
    /// An empty secret.
    pub fn new() -> Self {
        Self(SecretBytes::new())
    }

    /// A secret holding `text`, or `None` when it exceeds [`CAPACITY`] bytes.
    pub fn from_text(text: &str) -> Option<Self> {
        SecretBytes::from_slice(text.as_bytes()).map(Self)
    }

    /// Appends `text`. Returns `false` and changes nothing when it would not fit.
    pub fn push_str(&mut self, text: &str) -> bool {
        self.0.extend(text.as_bytes())
    }

    /// Removes the last character. Returns `false` when there was none.
    pub fn pop(&mut self) -> bool {
        match self.as_str().char_indices().next_back() {
            Some((start, _)) => {
                self.0.truncate(start);
                true
            }
            None => false,
        }
    }

    /// Forgets the contents, overwriting them.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The text held.
    pub fn as_str(&self) -> &str {
        // Only whole `&str` values are ever appended and only whole characters removed, so the
        // bytes are always valid UTF-8; the fallback never runs.
        std::str::from_utf8(self.0.as_slice()).unwrap_or_default()
    }

    /// The UTF-8 bytes held.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    /// How many characters are held, which is what a masked field shows.
    pub fn chars(&self) -> usize {
        self.as_str().chars().count()
    }

    /// Whether nothing is held.
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Takes the contents, leaving this empty.
    #[must_use]
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretString({} bytes)", self.0.len())
    }
}

/// Locks `buffer` into memory. Returns `false` when the kernel refused, for example because
/// `RLIMIT_MEMLOCK` is exhausted; the secret still works and is still zeroized, but could be
/// swapped out.
#[expect(unsafe_code, reason = "mlock takes a raw pointer")]
fn lock(buffer: &mut [u8]) -> bool {
    // SAFETY: the pointer and length describe `buffer`, which stays allocated and at the same
    // address until `unlock` runs in `Drop`, because the owning `Box` is never reallocated.
    let result = unsafe { rustix::mm::mlock(buffer.as_mut_ptr().cast(), buffer.len()) };
    if let Err(error) = result {
        tracing::warn!(%error, "could not lock a secret buffer into memory");
        return false;
    }
    true
}

#[expect(unsafe_code, reason = "munlock takes a raw pointer")]
fn unlock(buffer: &mut [u8]) {
    // SAFETY: the same range `lock` locked; unlocking never touches the contents.
    let result = unsafe { rustix::mm::munlock(buffer.as_mut_ptr().cast(), buffer.len()) };
    if let Err(error) = result {
        tracing::debug!(%error, "munlock");
    }
}

/// Makes the process produce no core dumps and refuse ptrace from other processes of the same
/// user. Call it first thing in `main`, before any secret exists.
///
/// # Errors
/// Returns the error from `prctl(PR_SET_DUMPABLE, 0)`.
pub fn harden_process() -> rustix::io::Result<()> {
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_edits_by_whole_characters() {
        let mut secret = SecretString::new();
        assert!(secret.push_str("pá"));
        assert!(secret.push_str("ß"));
        assert_eq!(secret.chars(), 3);
        assert!(secret.pop());
        assert_eq!(secret.as_str(), "pá");
        assert!(secret.pop());
        assert!(secret.pop());
        assert!(!secret.pop());
        assert!(secret.is_empty());
    }

    #[test]
    fn overflow_is_refused_without_change() {
        let mut secret = SecretBytes::from_slice(&[1; CAPACITY - 1]).expect("fits");
        assert!(!secret.extend(&[2, 3]));
        assert_eq!(secret.len(), CAPACITY - 1);
        assert!(secret.extend(&[2]));
        assert!(SecretBytes::from_slice(&[0; CAPACITY + 1]).is_none());
    }

    #[test]
    fn debug_never_shows_contents() {
        let secret = SecretString::from_text("hunter2").expect("fits");
        let shown = format!("{secret:?}");
        assert!(!shown.contains("hunter2"));
        assert_eq!(shown, "SecretString(7 bytes)");
    }

    #[test]
    fn take_leaves_an_empty_secret() {
        let mut secret = SecretString::from_text("abc").expect("fits");
        let taken = secret.take();
        assert!(secret.is_empty());
        assert_eq!(taken.as_str(), "abc");
    }
}
