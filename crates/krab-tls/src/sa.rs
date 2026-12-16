use std::fmt;
use std::fs;
use std::path::Path;
use std::time::Duration;

use ring::digest::{SHA256, digest};
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
    UnparsedPublicKey,
};
use serde::{Deserialize, Serialize};

use crate::{Error, Identity, b64, fsutil, now_unix};

pub const ISSUER: &str = "https://kubernetes.default.svc.cluster.local";
const MAX_TOKEN_LEN: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaRef {
    pub name: String,
    pub uid: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KubeClaims {
    pub namespace: String,
    pub serviceaccount: SaRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub iss: String,
    pub sub: String,
    pub aud: Vec<String>,
    pub iat: u64,
    pub nbf: u64,
    pub exp: u64,
    #[serde(rename = "kubernetes.io")]
    pub kubernetes: KubeClaims,
}

impl Claims {
    pub fn identity(&self) -> Identity {
        let ns = &self.kubernetes.namespace;
        Identity {
            user: self.sub.clone(),
            groups: vec![
                "system:serviceaccounts".to_string(),
                format!("system:serviceaccounts:{ns}"),
                "system:authenticated".to_string(),
            ],
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    alg: String,
    typ: Option<String>,
    kid: Option<String>,
}

pub struct Signer {
    key: EcdsaKeyPair,
    kid: String,
}

impl fmt::Debug for Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer").field("kid", &self.kid).finish()
    }
}

fn bad(msg: &'static str) -> Error {
    Error::Token(msg)
}

impl Signer {
    pub fn new(data_dir: &Path) -> Result<Self, Error> {
        fsutil::ensure_dir(data_dir)?;
        let path = data_dir.join("sa.key");
        let rng = SystemRandom::new();
        let pkcs8 = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                    .map_err(|_| bad("key generation failed"))?;
                fsutil::write_private(&path, doc.as_ref())?;
                doc.as_ref().to_vec()
            }
            Err(e) => return Err(e.into()),
        };
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
            .map_err(|_| bad("invalid sa.key"))?;
        let kid = b64::encode_url(digest(&SHA256, key.public_key().as_ref()).as_ref());
        Ok(Signer { key, kid })
    }

    pub fn sign(
        &self,
        namespace: &str,
        sa_name: &str,
        sa_uid: &str,
        audience: &[&str],
        ttl: Duration,
    ) -> Result<String, Error> {
        self.sign_at(namespace, sa_name, sa_uid, audience, ttl, now_unix() as u64)
    }

    fn sign_at(
        &self,
        namespace: &str,
        sa_name: &str,
        sa_uid: &str,
        audience: &[&str],
        ttl: Duration,
        now: u64,
    ) -> Result<String, Error> {
        let claims = Claims {
            iss: ISSUER.to_string(),
            sub: format!("system:serviceaccount:{namespace}:{sa_name}"),
            aud: audience.iter().map(|s| s.to_string()).collect(),
            iat: now,
            nbf: now,
            exp: now.saturating_add(ttl.as_secs()),
            kubernetes: KubeClaims {
                namespace: namespace.to_string(),
                serviceaccount: SaRef {
                    name: sa_name.to_string(),
                    uid: sa_uid.to_string(),
                },
            },
        };
        let header = format!(r#"{{"alg":"ES256","typ":"JWT","kid":"{}"}}"#, self.kid);
        let payload = serde_json::to_vec(&claims).map_err(|_| bad("encode failed"))?;
        let signing_input = format!(
            "{}.{}",
            b64::encode_url(header.as_bytes()),
            b64::encode_url(&payload)
        );
        let sig = self
            .key
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| bad("signing failed"))?;
        Ok(format!("{signing_input}.{}", b64::encode_url(sig.as_ref())))
    }

    pub fn verify(&self, token: &str) -> Result<Claims, Error> {
        self.verify_at(token, now_unix() as u64)
    }

    fn verify_at(&self, token: &str, now: u64) -> Result<Claims, Error> {
        if token.len() > MAX_TOKEN_LEN {
            return Err(bad("too long"));
        }
        let mut parts = token.split('.');
        let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad("malformed"));
        };
        let header: Header = serde_json::from_slice(&b64::decode_url(h).ok_or(bad("malformed"))?)
            .map_err(|_| bad("malformed header"))?;
        if header.alg != "ES256" || header.kid.as_deref().is_some_and(|k| k != self.kid) {
            return Err(bad("unsupported header"));
        }
        let sig = b64::decode_url(s).ok_or(bad("malformed"))?;
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, self.key.public_key().as_ref())
            .verify(&token.as_bytes()[..h.len() + 1 + p.len()], &sig)
            .map_err(|_| bad("bad signature"))?;
        let claims: Claims = serde_json::from_slice(&b64::decode_url(p).ok_or(bad("malformed"))?)
            .map_err(|_| bad("malformed claims"))?;
        if claims.iss != ISSUER {
            return Err(bad("bad issuer"));
        }
        if claims.exp <= now {
            return Err(bad("expired"));
        }
        if claims.nbf > now {
            return Err(bad("not yet valid"));
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn signer() -> (tempfile::TempDir, Signer) {
        let d = tempfile::tempdir().unwrap();
        let s = Signer::new(d.path()).unwrap();
        (d, s)
    }

    #[test]
    fn sign_verify_roundtrip() {
        let (d, s) = signer();
        let t = s
            .sign(
                "default",
                "builder",
                "uid-1",
                &["api"],
                Duration::from_secs(600),
            )
            .unwrap();
        let c = s.verify(&t).unwrap();
        assert_eq!(c.iss, ISSUER);
        assert_eq!(c.sub, "system:serviceaccount:default:builder");
        assert_eq!(c.aud, vec!["api".to_string()]);
        assert_eq!(c.kubernetes.namespace, "default");
        assert_eq!(c.kubernetes.serviceaccount.uid, "uid-1");
        assert!(
            c.identity()
                .groups
                .contains(&"system:serviceaccounts:default".to_string())
        );
        let again = Signer::new(d.path()).unwrap();
        assert!(again.verify(&t).is_ok());
        let mode = fs::metadata(d.path().join("sa.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn rejects_expired_and_future() {
        let (_d, s) = signer();
        let now = now_unix() as u64;
        let old = s
            .sign_at("ns", "a", "u", &[], Duration::from_secs(10), now - 100)
            .unwrap();
        assert!(s.verify(&old).is_err());
        let future = s
            .sign_at("ns", "a", "u", &[], Duration::from_secs(10), now + 1000)
            .unwrap();
        assert!(s.verify(&future).is_err());
    }

    #[test]
    fn rejects_tampering() {
        let (_d, s) = signer();
        let t = s
            .sign("ns", "a", "u", &[], Duration::from_secs(600))
            .unwrap();
        let parts: Vec<&str> = t.split('.').collect();
        let forged = Claims {
            sub: "system:serviceaccount:kube-system:admin".into(),
            ..s.verify(&t).unwrap()
        };
        let payload = b64::encode_url(&serde_json::to_vec(&forged).unwrap());
        assert!(
            s.verify(&format!("{}.{}.{}", parts[0], payload, parts[2]))
                .is_err()
        );
        let none_header = b64::encode_url(br#"{"alg":"none"}"#);
        assert!(s.verify(&format!("{none_header}.{}.", parts[1])).is_err());
        assert!(s.verify(&format!("{}.{}", parts[0], parts[1])).is_err());
        assert!(s.verify(&format!("{t}.x")).is_err());
        let mut sig = b64::decode_url(parts[2]).unwrap();
        sig[0] ^= 1;
        let flipped = format!("{}.{}.{}", parts[0], parts[1], b64::encode_url(&sig));
        assert!(s.verify(&flipped).is_err());
        assert!(s.verify("").is_err());
    }

    #[test]
    fn rejects_foreign_key() {
        let (_d, a) = signer();
        let (_e, b) = signer();
        let t = a
            .sign("ns", "a", "u", &[], Duration::from_secs(600))
            .unwrap();
        assert!(b.verify(&t).is_err());
    }

    #[test]
    fn rejects_oversized_credentials_before_parsing() {
        let (_d, s) = signer();
        let t = s
            .sign("ns", "a", "u", &[], Duration::from_secs(600))
            .unwrap();
        assert!(t.len() <= MAX_TOKEN_LEN);
        assert!(s.verify(&t).is_ok());
        let over = format!("{t}.{}", "a".repeat(MAX_TOKEN_LEN));
        assert!(matches!(s.verify(&over), Err(Error::Token("too long"))));
        let junk = "b".repeat(MAX_TOKEN_LEN + 1);
        assert!(matches!(s.verify(&junk), Err(Error::Token("too long"))));
    }
}
