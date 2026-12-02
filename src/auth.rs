//! Users and access tokens for the network server.
//!
//! A users file is TOML, made and changed with `ambitdb user add` and `ambitdb user remove`:
//!
//! ```toml
//! [[user]]
//! name = "nir"
//! token_sha256 = "5c0f…"        # the SHA-256 of the token, never the token itself
//! databases = ["*"]             # which databases this user may open; "*" means all
//! ```
//!
//! A token is 32 random bytes, written as `ambt_` and 64 hex digits. It is shown once, when it is
//! made. The server keeps only its hash, so a stolen users file does not give anyone access. A
//! token is long and random, so a fast hash is enough: there is nothing to guess.

use std::path::Path;

use serde::{Deserialize, Serialize};

const PREFIX: &str = "ambt_";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub token_sha256: String,
    #[serde(default = "all_databases")]
    pub databases: Vec<String>,
}

fn all_databases() -> Vec<String> {
    vec!["*".into()]
}

impl User {
    /// Whether this user may open the database called `name`.
    pub fn may_open(&self, name: &str) -> bool {
        self.databases.iter().any(|d| d == "*" || d == name)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Users {
    #[serde(rename = "user", default)]
    pub users: Vec<User>,
}

impl Users {
    pub fn load(path: &Path) -> Result<Users, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let users: Users = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut seen = std::collections::HashSet::new();
        for u in &users.users {
            if !seen.insert(&u.name) {
                return Err(format!(
                    "{}: the user '{}' appears twice",
                    path.display(),
                    u.name
                ));
            }
            if u.token_sha256.len() != 64 || !u.token_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(format!(
                    "{}: user '{}' has a token_sha256 that is not 64 hex digits",
                    path.display(),
                    u.name
                ));
            }
        }
        Ok(users)
    }

    /// The user this token belongs to, if any.
    pub fn check(&self, token: &str) -> Option<&User> {
        let hash = sha256_hex(token.trim().as_bytes());
        // Every entry is compared, so the time taken does not depend on which one matches.
        let mut found = None;
        for u in &self.users {
            if constant_time_eq(u.token_sha256.as_bytes(), hash.as_bytes()) {
                found = Some(u);
            }
        }
        found
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let body = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        let text = format!(
            "# AmbitDB users, for `ambitdb serve --users`. Change it with `ambitdb user add` and\n\
             # `ambitdb user remove`. Tokens are stored as SHA-256 hashes, never as they are.\n\n{body}"
        );
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        restrict_permissions(&tmp);
        std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
}

/// Adds a user with a new token, creating the file if needed. Returns the token: the only time
/// anyone sees it.
pub fn add_user(path: &Path, name: &str, databases: &[String]) -> Result<String, String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-@".contains(c))
    {
        return Err("a user name may hold letters, digits and _ . - @".into());
    }
    for d in databases {
        if d != "*" && !crate::server::valid_database_name(d) {
            return Err(format!("'{d}' is not a valid database name"));
        }
    }
    let mut users = if path.exists() {
        Users::load(path)?
    } else {
        Users::default()
    };
    if users.users.iter().any(|u| u.name == name) {
        return Err(format!(
            "the user '{name}' already exists; remove it first to give it a new token"
        ));
    }
    let token = new_token()?;
    users.users.push(User {
        name: name.to_string(),
        token_sha256: sha256_hex(token.as_bytes()),
        databases: if databases.is_empty() {
            all_databases()
        } else {
            databases.to_vec()
        },
    });
    users.save(path)?;
    Ok(token)
}

pub fn remove_user(path: &Path, name: &str) -> Result<(), String> {
    let mut users = Users::load(path)?;
    let before = users.users.len();
    users.users.retain(|u| u.name != name);
    if users.users.len() == before {
        return Err(format!("there is no user '{name}'"));
    }
    users.save(path)
}

fn new_token() -> Result<String, String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "the system's random number source failed".to_string())?;
    Ok(format!("{PREFIX}{}", hex(&bytes)))
}

fn sha256_hex(data: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Makes a file readable by its owner only, where the system supports that.
pub(crate) fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_standard() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn add_check_and_remove() {
        let dir = std::env::temp_dir().join(format!("ambitdb-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("users.toml");
        let _ = std::fs::remove_file(&path);

        let t1 = add_user(&path, "nir", &[]).unwrap();
        let t2 = add_user(&path, "ci", &["acme".into()]).unwrap();
        assert!(t1.starts_with("ambt_") && t1.len() == 5 + 64);
        assert_ne!(t1, t2);
        assert!(add_user(&path, "nir", &[])
            .unwrap_err()
            .contains("already exists"));
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains(&t1),
            "the token itself is never stored"
        );

        let users = Users::load(&path).unwrap();
        assert_eq!(users.check(&t1).unwrap().name, "nir");
        let ci = users.check(&t2).unwrap();
        assert!(ci.may_open("acme") && !ci.may_open("globex"));
        assert!(users.check("ambt_wrong").is_none());
        assert!(users.check("").is_none());

        remove_user(&path, "nir").unwrap();
        assert!(Users::load(&path).unwrap().check(&t1).is_none());
        assert!(remove_user(&path, "nir").is_err());
    }
}
