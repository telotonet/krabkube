use std::path::Path;

use crate::{Error, Pki, b64, fsutil};

const USER: &str = "kubernetes-admin";

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn render(server_url: &str, pki: &Pki, cluster_name: &str) -> String {
    let ca = b64::encode_std(pki.ca_cert_pem.as_bytes());
    let cert = b64::encode_std(pki.admin_cert_pem.as_bytes());
    let key = b64::encode_std(pki.admin_key_pem.as_bytes());
    let context = quote(&format!("{USER}@{cluster_name}"));
    let cluster = quote(cluster_name);
    let server = quote(server_url);
    format!(
        "apiVersion: v1\n\
kind: Config\n\
clusters:\n\
- name: {cluster}\n  \
cluster:\n    \
server: {server}\n    \
certificate-authority-data: {ca}\n\
users:\n\
- name: {USER}\n  \
user:\n    \
client-certificate-data: {cert}\n    \
client-key-data: {key}\n\
contexts:\n\
- name: {context}\n  \
context:\n    \
cluster: {cluster}\n    \
user: {USER}\n\
current-context: {context}\n"
    )
}

pub fn write(path: &Path, kubeconfig: &str) -> Result<(), Error> {
    Ok(fsutil::write_private(path, kubeconfig.as_bytes())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pki;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn renders_and_writes_private() {
        let d = tempfile::tempdir().unwrap();
        let p = pki::ensure(d.path(), "node1", &[]).unwrap();
        let text = render("https://127.0.0.1:6443", &p, "krab");
        assert!(text.contains("server: \"https://127.0.0.1:6443\""));
        assert!(text.contains("current-context: \"kubernetes-admin@krab\""));
        assert!(text.contains(&format!(
            "certificate-authority-data: {}",
            b64::encode_std(p.ca_cert_pem.as_bytes())
        )));
        assert!(text.contains("client-key-data: "));
        let out = d.path().join("kubeconfig");
        write(&out, &text).unwrap();
        assert_eq!(
            std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), text);
    }

    #[test]
    fn quotes_hostile_names() {
        assert_eq!(quote("a\"b\nc"), "\"a\\\"b\\nc\"");
    }
}
