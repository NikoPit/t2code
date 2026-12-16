//! A version-4 UUID, built from the standard library's randomly seeded hasher.
//!
//! Vibe names a session after the caller's UUID when `session/start` is given one, which is how
//! a thread t2code created is later resumed by the same ID.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
};

pub(crate) fn v4() -> String {
    let mut bytes = [0_u8; 16];
    for (index, chunk) in bytes.chunks_mut(8).enumerate() {
        // `RandomState` is keyed from the OS, so each instance hashes differently.
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_usize(index);
        hasher.write_u64(std::process::id().into());
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    // Set the version and variant nibbles so the value is a v4 UUID.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let mut uuid = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        uuid.push_str(&format!("{byte:02x}"));
    }
    uuid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_a_hyphenated_version_4_uuid() {
        let uuid = v4();
        assert_eq!(uuid.len(), 36);
        let groups = uuid.split('-').collect::<Vec<_>>();
        assert_eq!(
            groups.iter().map(|group| group.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(groups[2].starts_with('4'), "{uuid}");
        assert!(matches!(
            groups[3].chars().next(),
            Some('8' | '9' | 'a' | 'b')
        ));
        assert!(
            uuid.chars()
                .all(|character| character == '-' || character.is_ascii_hexdigit())
        );
    }

    #[test]
    fn does_not_repeat_itself() {
        let ids = (0..8)
            .map(|_| v4())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), 8);
    }
}
