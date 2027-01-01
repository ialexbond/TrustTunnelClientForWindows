//! The server programs the app can put on a server: the official release it pins, and its own
//! build of that release with repairs on top (`endpoint-mod/README.md` lists them).

/// The official release the wizard installs. It moves together with the pair of `install.sh` in
/// `deploy.rs`; `the_wizard_and_the_panel_name_the_same_official_release` holds them together.
pub(crate) const OFFICIAL_VERSION: &str = "1.3.1";

/// What `sha256sum` prints for the archives of that release. With them the way back to the
/// official program needs no answer from GitHub's API.
const OFFICIAL_ARCHIVES: [(&str, &str); 2] = [
    (
        "x86_64",
        "29fd330eafab37eb8ab668dcbd57aa8f99b46e26b268e5dc9b416a483fadca97",
    ),
    (
        "aarch64",
        "b82795893d50ea1ffe92fe5712d14282a024e87ee968cca25afdc4cb0aae6238",
    ),
];

/// SHA-256 of the program inside those two archives. `install.sh` compares nothing it downloads,
/// so the wizard compares the unpacked program before its first start.
pub(crate) const OFFICIAL_PROGRAMS: [&str; 2] = [
    "70e0349a55d977f6df8b14e476f8897aa2c1d8d5d441c3cba14f2039b8e35767",
    "f089cbc3a16600a5d04431b0baaae8d603b41ccd13952da9a52366e4bd603ae9",
];

pub(crate) fn pinned_digest(version: &str, arch: &str) -> Option<&'static str> {
    OFFICIAL_ARCHIVES
        .iter()
        .find(|(name, _)| version == OFFICIAL_VERSION && *name == arch)
        .map(|(_, digest)| *digest)
}

/// Where the archive of an official release lies. The caller has checked `version` with
/// `validate_version`; `arch` is one of the two names of [`official_arch`].
pub(crate) fn official_archive_url(version: &str, arch: &str) -> String {
    format!("https://github.com/TrustTunnel/TrustTunnel/releases/download/v{version}/trusttunnel-v{version}-linux-{arch}.tar.gz")
}

/// The name the releases use for what `uname -m` prints.
pub(crate) fn official_arch(uname: &str) -> Option<&'static str> {
    match uname.trim() {
        "x86_64" | "amd64" => Some("x86_64"),
        "aarch64" | "arm64" => Some("aarch64"),
        _ => None,
    }
}

/// Our build. It travels inside the app, so nothing has to be fetched and nobody can change it
/// on the way.
pub(crate) const OWN_VERSION: &str = "1.3.1-mod.4";
/// The first build of ours that carries the WEB proxy of Telegram. It stays when `OWN_VERSION`
/// moves on: a server with an older build that carries WEB needs no change for it.
pub(crate) const WEB_SINCE: &str = "1.3.1-mod.4";
pub(crate) const OWN_ARCH: &str = "x86_64";
/// SHA-256 of the unpacked program.
pub(crate) const OWN_SHA256: &str =
    "60e9c4af33ae0088aeb4709e6b6fd7d9ac862b36381df728a1ea4f3393078aae";
/// Brotli takes a third less room in the app than gzip, and its reader is in the app anyway.
const OWN_PROGRAM_BR: &[u8] = include_bytes!("../../endpoint-mod/trusttunnel_endpoint-x86_64.br");

/// Our build as every server can unpack it: Linux comes with gzip and hardly ever with brotli.
/// Takes about a second.
pub(crate) fn own_program_gz() -> std::io::Result<Vec<u8>> {
    let mut program = brotli_decompressor::Decompressor::new(OWN_PROGRAM_BR, 64 * 1024);
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::copy(&mut program, &mut packed)?;
    packed.finish()
}

/// What the app can put on a server without asking GitHub, for what `uname -m` prints there.
pub(crate) fn shipped_for(uname: &str) -> Vec<&'static str> {
    match official_arch(uname) {
        Some(OWN_ARCH) => vec![OFFICIAL_VERSION, OWN_VERSION],
        Some(_) => vec![OFFICIAL_VERSION],
        None => Vec::new(),
    }
}

/// A version of the server program: `1.3.1`, or `1.3.1-mod.2` for the second build of ours on
/// top of the official 1.3.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServerVersion {
    release: [u32; 3],
    own: Option<u32>,
}

impl ServerVersion {
    /// The first version in what `--version` prints. Any other suffix than ours is dropped.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut rest = text;
        while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
            let word = &rest[at..];
            let end = word
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(word.len());
            let numbers: Vec<Option<u32>> = word[..end]
                .trim_end_matches('.')
                .split('.')
                .map(|part| part.parse().ok())
                .collect();
            if let [Some(major), Some(minor), Some(patch), ..] = numbers[..] {
                let own = word[end..].strip_prefix("-mod.").and_then(|tail| {
                    let digits = tail
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(tail.len());
                    tail[..digits].parse().ok()
                });
                return Some(Self {
                    release: [major, minor, patch],
                    own,
                });
            }
            rest = &word[end..];
        }
        None
    }

    pub(crate) fn is_own(self) -> bool {
        self.own.is_some()
    }

    /// Newer in the same line. A version of the other line is never "newer": the app does not
    /// move a server from one line to the other unless the user asks for it.
    pub(crate) fn is_newer_than(self, other: Self) -> bool {
        self.is_own() == other.is_own() && (self.release, self.own) > (other.release, other.own)
    }
}

