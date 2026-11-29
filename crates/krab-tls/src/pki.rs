use std::fmt;
use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::str::FromStr;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use time::OffsetDateTime;

use crate::{Error, fsutil, now_unix};

const DAY: i64 = 86_400;
const CA_LIFETIME: i64 = 3650 * DAY;
const LEAF_LIFETIME: i64 = 365 * DAY;
const RENEW_BEFORE: i64 = 30 * DAY;
const BACKDATE: i64 = 3600;
const BASE_SANS: [&str; 7] = [
    "localhost",
    "127.0.0.1",
    "::1",
    "kubernetes",
    "kubernetes.default",
    "kubernetes.default.svc",
    "kubernetes.default.svc.cluster.local",
];

pub struct Pki {
    pub ca_cert_pem: String,
    pub server_cert_pem: String,
    pub server_key_pem: String,
    pub admin_cert_pem: String,
    pub admin_key_pem: String,
}

impl fmt::Debug for Pki {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pki").finish_non_exhaustive()
    }
}

struct Meta {
    server_not_after: i64,
    admin_not_after: i64,
    sans: Vec<String>,
}

impl Meta {
    fn render(&self) -> String {
        format!(
            "server_not_after={}\nadmin_not_after={}\nsans={}\n",
            self.server_not_after,
            self.admin_not_after,
            self.sans.join(",")
        )
    }

    fn parse(text: &str) -> Option<Meta> {
        let mut server = None;
        let mut admin = None;
        let mut sans = None;
        for line in text.lines() {
            let (k, v) = line.split_once('=')?;
            match k {
                "server_not_after" => server = v.parse().ok(),
                "admin_not_after" => admin = v.parse().ok(),
                "sans" => sans = Some(v.split(',').map(str::to_string).collect()),
                _ => {}
            }
        }
        Some(Meta {
            server_not_after: server?,
            admin_not_after: admin?,
            sans: sans?,
        })
    }
}

fn ts(secs: i64) -> Result<OffsetDateTime, Error> {
    OffsetDateTime::from_unix_timestamp(secs).map_err(|e| Error::Cert(e.to_string()))
}

fn ca_params(now: i64) -> Result<CertificateParams, Error> {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "krabkube-ca");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_before = ts(now - BACKDATE)?;
    p.not_after = ts(now + CA_LIFETIME)?;
    Ok(p)
}

fn leaf_params(
    cn: &str,
    org: Option<&str>,
    eku: ExtendedKeyUsagePurpose,
    sans: &[String],
    now: i64,
) -> Result<CertificateParams, Error> {
    let mut p = CertificateParams::new(sans.to_vec())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    if let Some(o) = org {
        dn.push(DnType::OrganizationName, o);
    }
    p.distinguished_name = dn;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![eku];
    p.not_before = ts(now - BACKDATE)?;
    p.not_after = ts(now + LEAF_LIFETIME)?;
    Ok(p)
}

fn new_key() -> Result<KeyPair, Error> {
    Ok(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?)
}

fn issue(
    issuer: &Issuer<'_, KeyPair>,
    params: CertificateParams,
    cert_path: &Path,
    key_path: &Path,
) -> Result<(), Error> {
    let key = new_key()?;
    let cert = params.signed_by(&key, issuer)?;
    fsutil::write_private(key_path, key.serialize_pem().as_bytes())?;
    fsutil::write_public(cert_path, cert.pem().as_bytes())?;
    Ok(())
}

fn normalize_sans(hostname: &str, extra: &[String]) -> Vec<String> {
    let mut sans: Vec<String> = BASE_SANS
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once(hostname.to_string()))
        .chain(extra.iter().cloned())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| match IpAddr::from_str(&s) {
            Ok(ip) => ip.to_string(),
            Err(_) => s,
        })
        .collect();
    sans.sort();
    sans.dedup();
    sans
}

pub fn ensure(data_dir: &Path, hostname: &str, extra_sans: &[String]) -> Result<Pki, Error> {
    ensure_at(data_dir, hostname, extra_sans, now_unix())
}

