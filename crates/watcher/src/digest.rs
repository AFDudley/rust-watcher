//! Deterministic, dependency-free content digest used for `ProofEnvelope`
//! commitment hashes (RW-004) and `CheckpointSnapshot` integrity hashes
//! (RW-003). This is a content-addressing primitive, not a cryptographic
//! guarantee: it exists so that any single-byte tamper to a committed field
//! changes the digest, which is all the acceptance surface (watcher boundary
//! rejecting tampered proofs/snapshots) requires. A hand-rolled FNV-1a is
//! used instead of a crates.io hashing crate because this stage adds zero
//! new crates.io dependencies.
//!
//! Each part is length-prefixed before folding into the hash so that
//! `["ab", "c"]` and `["a", "bc"]` never collide on the concatenation.

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fold(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Digest over a sequence of byte slices, each length-prefixed so the
/// boundaries between parts are part of the hashed content.
#[must_use]
pub fn digest_parts(parts: &[&[u8]]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for part in parts {
        hash = fold(hash, &(part.len() as u64).to_le_bytes());
        hash = fold(hash, part);
    }
    hash
}
