//! The keys that 3.2.0 made for a server and kept on this PC. The app no longer makes them; what is
//! left is the way to forget one.
//!
//! The private PEM lies in the protected secret store (`SecretKind::SshKey`, key = host). A key that
//! 3.2.0 saved lies in Windows Credential Manager until the startup migration moves it.

/// Service name of the old Credential Manager entries (target `{host}.trusttunnel-sshkey`), kept
/// only to delete them. The test build uses a service of its own (still legacy-shaped) and unique
/// hosts, so a test never touches a saved key of the developer account.
#[cfg(not(test))]
const KEYRING_SERVICE_KEY: &str = "trusttunnel-sshkey";
#[cfg(test)]
const KEYRING_SERVICE_KEY: &str = "tt-test.trusttunnel-sshkey";

/// Clear the stored key and any old Credential Manager entry (idempotent, no error if absent).
pub fn keyring_clear_pem(host: &str) -> Result<(), String> {
    crate::secret_store::delete_with_legacy(
        crate::secret_store::SecretKind::SshKey,
        host,
        KEYRING_SERVICE_KEY,
    )
    .map_err(|_| "SSH_SECRET_CLEAR_FAILED".to_string())
}

/// A key pair in the format 3.2.0 made: the tests of the SSH client sign in with such keys.
#[cfg(test)]
pub struct GeneratedKey {
    /// OpenSSH PEM.
    pub private_pem: String,
    /// `ssh-ed25519 BASE64 trusttunnel@<host>`.
    pub public_openssh: String,
    /// `SHA256:abcdef...`
    pub fingerprint: String,
}

/// An Ed25519 key pair with the comment `trusttunnel@<host>`.
#[cfg(test)]
pub fn generate_ssh_keypair(host: &str) -> Result<GeneratedKey, String> {
    use ssh_key::{rand_core::OsRng, Algorithm, LineEnding, PrivateKey};
    let mut private = PrivateKey::random(&mut OsRng, Algorithm::Ed25519)
        .map_err(|e| format!("KEY_GEN_FAILED|{e}"))?;
    private.set_comment(format!("trusttunnel@{host}"));

    let private_pem = private
        .to_openssh(LineEnding::LF)
        .map_err(|e| format!("KEY_GEN_FAILED|pem_encode|{e}"))?
        .to_string();

    let public_openssh = private
        .public_key()
        .to_openssh()
        .map_err(|e| format!("KEY_GEN_FAILED|pub_encode|{e}"))?;

    let fingerprint = private
        .public_key()
        .fingerprint(ssh_key::HashAlg::Sha256)
        .to_string();

    Ok(GeneratedKey {
        private_pem,
        public_openssh,
        fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_store::{self, legacy_fixture, Lookup, SecretKind};

    #[test]
    fn generate_ed25519_format() {
        let result = generate_ssh_keypair("test-host").expect("generation must succeed");
        assert!(
            result
                .private_pem
                .starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"),
            "PEM must use OpenSSH format, got: {}",
            &result.private_pem[..50.min(result.private_pem.len())]
        );
        assert!(
            result.public_openssh.starts_with("ssh-ed25519 "),
            "Public key must be ssh-ed25519 type, got: {}",
            &result.public_openssh[..30.min(result.public_openssh.len())]
        );
        assert!(
            result.fingerprint.starts_with("SHA256:"),
            "Fingerprint must start with SHA256:, got: {}",
            result.fingerprint
        );
        assert!(
            result.public_openssh.contains("trusttunnel@test-host"),
            "Public key must contain comment trusttunnel@test-host"
        );
    }

    #[test]
    fn generate_then_parse_roundtrip() {
        // Existing keys generated with stable ssh-key 0.6 must remain usable
        // by the upgraded russh parser through their OpenSSH PEM encoding.
        let result = generate_ssh_keypair("roundtrip-host").expect("generation must succeed");
        let parsed = russh::keys::decode_secret_key(&result.private_pem, None);
        assert!(
            parsed.is_ok(),
            "russh::keys must parse ssh-key generated PEM, got error: {:?}",
            parsed.err()
        );
    }

    // The tests below run against the cfg(test) sandbox store. An old-style Credential Manager entry
    // is written under the test service with a unique host and deleted on every exit path (T-38-38).

    fn unique_host() -> String {
        format!("tt-test-{}.example", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn keyring_clear_idempotent() {
        let host = unique_host();
        keyring_clear_pem(&host).expect("clear must be idempotent");
        // Calling clear again should still be Ok (nothing there).
        keyring_clear_pem(&host).expect("clear must be idempotent");
    }

    #[test]
    fn clearing_a_key_removes_it_from_the_store_and_from_the_old_place() {
        let host = unique_host();
        let _cleanup = legacy_fixture::Cleanup::new(KEYRING_SERVICE_KEY, &host);
        secret_store::put_verified(SecretKind::SshKey, &host, "pem").expect("the key is stored");
        legacy_fixture::put(KEYRING_SERVICE_KEY, &host, "old-pem");
        keyring_clear_pem(&host).unwrap();
        assert!(!legacy_fixture::exists(KEYRING_SERVICE_KEY, &host));
        assert_eq!(
            secret_store::get(SecretKind::SshKey, &host),
            Lookup::Missing
        );
    }

    #[test]
    fn a_key_that_could_not_be_cleared_is_a_stable_code() {
        let host = unique_host();
        crate::protected_dir::force_failure_for_test(Some("acl"));
        let clear = keyring_clear_pem(&host);
        crate::protected_dir::force_failure_for_test(None);
        assert_eq!(clear, Err("SSH_SECRET_CLEAR_FAILED".to_string()));
    }
}
