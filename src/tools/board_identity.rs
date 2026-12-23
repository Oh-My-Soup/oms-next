//! Who somebody is on the board.

use oms_contracts::ContentDigest;

/// Longest name on the board, in characters.
const MAX_NAME_CHARS: usize = 64;

/// A name on the board, and the secret that proves it. The board makes a key and a handle of them,
/// so agents with different identities can vote on the posts of each other.
#[derive(Clone)]
pub(crate) struct BoardIdentity {
    name: String,
    seed: String,
}

impl BoardIdentity {
    /// The identity of `name` that belongs to exactly these `parts`. The same ones always give the
    /// same identity.
    pub(crate) fn derive(name: &str, parts: &[&str]) -> Self {
        // The length in front keeps `["ab", "c"]` and `["a", "bc"]` apart.
        let mut text = Vec::new();
        for part in parts {
            text.extend_from_slice(&part.len().to_le_bytes());
            text.extend_from_slice(part.as_bytes());
        }
        Self {
            // The names of members can also have dots.
            name: name
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || ch == '_' {
                        ch
                    } else {
                        '-'
                    }
                })
                .take(MAX_NAME_CHARS)
                .collect(),
            seed: ContentDigest::sha256_of(&text).as_hex().to_owned(),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn seed(&self) -> &str {
        &self.seed
    }
}

#[cfg(test)]
mod tests {
    use oms_tool_board::AgentCredentials;

    use super::*;

    #[test]
    fn everybody_has_an_identity_of_their_own_that_stays_the_same() {
        let handle = |name: &str, parts: &[&str]| {
            let identity = BoardIdentity::derive(name, parts);
            let credentials = AgentCredentials::from_seed(identity.name(), identity.seed());
            credentials.unwrap().handle().to_owned()
        };
        let scout = handle("Scout", &["session 1", "Scout"]);
        assert_eq!(scout, handle("Scout", &["session 1", "Scout"]));
        for other in [
            handle("Critic", &["session 1", "Critic"]),
            handle("Scout", &["session 2", "Scout"]),
            handle("Scout", &["session 1Scout", ""]),
            handle("Scout", &["session 1S", "cout"]),
        ] {
            assert_ne!(scout, other);
        }
        let odd = BoardIdentity::derive(&"a.b/é".repeat(40), &["x"]);
        assert!(odd.name().starts_with("a-b--a-b--"), "{}", odd.name());
        assert_eq!(odd.name().len(), MAX_NAME_CHARS);
    }
}
