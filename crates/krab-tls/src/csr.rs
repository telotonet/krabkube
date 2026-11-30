use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};

use crate::Error;

pub struct ServingRequest {
    pub key_pem: String,
    pub csr_pem: String,
}

pub fn serving_request(node: &str, sans: &[String]) -> Result<ServingRequest, Error> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut p = CertificateParams::new(sans.to_vec())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("system:node:{node}"));
    dn.push(DnType::OrganizationName, "system:nodes");
    p.distinguished_name = dn;
    let csr = p.serialize_request(&key)?;
    Ok(ServingRequest {
        key_pem: key.serialize_pem(),
        csr_pem: csr.pem()?,
    })
}

pub fn client_request(node: &str) -> Result<ServingRequest, Error> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("system:node:{node}"));
    dn.push(DnType::OrganizationName, "system:nodes");
    p.distinguished_name = dn;
    let csr = p.serialize_request(&key)?;
    Ok(ServingRequest {
        key_pem: key.serialize_pem(),
        csr_pem: csr.pem()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_client_csr() {
        let r = client_request("n1").unwrap();
        assert!(r.csr_pem.contains("BEGIN CERTIFICATE REQUEST"));
    }

    #[test]
    fn builds_csr() {
        let r = serving_request("n1", &["10.0.0.5".into(), "n1".into()]).unwrap();
        assert!(r.csr_pem.contains("BEGIN CERTIFICATE REQUEST"));
        assert!(r.key_pem.contains("PRIVATE KEY"));
    }
}
