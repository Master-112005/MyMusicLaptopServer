//! Pairing state machine: up to two paired clients, six-digit codes, lockout,
//! keys.
//!
//! This module is deliberately synchronous and has no I/O. `Core` combines it
//! with persistence and the library. Taking `now` as an argument makes the
//! 60-second lockout fully testable without sleeping.

use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

/// Maximum number of phones that can be paired with the same server at once.
pub const MAX_PAIRED_DEVICES: usize = 2;
pub const MAX_WRONG_ATTEMPTS: u32 = 5;
pub const LOCKOUT_SECS: u64 = 60;
pub const KEY_BYTES: usize = 32;
const CODE_SPACE: u32 = 1_000_000;

/// Identity of one paired phone. Only the hash of its key is retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedClient {
    /// Unique per-pairing identifier. It also acts as the stream revocation
    /// epoch for this client, so replacing or removing one phone never
    /// disturbs the other phone's streams.
    pub id: u64,
    pub device_name: String,
    pub key_hash: [u8; 32],
}

/// Safe-to-display view of a paired phone (never includes the key or hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: u64,
    pub device_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    AlreadyPaired,
    WrongCode,
    TooManyAttempts { retry_after_secs: u64 },
    Storage(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    Unauthorized,
}

#[derive(Debug, Clone)]
pub struct PairingRuntime {
    paired: Vec<PairedClient>,
    next_id: u64,
    code: String,
    failed_attempts: u32,
    blocked_until: Option<Instant>,
}

