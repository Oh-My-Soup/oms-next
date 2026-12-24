//! Who somebody is on the board.

use std::{
    fs::File,
    io::{self, ErrorKind, Read},
    path::Path,
};

use oms_contracts::ContentDigest;
use oms_platform_user::private;
use oms_tool_board::AgentCredentials;

/// Longest name on the board, in characters.
const MAX_NAME_CHARS: usize = 64;
/// The file in the data directory with the random key of all identities, and the one that is locked
/// while the key is created.
const KEY_FILE: &str = "board-identity.key";
const KEY_LOCK_FILE: &str = "board-identity.lock";
/// The key is 32 bytes in hexadecimal digits.
const KEY_DIGITS: usize = 64;
/// Longer files are something else.
const MAX_KEY_FILE_BYTES: u64 = 128;

/// A name on the board, and the secret that proves it. The board makes a key and a handle of them,
/// so agents with different identities can vote on the posts of each other.
#[derive(Clone)]
pub(crate) struct BoardIdentity {
    name: String,
    seed: String,
}

impl BoardIdentity {
    /// The identity of `name` that belongs to exactly these `parts`. The same ones always give the
    /// same identity in a data directory.
    ///
    /// A model can know the parts, so a random key is mixed in, which is created for the first
    /// identity.
    pub(crate) fn derive(data_dir: &Path, name: &str, parts: &[&str]) -> io::Result<Self> {
        let key = load_or_create_key(data_dir)?;
        // The length in front keeps `["ab", "c"]` and `["a", "bc"]` apart.
        let mut text = Vec::new();
        for part in [key.as_str()].iter().chain(parts) {
            text.extend_from_slice(&part.len().to_le_bytes());
            text.extend_from_slice(part.as_bytes());
        }
        Ok(Self {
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
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn seed(&self) -> &str {
        &self.seed
    }
}

fn load_or_create_key(data_dir: &Path) -> io::Result<String> {
    let path = data_dir.join(KEY_FILE);
    let key = match read_key(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => create_key(data_dir, &path),
        read => read,
    };
    key.map_err(|error| io::Error::new(error.kind(), format!("`{}`: {error}", path.display())))
}

fn create_key(data_dir: &Path, path: &Path) -> io::Result<String> {
    let lock = private::open_or_create_file(&data_dir.join(KEY_LOCK_FILE))?;
    lock.lock()?;
    match read_key(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        // Somebody else was faster.
        read => return read,
    }
    let key = AgentCredentials::generate("key")
        .map_err(|error| io::Error::other(error.to_string()))?
        .secret_key_hex();
    private::replace_file(path, key.as_bytes())?;
    Ok(key)
}

fn read_key(path: &Path) -> io::Result<String> {
    private::check_private(path)?;
    let mut key = String::new();
    File::open(path)?
        .take(MAX_KEY_FILE_BYTES)
        .read_to_string(&mut key)?;
    if key.len() != KEY_DIGITS || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "the file holds no key",
        ));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, sync::Barrier, thread};

    use super::*;

    /// A new data directory. The caller deletes it.
    fn data_dir(label: &str) -> PathBuf {
        let name = format!("oms-next-board-identity-{label}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn handle(data_dir: &Path, name: &str, parts: &[&str]) -> String {
        let identity = BoardIdentity::derive(data_dir, name, parts).unwrap();
        let credentials = AgentCredentials::from_seed(identity.name(), identity.seed());
        credentials.unwrap().handle().to_owned()
    }

    #[test]
    fn everybody_has_an_identity_of_their_own_that_stays_the_same() {
        let dir = data_dir("own");
        let handle = |name: &str, parts: &[&str]| handle(&dir, name, parts);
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
        let odd = BoardIdentity::derive(&dir, &"a.b/é".repeat(40), &["x"]).unwrap();
        assert!(odd.name().starts_with("a-b--a-b--"), "{}", odd.name());
        assert_eq!(odd.name().len(), MAX_NAME_CHARS);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_is_known_about_somebody_does_not_give_their_identity() {
        let dirs = [data_dir("known-1"), data_dir("known-2")];
        let [first, second] = dirs
            .each_ref()
            .map(|dir| handle(dir, "user", &["oms-next user", "user"]));
        assert_ne!(first, second);
        for dir in dirs {
            private::check_private(&dir.join(KEY_FILE)).unwrap();
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn programs_that_start_at_once_get_the_same_key() {
        const PROGRAMS: usize = 8;
        let dir = data_dir("at-once");
        let barrier = Barrier::new(PROGRAMS);
        let keys: Vec<String> = thread::scope(|scope| {
            let started: Vec<_> = (0..PROGRAMS)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        load_or_create_key(&dir).unwrap()
                    })
                })
                .collect();
            started
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });
        let saved = fs::read_to_string(dir.join(KEY_FILE)).unwrap();
        assert!(keys.iter().all(|key| *key == saved), "{keys:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_key_is_neither_used_nor_replaced() {
        let dir = data_dir("broken");
        let path = dir.join(KEY_FILE);
        let too_long = "a".repeat(KEY_DIGITS + 1);
        let no_digits = "x".repeat(KEY_DIGITS);
        for broken in ["", "abc", too_long.as_str(), no_digits.as_str()] {
            private::replace_file(&path, broken.as_bytes()).unwrap();
            let error = load_or_create_key(&dir).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{broken}");
            assert!(error.to_string().contains(KEY_FILE), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_key_that_other_users_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = data_dir("open");
        load_or_create_key(&dir).unwrap();
        fs::set_permissions(dir.join(KEY_FILE), fs::Permissions::from_mode(0o644)).unwrap();
        let error = load_or_create_key(&dir).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