impl std::fmt::Display for ServerVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.release;
        write!(f, "{major}.{minor}.{patch}")?;
        self.own.map_or(Ok(()), |own| write!(f, "-mod.{own}"))
    }
}

/// CORE-05: an install over a working server never takes it back. Our build stays, and so does
/// an official release newer than the pinned one.
pub(crate) fn stays_on_reinstall(installed: &str) -> bool {
    match (
        ServerVersion::parse(installed),
        ServerVersion::parse(OFFICIAL_VERSION),
    ) {
        (Some(installed), Some(pinned)) => installed.is_own() || installed.is_newer_than(pinned),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::Read;

    fn version(text: &str) -> ServerVersion {
        ServerVersion::parse(text).unwrap()
    }

    #[test]
    fn a_version_keeps_the_number_of_our_build() {
        for (text, read) in [
            ("1.3.1", "1.3.1"),
            ("v1.3.1\n", "1.3.1"),
            ("trusttunnel_endpoint 1.3.1-mod.2\n", "1.3.1-mod.2"),
            ("1.3.1-mod.12 (release)", "1.3.1-mod.12"),
            ("1.3.2-rc.1", "1.3.2"),
            ("1.3.1-mod.", "1.3.1"),
            ("build 7, version 1.0.33", "1.0.33"),
        ] {
            assert_eq!(version(text).to_string(), read, "{text:?}");
        }
        for text in ["", "unknown", "1.3", "a.b.c", "99999999999.1.1"] {
            assert_eq!(ServerVersion::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn versions_are_ordered_inside_their_line_only() {
        assert!(version("1.10.0").is_newer_than(version("1.9.9")));
        assert!(version("1.3.1-mod.10").is_newer_than(version("1.3.1-mod.9")));
        assert!(version("1.3.2-mod.1").is_newer_than(version("1.3.1-mod.9")));
        assert!(!version("1.3.1").is_newer_than(version("1.3.1")));
        for (one, other) in [("1.3.2", "1.3.1-mod.2"), ("1.3.1-mod.2", "1.1.0")] {
            assert!(!version(one).is_newer_than(version(other)));
            assert!(!version(other).is_newer_than(version(one)));
        }
    }

    #[test]
    fn a_reinstall_never_takes_a_server_back() {
        for stays in ["1.3.2", "2.0.0", "1.3.1-mod.1", OWN_VERSION] {
            assert!(stays_on_reinstall(stays), "{stays}");
        }
        // An older or a broken program is replaced by the pinned release.
        for replaced in ["1.1.0", OFFICIAL_VERSION, "", "unknown"] {
            assert!(!stays_on_reinstall(replaced), "{replaced}");
        }
    }

    #[test]
    fn the_program_in_the_app_is_the_pinned_one() {
        let mut program = Vec::new();
        // As the server gets it, so both ways of packing are read back here.
        flate2::read::GzDecoder::new(own_program_gz().unwrap().as_slice())
            .read_to_end(&mut program)
            .unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(&program)), OWN_SHA256);
        // The version is compiled in, so the bytes and the constant cannot drift apart.
        assert!(program
            .windows(OWN_VERSION.len())
            .any(|window| window == OWN_VERSION.as_bytes()));
        assert!(version(OWN_VERSION).is_own());
        assert!(!version(WEB_SINCE).is_newer_than(version(OWN_VERSION)));
        assert!(crate::ssh::sanitize::validate_version(OWN_VERSION).is_ok());
    }

    #[test]
    fn a_server_is_offered_only_what_runs_on_it() {
        assert_eq!(shipped_for("x86_64"), [OFFICIAL_VERSION, OWN_VERSION]);
        assert_eq!(shipped_for("aarch64"), [OFFICIAL_VERSION]);
        assert!(shipped_for("riscv64").is_empty() && shipped_for("").is_empty());
    }

    #[test]
    fn the_pinned_archives_are_known_without_the_network() {
        for arch in ["x86_64", "aarch64"] {
            let digest = pinned_digest(OFFICIAL_VERSION, arch).unwrap();
            assert!(digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()));
        }
        assert_eq!(pinned_digest("1.3.0", "x86_64"), None);
        assert_eq!(official_arch("aarch64\n"), Some("aarch64"));
        assert_eq!(official_arch("armv7l"), None);
        assert_eq!(
            official_archive_url("1.3.1", "aarch64"),
            "https://github.com/TrustTunnel/TrustTunnel/releases/download/v1.3.1/trusttunnel-v1.3.1-linux-aarch64.tar.gz"
        );
    }
}