fn ensure_at(
    data_dir: &Path,
    hostname: &str,
    extra_sans: &[String],
    now: i64,
) -> Result<Pki, Error> {
    fsutil::ensure_dir(data_dir)?;
    let ca_cert = data_dir.join("ca.crt");
    let ca_key = data_dir.join("ca.key");
    let server_cert = data_dir.join("server.crt");
    let server_key = data_dir.join("server.key");
    let admin_cert = data_dir.join("admin.crt");
    let admin_key = data_dir.join("admin.key");
    let meta_path = data_dir.join("pki.meta");

    let ca_key_pair = if ca_cert.exists() && ca_key.exists() {
        KeyPair::from_pem(&fs::read_to_string(&ca_key)?)?
    } else {
        let key = new_key()?;
        let cert = ca_params(now)?.self_signed(&key)?;
        fsutil::write_private(&ca_key, key.serialize_pem().as_bytes())?;
        fsutil::write_public(&ca_cert, cert.pem().as_bytes())?;
        for p in [&server_cert, &admin_cert] {
            let _ = fs::remove_file(p);
        }
        key
    };
    let issuer = Issuer::new(ca_params(now)?, ca_key_pair);

    let sans = normalize_sans(hostname, extra_sans);
    let old = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|t| Meta::parse(&t));
    let fresh = |not_after: i64| not_after - now > RENEW_BEFORE;
    let server_ok = server_cert.exists()
        && server_key.exists()
        && old
            .as_ref()
            .is_some_and(|m| m.sans == sans && fresh(m.server_not_after));
    let admin_ok = admin_cert.exists()
        && admin_key.exists()
        && old.as_ref().is_some_and(|m| fresh(m.admin_not_after));

    let mut meta = Meta {
        server_not_after: old.as_ref().map_or(0, |m| m.server_not_after),
        admin_not_after: old.as_ref().map_or(0, |m| m.admin_not_after),
        sans: sans.clone(),
    };
    if !server_ok {
        let params = leaf_params(
            "kube-apiserver",
            None,
            ExtendedKeyUsagePurpose::ServerAuth,
            &sans,
            now,
        )?;
        issue(&issuer, params, &server_cert, &server_key)?;
        meta.server_not_after = now + LEAF_LIFETIME;
    }
    if !admin_ok {
        let params = leaf_params(
            "kubernetes-admin",
            Some("system:masters"),
            ExtendedKeyUsagePurpose::ClientAuth,
            &[],
            now,
        )?;
        issue(&issuer, params, &admin_cert, &admin_key)?;
        meta.admin_not_after = now + LEAF_LIFETIME;
    }
    if !server_ok || !admin_ok || old.is_none() {
        fsutil::write_public(&meta_path, meta.render().as_bytes())?;
    }

    Ok(Pki {
        ca_cert_pem: fs::read_to_string(&ca_cert)?,
        server_cert_pem: fs::read_to_string(&server_cert)?,
        server_key_pem: fs::read_to_string(&server_key)?,
        admin_cert_pem: fs::read_to_string(&admin_cert)?,
        admin_key_pem: fs::read_to_string(&admin_key)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn creates_files_with_modes() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("pki");
        ensure(&dir, "node1", &[]).unwrap();
        assert_eq!(mode(&dir), 0o700);
        for k in ["ca.key", "server.key", "admin.key"] {
            assert_eq!(mode(&dir.join(k)), 0o600, "{k}");
        }
        for c in ["ca.crt", "server.crt", "admin.crt"] {
            assert!(dir.join(c).exists());
        }
    }

    #[test]
    fn stable_on_second_run() {
        let d = tempfile::tempdir().unwrap();
        let a = ensure(d.path(), "node1", &[]).unwrap();
        let b = ensure(d.path(), "node1", &[]).unwrap();
        assert_eq!(a.ca_cert_pem, b.ca_cert_pem);
        assert_eq!(a.server_cert_pem, b.server_cert_pem);
        assert_eq!(a.admin_cert_pem, b.admin_cert_pem);
    }

    #[test]
    fn san_change_rotates_server_only() {
        let d = tempfile::tempdir().unwrap();
        let a = ensure(d.path(), "node1", &[]).unwrap();
        let b = ensure(d.path(), "node1", &["api.example.org".to_string()]).unwrap();
        assert_eq!(a.ca_cert_pem, b.ca_cert_pem);
        assert_eq!(a.admin_cert_pem, b.admin_cert_pem);
        assert_ne!(a.server_cert_pem, b.server_cert_pem);
        let c = ensure(d.path(), "node1", &["api.example.org".to_string()]).unwrap();
        assert_eq!(b.server_cert_pem, c.server_cert_pem);
    }

    #[test]
    fn near_expiry_rotates() {
        let d = tempfile::tempdir().unwrap();
        let a = ensure(d.path(), "node1", &[]).unwrap();
        let now = now_unix() + 340 * DAY;
        let b = ensure_at(d.path(), "node1", &[], now).unwrap();
        assert_eq!(a.ca_cert_pem, b.ca_cert_pem);
        assert_ne!(a.server_cert_pem, b.server_cert_pem);
        assert_ne!(a.admin_cert_pem, b.admin_cert_pem);
    }

    #[test]
    fn debug_hides_keys() {
        let d = tempfile::tempdir().unwrap();
        let p = ensure(d.path(), "node1", &[]).unwrap();
        assert!(!format!("{p:?}").contains("PRIVATE"));
    }
}
