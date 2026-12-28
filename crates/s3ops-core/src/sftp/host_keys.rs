//! Host key verification: `~/.ssh/known_hosts` (read only) and s3ops' own file, which receives
//! the keys the user accepts.

use std::path::Path;

use russh::keys::known_hosts::{known_host_keys_path, learn_known_hosts_path};
use russh::keys::{Algorithm, HashAlg, PublicKey, PublicKeyBase64};

use super::SshPaths;
use crate::{CoreError, Result};

/// A host key nobody has vouched for yet, shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKey {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    /// `SHA256:…`, as printed by `ssh` and `ssh-keygen -l`.
    pub fingerprint: String,
    /// The host is known with keys of other types only.
    pub known_otherwise: bool,
    /// OpenSSH public key line.
    pub(crate) key: String,
}

fn unreadable(file: &Path, e: impl std::fmt::Display) -> CoreError {
    CoreError::ssh(format!("cannot use {}: {e}", file.display()))
}

fn recorded(paths: &SshPaths, host: &str, port: u16) -> Result<Vec<(String, PublicKey)>> {
    let mut keys = Vec::new();
    for file in [&paths.ssh_dir.join("known_hosts"), &paths.known_hosts] {
        let found = known_host_keys_path(host, port, file).map_err(|e| unreadable(file, e))?;
        keys.extend(found.into_iter().map(|(_, k)| (file.display().to_string(), k)));
    }
    Ok(keys)
}

/// Key types already recorded for the host, so that the server is asked for one of those.
pub(super) fn known_algorithms(paths: &SshPaths, host: &str, port: u16) -> Result<Vec<Algorithm>> {
    Ok(recorded(paths, host, port)?
        .iter()
        .map(|(_, k)| k.algorithm())
        .collect())
}

/// Accepts a recorded key. A changed or revoked key is refused for good, an unrecorded one is
/// reported as [`CoreError::UnknownHostKey`].
pub(super) fn check(paths: &SshPaths, host: &str, port: u16, key: &PublicKey) -> Result<()> {
    if revoked(&paths.ssh_dir.join("known_hosts"), key) {
        return Err(CoreError::ssh(format!(
            "the host key of {host} is marked as revoked in known_hosts"
        )));
    }
    let known = recorded(paths, host, port)?;
    if known.iter().any(|(_, k)| k.key_data() == key.key_data()) {
        return Ok(());
    }
    let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
    if let Some((file, _)) = known.iter().find(|(_, k)| k.algorithm() == key.algorithm()) {
        return Err(CoreError::ssh(format!(
            "THE HOST KEY OF {host} HAS CHANGED (now {fingerprint}). Someone may be intercepting the connection, \
             or the server was reinstalled. If the change is expected, remove the old key from {file}"
        )));
    }
    Err(CoreError::UnknownHostKey(Box::new(HostKey {
        host: host.to_owned(),
        port,
        algorithm: key.algorithm().to_string(),
        fingerprint,
        known_otherwise: !known.is_empty(),
        key: key.to_openssh().map_err(|e| CoreError::ssh(e.to_string()))?,
    })))
}

fn revoked(file: &Path, key: &PublicKey) -> bool {
    let blob = key.public_key_base64();
    std::fs::read_to_string(file).is_ok_and(|text| {
        text.lines()
            .filter(|l| l.starts_with("@revoked"))
            .any(|l| l.split_whitespace().any(|field| field == blob))
    })
}

/// Records a key the user accepted in s3ops' own file.
pub(crate) fn trust(paths: &SshPaths, key: &HostKey) -> Result<()> {
    let public = PublicKey::from_openssh(&key.key).map_err(|e| CoreError::ssh(e.to_string()))?;
    learn_known_hosts_path(&key.host, key.port, &public, &paths.known_hosts)
        .map_err(|e| unreadable(&paths.known_hosts, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const B: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";

    fn key(text: &str) -> PublicKey {
        PublicKey::from_openssh(text).unwrap()
    }

    #[test]
    fn unknown_then_trusted_then_changed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SshPaths::in_dir(dir.path());
        let Err(CoreError::UnknownHostKey(unknown)) = check(&paths, "h", 2222, &key(A)) else {
            panic!("expected an unknown key");
        };
        assert!(unknown.fingerprint.starts_with("SHA256:") && !unknown.known_otherwise);
        trust(&paths, &unknown).unwrap();
        check(&paths, "h", 2222, &key(A)).unwrap();
        assert!(matches!(
            check(&paths, "h", 22, &key(A)),
            Err(CoreError::UnknownHostKey(_))
        ));
        let changed = check(&paths, "h", 2222, &key(B)).unwrap_err();
        assert!(changed.to_string().contains("HAS CHANGED"), "{changed}");
        assert!(
            !paths.ssh_dir.join("known_hosts").exists(),
            "the user's file is never written"
        );
    }

    #[test]
    fn users_known_hosts_hashed_and_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SshPaths::in_dir(dir.path());
        std::fs::create_dir_all(&paths.ssh_dir).unwrap();
        let hashed = B.replace(
            "ssh-ed25519",
            "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= ssh-ed25519",
        );
        std::fs::write(paths.ssh_dir.join("known_hosts"), format!("{hashed}\n@revoked * {A}\n")).unwrap();
        check(&paths, "example.com", 22, &key(B)).unwrap();
        let e = check(&paths, "other", 22, &key(A)).unwrap_err();
        assert!(e.to_string().contains("revoked"), "{e}");
    }
}
