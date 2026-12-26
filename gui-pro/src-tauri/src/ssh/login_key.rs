//! The private key of an SSH login: a file the user picked, or a key the user pasted.
//!
//! A pasted key lies in the protected store, like every other secret, under a marker
//! (`stored-key:` and 32 hex digits). The marker stands where the path of a key file would: in the
//! saved record, in the window and in every command that takes `keyPath`. So the text of the key
//! never goes back to the window, and a marker that gets out opens nothing. Every save makes a new
//! marker, so the pool never takes a connection made with another key for this one.
//!
//! Nothing here is logged, and no error names the key, the marker or a path (D-29).

use crate::secret_store::{self, Lookup, SecretKind};
use russh::keys::PrivateKey;

const MARKER: &str = "stored-key:";

/// No private key is near this size: a wrong file is refused before it is read into memory.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// Whether `key_path` names a key of the protected store. The file picker gives absolute paths,
/// so a file never looks like this.
pub(crate) fn is_marker(key_path: &str) -> bool {
    key_path
        .strip_prefix(MARKER)
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Put a pasted key into the protected store and return the marker it lies under. Only a text that
/// reads as a private key is taken.
pub(crate) fn store(text: &str) -> Result<String, String> {
    read(text, "pasted")?;
    let marker = format!("{MARKER}{}", uuid::Uuid::new_v4().simple());
    secret_store::put_verified(SecretKind::SshKey, &marker, &tidy(text))
        .map_err(|_| "SSH_SECRET_SAVE_FAILED".to_string())?;
    Ok(marker)
}

/// Remove a pasted key from the protected store. The path of a file is left alone.
pub(crate) fn forget(marker: &str) {
    if is_marker(marker) {
        let _ = secret_store::delete(SecretKind::SshKey, marker);
    }
}

/// The key of a login; `None` when the login names none.
pub(crate) fn load(
    key_path: Option<&str>,
    key_data: Option<&str>,
) -> Result<Option<PrivateKey>, String> {
    if let Some(path) = key_path.filter(|path| !path.is_empty()) {
        if is_marker(path) {
            return match secret_store::get(SecretKind::SshKey, path) {
                Lookup::Found(text) => read(&text, "stored").map(Some),
                Lookup::Missing | Lookup::Unavailable => Err(provide_again("stored")),
            };
        }
        let small = std::fs::metadata(path).is_ok_and(|meta| meta.len() <= MAX_FILE_BYTES);
        let text = small.then(|| std::fs::read_to_string(path).ok()).flatten();
        let text = text.ok_or_else(|| provide_again("file"))?;
        return read(&text, "file").map(Some);
    }
    match key_data.filter(|text| !text.trim().is_empty()) {
        Some(text) => read(text, "pasted").map(Some),
        None => Ok(None),
    }
}

/// D-08: a key that cannot be used asks for another one instead of ending the login in a dead end.
/// The part after the bar says what is wrong with it.
pub(crate) fn provide_again(what: &str) -> String {
    format!("SSH_KEY_REENTER_REQUIRED|{what}")
}

fn read(text: &str, source: &str) -> Result<PrivateKey, String> {
    let text = tidy(text);
    if is_public(&text) {
        return Err(provide_again("public"));
    }
    if is_locked(&text) {
        return Err(provide_again("encrypted"));
    }
    match russh::keys::decode_secret_key(&text, None) {
        Ok(key) => Ok(key),
        Err(russh::keys::Error::KeyIsEncrypted) => Err(provide_again("encrypted")),
        Err(_) => Err(provide_again(source)),
    }
}

/// The text as the key reader wants it. A copy from a page or a chat brings a byte order mark,
/// spaces around the lines or the whole key in one line, and the reader knows none of these.
fn tidy(text: &str) -> String {
    let text = text.trim_start_matches('\u{feff}').trim();
    let lines = |part: &str| {
        part.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    match pem_parts(text) {
        // Only base64 stands between the two lines, so every gap in it is a lost line break.
        Some((head, body, tail)) if !body.contains(':') => {
            let body: Vec<&str> = body.split_whitespace().collect();
            format!("{head}\n{}\n{tail}\n", body.join("\n"))
        }
        _ => format!("{}\n", lines(text)),
    }
}

/// `-----BEGIN …-----`, what stands between, `-----END …-----`.
fn pem_parts(text: &str) -> Option<(&str, &str, &str)> {
    const DASHES: &str = "-----";
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    let start = text.find(BEGIN)?;
    let head_end = {
        let label = start + BEGIN.len();
        label + text[label..].find(DASHES)? + DASHES.len()
    };
    let tail = head_end + text[head_end..].find(END)?;
    let tail_end = {
        let label = tail + END.len();
        label + text[label..].find(DASHES)? + DASHES.len()
    };
    Some((
        &text[start..head_end],
        &text[head_end..tail],
        &text[tail..tail_end],
    ))
}

/// The other half of the pair, the one that belongs on the server.
fn is_public(text: &str) -> bool {
    ["ssh-", "ecdsa-sha2-", "sk-ssh-", "sk-ecdsa-"]
        .iter()
        .any(|kind| text.starts_with(kind))
        || text
            .lines()
            .next()
            .is_some_and(|line| line.contains("PUBLIC KEY"))
}

/// A key with a passphrase in one of the formats whose reader does not say so itself.
fn is_locked(text: &str) -> bool {
    text.lines().any(|line| {
        line == "-----BEGIN ENCRYPTED PRIVATE KEY-----"
            || (line.starts_with("Proc-Type:") && line.ends_with("ENCRYPTED"))
            || line
                .strip_prefix("Encryption:")
                .is_some_and(|cipher| cipher.trim() != "none")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::server_ssh_key::generate_ssh_keypair;

    fn pair() -> (String, String) {
        let pair = generate_ssh_keypair("login-key-test").expect("generate a key pair");
        (pair.private_pem, pair.fingerprint)
    }

    fn fingerprint(key: &PrivateKey) -> String {
        key.public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string()
    }

    fn refusal(key_path: Option<&str>, key_data: Option<&str>) -> String {
        load(key_path, key_data).expect_err("the key is refused")
    }

    #[test]
    fn a_pasted_key_is_found_again_by_its_marker_until_it_is_forgotten() {
        let (pem, print) = pair();
        let marker = store(&pem).unwrap();
        assert!(is_marker(&marker));
        assert!(
            !marker.contains("KEY"),
            "the marker says nothing of the key"
        );
        let key = load(Some(&marker), None).unwrap().expect("a key");
        assert_eq!(fingerprint(&key), print);

        let again = store(&pem).unwrap();
        assert_ne!(
            again, marker,
            "another save, another connection of the pool"
        );
        forget(&marker);
        assert_eq!(
            refusal(Some(&marker), None),
            "SSH_KEY_REENTER_REQUIRED|stored"
        );
        assert!(load(Some(&again), None).unwrap().is_some());
        forget(&again);
    }

    #[test]
    fn the_path_of_a_file_is_never_taken_for_a_marker() {
        for path in [
            "",
            "C:\\keys\\stored-key:0123456789abcdef0123456789abcdef",
            "stored-key:",
            "stored-key:0123456789abcdef0123456789abcde",
            "stored-key:0123456789abcdef0123456789abcdefa",
            "stored-key:..\\..\\0123456789abcdef01234567",
        ] {
            assert!(!is_marker(path), "{path}");
        }
        assert!(is_marker("stored-key:0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn a_key_survives_what_a_copy_does_to_it() {
        let (pem, print) = pair();
        let one_line = pem.lines().collect::<Vec<_>>().join(" ");
        let glued = pem.lines().collect::<String>();
        let indented = pem
            .lines()
            .map(|line| format!("    {line}  \r\n"))
            .collect::<String>();
        let quoted = format!(
            "\u{feff}\r\nmy key:\r\n{}\r\nthat was it",
            pem.replace('\n', "\r\n")
        );
        for text in [&pem, &one_line, &glued, &indented, &quoted] {
            let key = load(None, Some(text)).unwrap().expect("a key");
            assert_eq!(fingerprint(&key), print);
        }
    }

    #[test]
    fn a_file_is_read_like_a_paste_and_a_wrong_one_is_refused() {
        let dir = std::env::temp_dir().join(format!("tt_login_key_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (pem, print) = pair();
        let good = dir.join("key.pem");
        std::fs::write(&good, format!("\u{feff}{pem}")).unwrap();
        let key = load(good.to_str(), None).unwrap().expect("a key");
        assert_eq!(fingerprint(&key), print);

        let huge = dir.join("disk.img");
        std::fs::write(&huge, pem.repeat(400)).unwrap();
        let gone = dir.join("gone.pem");
        let refused = [&huge, &gone, &dir].map(|path| refusal(path.to_str(), None));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(refused, ["SSH_KEY_REENTER_REQUIRED|file"; 3]);
    }

    #[test]
    fn a_key_with_a_passphrase_says_so_in_every_format() {
        let (pem, _) = pair();
        let locked = russh::keys::decode_secret_key(&pem, None)
            .unwrap()
            .encrypt(&mut rand_0_10::rng(), "a passphrase")
            .unwrap()
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .to_string();
        let pkcs8 =
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nMIIB\n-----END ENCRYPTED PRIVATE KEY-----\n";
        let pkcs1 = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,00\n\nMIIB\n-----END RSA PRIVATE KEY-----\n";
        let putty =
            "PuTTY-User-Key-File-3: ssh-ed25519\r\nEncryption: aes256-cbc\r\nComment: work\r\n";
        for text in [locked.as_str(), pkcs8, pkcs1, putty] {
            assert_eq!(
                refusal(None, Some(text)),
                "SSH_KEY_REENTER_REQUIRED|encrypted"
            );
            assert_eq!(
                store(text).unwrap_err(),
                "SSH_KEY_REENTER_REQUIRED|encrypted"
            );
        }
    }

    #[test]
    fn the_public_half_and_a_torn_key_are_named_as_such() {
        let pair = generate_ssh_keypair("login-key-test").unwrap();
        for text in [
            pair.public_openssh.as_str(),
            "ecdsa-sha2-nistp256 AAAA",
            "-----BEGIN PUBLIC KEY-----\nMCow\n-----END PUBLIC KEY-----",
            "---- BEGIN SSH2 PUBLIC KEY ----\nAAAA\n---- END SSH2 PUBLIC KEY ----",
        ] {
            assert_eq!(refusal(None, Some(text)), "SSH_KEY_REENTER_REQUIRED|public");
        }
        let torn: String = pair
            .private_pem
            .lines()
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        for text in [torn.as_str(), "hunter2", "-----BEGIN ", "-----BEGIN X-----"] {
            assert_eq!(refusal(None, Some(text)), "SSH_KEY_REENTER_REQUIRED|pasted");
        }
        assert!(load(None, Some(" \r\n ")).unwrap().is_none());
        assert!(load(Some(""), None).unwrap().is_none());
    }
}
