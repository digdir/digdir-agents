//! Ed25519 key pairs in OpenSSH encoding.

use ssh_key::{Algorithm, LineEnding, PrivateKey, getrandom::SysRng, rand_core::UnwrapErr};
use zeroize::Zeroizing;

use crate::Error;

/// One freshly generated or decoded key pair in OpenSSH encoding.
pub struct KeyPair {
    /// The private key in OpenSSH private key format, ending in a newline.
    pub private: Zeroizing<String>,
    /// The public key as one `authorized_keys`/`known_hosts` entry without a trailing newline.
    pub public: String,
}

impl KeyPair {
    /// Generates an Ed25519 key pair with the host's operating system randomness.
    ///
    /// # Errors
    ///
    /// Returns an error when the key cannot be generated or encoded.
    pub fn generate_ed25519(comment: &str) -> Result<Self, Error> {
        let mut key =
            PrivateKey::random(&mut UnwrapErr(SysRng), Algorithm::Ed25519).map_err(|error| key_error(&error))?;
        key.set_comment(comment);
        Self::from_private(&key)
    }

    /// Decodes an OpenSSH private key and derives its public entry.
    ///
    /// # Errors
    ///
    /// Returns an error when the bytes are not an unencrypted OpenSSH private key.
    pub fn from_openssh(private: &[u8]) -> Result<Self, Error> {
        let key = PrivateKey::from_openssh(private).map_err(|error| key_error(&error))?;
        Self::from_private(&key)
    }

    fn from_private(key: &PrivateKey) -> Result<Self, Error> {
        let private = key.to_openssh(LineEnding::LF).map_err(|error| key_error(&error))?;
        let public = key.public_key().to_openssh().map_err(|error| key_error(&error))?;
        Ok(Self {
            private: Zeroizing::new(private.to_string()),
            public,
        })
    }
}

fn key_error(error: &ssh_key::Error) -> Error {
    Error::Daemon(format!("SSH key operation failed: {error}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::KeyPair;

    #[test]
    fn generated_keys_are_openssh_ed25519() {
        let pair = KeyPair::generate_ed25519("agent-test").expect("key pair");
        assert!(pair.private.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(pair.private.ends_with("-----END OPENSSH PRIVATE KEY-----\n"));
        assert!(pair.public.starts_with("ssh-ed25519 AAAA"));
        assert!(pair.public.ends_with(" agent-test"));
        assert!(!pair.public.contains('\n'));

        let decoded = KeyPair::from_openssh(pair.private.as_bytes()).expect("decode");
        assert_eq!(decoded.public, pair.public);
        assert_ne!(
            KeyPair::generate_ed25519("other").expect("second pair").public,
            pair.public
        );
    }

    /// A key pair as agentctl wrote it with ssh-key 0.6, the release before 0.7. It is a test key and grants nothing.
    const KEY_FROM_SSH_KEY_0_6: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACDNO2QjC70zVX3JpiKs2xpzDkkioZ/oTZXUm7fDzqgGxAAAALgayj8tGso/
LQAAAAtzc2gtZWQyNTUxOQAAACDNO2QjC70zVX3JpiKs2xpzDkkioZ/oTZXUm7fDzqgGxA
AAAED8Af6v1Tb+/wVcIq+IhJp0mvSyyAR51uahTV0DsmsxPc07ZCMLvTNVfcmmIqzbGnMO
SSKhn+hNldSbt8POqAbEAAAAMWFnZW50Y3RsLTAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMD
AwMDAwMDAxQGFnZW50LTEBAgME
-----END OPENSSH PRIVATE KEY-----
";
    const PUBLIC_FROM_SSH_KEY_0_6: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIM07ZCMLvTNVfcmmIqzbGnMOSSKhn+hNldSbt8POqAbE agentctl-00000000000000000000000000000001@agent-1";

    /// agentctl keeps the host and client keys it generated and reads them back on every start. A key written by an
    /// earlier agentctl must give the same public entry, or every `known_hosts` and `authorized_keys` entry for it
    /// breaks, and must encode to the same bytes the guest's sshd was given before.
    #[test]
    fn keys_from_an_earlier_release_decode_unchanged() {
        let pair = KeyPair::from_openssh(KEY_FROM_SSH_KEY_0_6.as_bytes()).expect("decode");
        assert_eq!(pair.public, PUBLIC_FROM_SSH_KEY_0_6);
        assert_eq!(pair.private.as_str(), KEY_FROM_SSH_KEY_0_6);
    }
}
