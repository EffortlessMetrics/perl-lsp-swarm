use std::hash::{Hash, Hasher};

/// Hash in-memory document content for generation and cache comparisons.
///
/// The value is only comparable within one process; it is not a stable digest.
pub fn hash_content(content: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}
