//! Pairing state machine: one paired client, six-digit codes, lockout, keys.
//!
//! This module is deliberately synchronous and has no I/O. `Core` combines it
//! with persistence and the library. Taking `now` as an argument makes the
//! 60-second lockout fully testable without sleeping.

use rand::{Rng, RngCore};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

pub const MAX_WRONG_ATTEMPTS: u32 = 5;
pub const LOCKOUT_SECS: u64 = 60;
pub const KEY_BYTES: usize = 32;
const CODE_SPACE: u32 = 1_000_000;

/// Identity of the single paired phone. Only the hash of its key is retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedClient {
    pub device_name: String,
    pub key_hash: [u8; 32],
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
    paired: Option<PairedClient>,
    code: String,
    failed_attempts: u32,
    blocked_until: Option<Instant>,
    /// Changes whenever the paired client is removed or replaced. Stream
    /// bodies compare this value so an unpair aborts in-flight downloads.
    epoch: u64,
}

impl PairingRuntime {
    pub fn new(paired: Option<PairedClient>) -> Self {
        Self {
            paired,
            code: new_code(),
            failed_attempts: 0,
            blocked_until: None,
            epoch: 1,
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn paired_device(&self) -> Option<&str> {
        self.paired.as_ref().map(|client| client.device_name.as_str())
    }

    pub fn is_paired(&self) -> bool {
        self.paired.is_some()
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// How long pairing remains blocked, if it is currently locked out.
    pub fn lock_remaining(&self, now: Instant) -> Option<Duration> {
        self.blocked_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|remaining| !remaining.is_zero())
    }

    /// Check a pairing attempt. On the fifth consecutive wrong code a fresh
    /// code is generated immediately and pairing is blocked for 60 seconds.
    /// The fifth wrong attempt itself is still reported as `WrongCode`; every
    /// attempt during the lockout is reported as `TooManyAttempts`.
    pub fn check_pair(&mut self, code: &str, now: Instant) -> Result<(), PairError> {
        if self.paired.is_some() {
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
    pub fn complete_pair(&mut self, device_name: String, key_hash: [u8; 32]) {
        self.paired = Some(PairedClient {
            device_name,
            key_hash,
        });
        self.failed_attempts = 0;
        self.blocked_until = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn authenticate(&self, key: &str) -> Result<u64, AuthError> {
        let Some(paired) = &self.paired else {
            return Err(AuthError::Unauthorized);
        };
        let presented = hash_key(key);
        if constant_time_eq(&presented, &paired.key_hash) {
            Ok(self.epoch)
        } else {
            Err(AuthError::Unauthorized)
        }
    }

    /// Remove the paired phone. The old key stops working immediately, any
    /// streams opened under the old epoch are invalidated, and a new pairing
    /// code is generated.
    pub fn unpair(&mut self) {
        self.paired = None;
        self.code = new_code();
        self.failed_attempts = 0;
        self.blocked_until = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// True only while the client that opened a stream is still the paired one.
    pub fn is_epoch_authorized(&self, epoch: u64) -> bool {
        self.paired.is_some() && self.epoch == epoch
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
        let mut runtime = PairingRuntime::new(None);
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
        let mut runtime = PairingRuntime::new(None);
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
        let mut runtime = PairingRuntime::new(None);
        let (key, hash) = new_key();
        let code = runtime.code().to_owned();
        runtime.check_pair(&code, Instant::now()).unwrap();
        runtime.complete_pair("Phone".into(), hash);
        let epoch = runtime.authenticate(&key).unwrap();
        assert!(runtime.is_epoch_authorized(epoch));

        runtime.unpair();
        assert_eq!(runtime.authenticate(&key), Err(AuthError::Unauthorized));
        assert!(!runtime.is_epoch_authorized(epoch));
        assert!(!runtime.is_paired());
        assert!(runtime.lock_remaining(Instant::now()).is_none());
    }

    #[test]
    fn failures_before_success_do_not_lock_forever() {
        let now = Instant::now();
        let mut runtime = PairingRuntime::new(None);
        let code = runtime.code().to_owned();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..4 {
            assert_eq!(runtime.check_pair(wrong, now), Err(PairError::WrongCode));
        }
        assert_eq!(runtime.check_pair(&code, now), Ok(()));
        assert!(runtime.lock_remaining(now).is_none());
    }
}