impl PairingRuntime {
    pub fn new(paired: Vec<PairedClient>) -> Self {
        let next_id = paired
            .iter()
            .map(|client| client.id)
            .max()
            .unwrap_or(0)
            .wrapping_add(1)
            .max(1);
        Self {
            paired,
            next_id,
            code: new_code(),
            failed_attempts: 0,
            blocked_until: None,
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    /// First paired phone's name, kept for single-phone callers/snapshots.
    pub fn paired_device(&self) -> Option<&str> {
        self.paired.first().map(|client| client.device_name.as_str())
    }

    pub fn paired_devices(&self) -> &[PairedClient] {
        &self.paired
    }

    pub fn is_paired(&self) -> bool {
        !self.paired.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.paired.len() >= MAX_PAIRED_DEVICES
    }

    /// How long pairing remains blocked, if it is currently locked out.
    pub fn lock_remaining(&self, now: Instant) -> Option<Duration> {
        self.blocked_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|remaining| !remaining.is_zero())
    }

    /// Check a pairing attempt. Refused only when both phone slots are taken.
    /// On the fifth consecutive wrong code a fresh code is generated
    /// immediately and pairing is blocked for 60 seconds. The fifth wrong
    /// attempt itself is still reported as `WrongCode`; every attempt during
    /// the lockout is reported as `TooManyAttempts`.
    pub fn check_pair(&mut self, code: &str, now: Instant) -> Result<(), PairError> {
        if self.is_full() {
            return Err(PairError::AlreadyPaired);
        }

        if let Some(until) = self.blocked_until {
            if now < until {
                let remaining = until.saturating_duration_since(now);
                let retry_after_secs = remaining.as_secs().max(1);
                return Err(PairError::TooManyAttempts { retry_after_secs });
            }
            self.blocked_until = None;
            self.failed_attempts = 0;
        }

        if constant_time_eq(code.as_bytes(), self.code.as_bytes()) {
            self.failed_attempts = 0;
            return Ok(());
        }

        self.failed_attempts = self.failed_attempts.saturating_add(1);
        if self.failed_attempts >= MAX_WRONG_ATTEMPTS {
            self.failed_attempts = 0;
            self.blocked_until = Some(now + Duration::from_secs(LOCKOUT_SECS));
            self.code = new_code();
        }
        Err(PairError::WrongCode)
    }

    /// Commit a successful pairing after `check_pair` returned `Ok(())`.
    /// The pairing code rotates so the next phone needs the fresh code.
    pub fn complete_pair(&mut self, device_name: String, key_hash: [u8; 32]) -> u64 {
        debug_assert!(
            !self.is_full(),
            "complete_pair called while both phone slots are full"
        );
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.paired.push(PairedClient {
            id,
            device_name,
            key_hash,
        });
        self.reset_pairing_window();
        id
    }

    /// Match an API key against any paired phone and return that phone's id.
    pub fn authenticate(&self, key: &str) -> Result<u64, AuthError> {
        let presented = hash_key(key);
        for client in &self.paired {
            if constant_time_eq(&presented, &client.key_hash) {
                return Ok(client.id);
            }
        }
        Err(AuthError::Unauthorized)
    }

    /// The client unpaired itself with `DELETE /pair`. Only that client's key
    /// is revoked; any other paired phone stays connected.
    pub fn unpair_with_key(&mut self, key: &str) -> Option<u64> {
        let presented = hash_key(key);
        let position = self
            .paired
            .iter()
            .position(|client| constant_time_eq(&presented, &client.key_hash))?;
        let removed = self.paired.remove(position);
        self.reset_pairing_window();
        Some(removed.id)
    }

    /// Remove one paired phone by id ("Remove phone" in the UI).
    pub fn unpair_device(&mut self, id: u64) -> bool {
        let Some(position) = self.paired.iter().position(|client| client.id == id) else {
            return false;
        };
        self.paired.remove(position);
        self.reset_pairing_window();
        true
    }

    /// Remove every paired phone ("Remove all phones" / legacy single-phone
    /// removal). All keys stop working immediately and the code rotates.
    pub fn unpair_all(&mut self) {
        if self.paired.is_empty() {
            return;
        }
        self.paired.clear();
        self.reset_pairing_window();
    }

    /// True only while the phone that opened a stream is still paired.
    pub fn is_epoch_authorized(&self, epoch: u64) -> bool {
        self.paired.iter().any(|client| client.id == epoch)
    }

    fn reset_pairing_window(&mut self) {
        self.code = new_code();
        self.failed_attempts = 0;
        self.blocked_until = None;
    }
}

/// Generate a random six-digit code, including leading zeroes.
pub fn new_code() -> String {
    let value = rand::rng().random_range(0..CODE_SPACE);
    format!("{value:06}")
}

/// Generate a random 256-bit key. Returns `(hex_key, sha256(hex_key))`.
pub fn new_key() -> (String, [u8; 32]) {
    let mut bytes = [0u8; KEY_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    let key = hex::encode(bytes);
    let hash = hash_key(&key);
    (key, hash)
}

/// SHA-256 of the key string exactly as sent in the Authorization header.
pub fn hash_key(key: &str) -> [u8; 32] {
    let digest = Sha256::digest(key.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn key_hash_to_hex(hash: &[u8; 32]) -> String {
    hex::encode(hash)
}

pub fn key_hash_from_hex(text: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(text.trim()).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_six_digits() {
        for _ in 0..200 {
            let code = new_code();
            assert_eq!(code.len(), 6);
            assert!(code.bytes().all(|b| b.is_ascii_digit()));
        }
    }

    #[test]
    fn keys_are_256_bit_hex_and_hashed() {
        let (key, hash) = new_key();
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(hash, hash_key(&key));
        assert_ne!(hex::encode(hash), key);
        assert_ne!(new_key().0, key);
    }

    #[test]
    fn wrong_code_lockout_rotates_code_and_expires() {
        let start = Instant::now();
        let mut runtime = PairingRuntime::new(Vec::new());
        let old_code = runtime.code().to_owned();
        let wrong = if old_code == "000000" { "000001" } else { "000000" };

        for attempt in 0..MAX_WRONG_ATTEMPTS {
            assert_eq!(runtime.check_pair(wrong, start), Err(PairError::WrongCode));
            if attempt < MAX_WRONG_ATTEMPTS - 1 {
                assert!(runtime.lock_remaining(start).is_none());
                assert_eq!(runtime.code(), old_code);
            }
        }

        // The fifth failure starts the lockout and rotates the code.
        assert_eq!(runtime.code().len(), 6);
        assert_ne!(runtime.code(), old_code);
        assert_eq!(runtime.lock_remaining(start), Some(Duration::from_secs(60)));

        // Even the newly generated code is refused while locked.
        let locked_code = runtime.code().to_owned();
        assert_eq!(
            runtime.check_pair(&locked_code, start + Duration::from_secs(1)),
            Err(PairError::TooManyAttempts { retry_after_secs: 59 })
        );

        // One second before expiry it is still locked.
        assert!(matches!(
            runtime.check_pair(&locked_code, start + Duration::from_secs(59)),
            Err(PairError::TooManyAttempts { .. })
        ));

        // At expiry the new code works.
        assert_eq!(
            runtime.check_pair(&locked_code, start + Duration::from_secs(60)),
            Ok(())
        );
    }

    #[test]
    fn lockout_blocks_even_the_correct_code() {
        let now = Instant::now();
        let mut runtime = PairingRuntime::new(Vec::new());
        let code = runtime.code().to_owned();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..5 {
            assert_eq!(runtime.check_pair(wrong, now), Err(PairError::WrongCode));
        }
        let new_code = runtime.code().to_owned();
        assert_eq!(
            runtime.check_pair(&new_code, now + Duration::from_secs(5)),
            Err(PairError::TooManyAttempts { retry_after_secs: 55 })
        );
        // If the client happened to guess the freshly generated code before
        // expiry, it is still refused.
        assert!(matches!(
            runtime.check_pair(&new_code, now + Duration::from_secs(30)),
            Err(PairError::TooManyAttempts { .. })
        ));
    }

    #[test]
    fn unpair_invalidates_key_and_epoch() {
        let mut runtime = PairingRuntime::new(Vec::new());
        let (key, hash) = new_key();
        let code = runtime.code().to_owned();
        runtime.check_pair(&code, Instant::now()).unwrap();
        runtime.complete_pair("Phone".into(), hash);
        let epoch = runtime.authenticate(&key).unwrap();
        assert!(runtime.is_epoch_authorized(epoch));

        assert_eq!(runtime.unpair_with_key(&key), Some(epoch));
        assert_eq!(runtime.authenticate(&key), Err(AuthError::Unauthorized));
        assert!(!runtime.is_epoch_authorized(epoch));
        assert!(!runtime.is_paired());
        assert!(runtime.lock_remaining(Instant::now()).is_none());
    }

    #[test]
    fn failures_before_success_do_not_lock_forever() {
        let now = Instant::now();
        let mut runtime = PairingRuntime::new(Vec::new());
        let code = runtime.code().to_owned();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..4 {
            assert_eq!(runtime.check_pair(wrong, now), Err(PairError::WrongCode));
        }
        assert_eq!(runtime.check_pair(&code, now), Ok(()));
        assert!(runtime.lock_remaining(now).is_none());
    }

    #[test]
    fn two_phones_pair_and_are_independently_revocable() {
        let now = Instant::now();
        let mut runtime = PairingRuntime::new(Vec::new());

        let code1 = runtime.code().to_owned();
        runtime.check_pair(&code1, now).unwrap();
        let (key1, hash1) = new_key();
        let id1 = runtime.complete_pair("Pixel 9".into(), hash1);
        let code2 = runtime.code().to_owned();
        assert_ne!(code2, code1, "pairing rotates the code");

        runtime.check_pair(&code2, now).unwrap();
        let (key2, hash2) = new_key();
        let id2 = runtime.complete_pair("Tablet".into(), hash2);
        assert_ne!(id1, id2);
        assert!(runtime.is_full());
        assert_eq!(runtime.paired_devices().len(), 2);

        // A third phone is refused without disturbing the paired phones.
        let code3 = runtime.code().to_owned();
        assert_eq!(
            runtime.check_pair(&code3, now),
            Err(PairError::AlreadyPaired)
        );
        assert_eq!(runtime.authenticate(&key1).unwrap(), id1);
        assert_eq!(runtime.authenticate(&key2).unwrap(), id2);

        // Removing one phone invalidates only its key and streams.
        assert!(runtime.unpair_device(id1));
        assert!(!runtime.unpair_device(id1));
        assert_eq!(runtime.authenticate(&key1), Err(AuthError::Unauthorized));
        assert_eq!(runtime.authenticate(&key2).unwrap(), id2);
        assert!(!runtime.is_epoch_authorized(id1));
        assert!(runtime.is_epoch_authorized(id2));
        assert_eq!(runtime.paired_device(), Some("Tablet"));
        assert_ne!(runtime.code(), code3);

        // The freed slot accepts a new phone with the fresh code and gets a
        // brand-new id, so an old stream from slot 1 stays revoked.
        let code4 = runtime.code().to_owned();
        runtime.check_pair(&code4, now).unwrap();
        let (key3, hash3) = new_key();
        let id3 = runtime.complete_pair("New Phone".into(), hash3);
        assert_ne!(id3, id1);
        assert_ne!(id3, id2);
        assert!(runtime.is_epoch_authorized(id2));
        assert!(runtime.is_epoch_authorized(id3));
        assert!(!runtime.is_epoch_authorized(id1));
        assert_eq!(runtime.authenticate(&key1), Err(AuthError::Unauthorized));
        assert_eq!(runtime.authenticate(&key2).unwrap(), id2);
        assert_eq!(runtime.authenticate(&key3).unwrap(), id3);

        // `unpair_with_key` removes only the phone that owns the key.
        assert_eq!(runtime.unpair_with_key(&key2), Some(id2));
        assert!(runtime.is_epoch_authorized(id3));
        assert!(!runtime.is_epoch_authorized(id2));
        assert_eq!(runtime.authenticate(&key2), Err(AuthError::Unauthorized));
        assert_eq!(runtime.authenticate(&key3).unwrap(), id3);
    }
}
