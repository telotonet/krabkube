use crate::client::Client;
use crate::yaml;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use krab_controllers::util::{base64_decode, rand_u64, s};
use krab_tls::{b64, csr, der};
use ring::{digest, hmac};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const CSR_PATH: &str = "/apis/certificates.k8s.io/v1/certificatesigningrequests";
const ROTATE_CHECK: Duration = Duration::from_secs(600);

pub struct JoinOpts {
    pub server: String,
    pub token: String,
    pub ca_hash: String,
    pub node_name: String,
    pub dir: PathBuf,
}

#[derive(Debug)]
struct Capture {
    chain: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut c = self.chain.lock().unwrap_or_else(|e| e.into_inner());
        c.push(end_entity.as_ref().to_vec());
        c.extend(intermediates.iter().map(|i| i.as_ref().to_vec()));
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn parse_server(url: &str) -> Result<(String, u16), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("--server must be an https:// URL")?
        .trim_end_matches('/');
    if rest.contains('/') {
        return Err("--server must not contain a path".into());
    }
    match rest.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => Ok((
            h.trim_matches(['[', ']']).to_string(),
            p.parse::<u16>().map_err(|_| "bad port in --server")?,
        )),
        _ => Ok((rest.to_string(), 443)),
    }
}

pub fn token_parts(token: &str) -> Result<(&str, &str), String> {
    let (id, secret) = token
        .split_once('.')
        .ok_or("bootstrap token must be ID.SECRET")?;
    let ok = |v: &str, n: usize| {
        v.len() == n
            && v.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    if ok(id, 6) && ok(secret, 16) {
        Ok((id, secret))
    } else {
        Err("bootstrap token must match [a-z0-9]{6}.[a-z0-9]{16}".into())
    }
}

pub fn parse_hash(h: &str) -> Result<String, String> {
    let hex = h
        .strip_prefix("sha256:")
        .ok_or("--ca-hash must start with sha256:")?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(hex.to_ascii_lowercase())
    } else {
        Err("--ca-hash must be sha256: followed by 64 hex digits".into())
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn spki_hash(cert_der: &[u8]) -> Option<String> {
    let spki = der::spki(cert_der)?;
    Some(hex(digest::digest(&digest::SHA256, &spki).as_ref()))
}

fn url_encode(data: &[u8]) -> String {
    b64::encode_std(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn url_decode(s: &str) -> Option<Vec<u8>> {
    let mut t = s.replace('-', "+").replace('_', "/");
    while !t.len().is_multiple_of(4) {
        t.push('=');
    }
    base64_decode(&t)
}

pub fn verify_jws(secret: &str, payload: &str, jws: &str) -> bool {
    let Some((header, sig)) = jws.split_once("..") else {
        return false;
    };
    let Some(sig) = url_decode(sig) else {
        return false;
    };
    let input = format!("{header}.{}", url_encode(payload.as_bytes()));
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
        input.as_bytes(),
        &sig,
    )
    .is_ok()
}

fn pem_of(der: &[u8]) -> String {
    let body = b64::encode_std(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in body.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

async fn insecure_get(
    host: &str,
    port: u16,
    path: &str,
) -> Result<(u16, Bytes, Vec<Vec<u8>>), String> {
    let chain = Arc::new(Mutex::new(Vec::new()));
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Capture {
            chain: chain.clone(),
        }))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let tcp = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect((host, port)))
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let tls = TlsConnector::from(Arc::new(cfg))
        .connect(name, tcp)
        .await
        .map_err(|e| e.to_string())?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .uri(path)
        .header("host", format!("{host}:{port}"))
        .header("accept", "application/json")
        .body(Full::new(Bytes::new()))
        .map_err(|e| e.to_string())?;
    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    let c = chain.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok((status, body.slice(..body.len().min(1 << 20)), c))
}

fn pick_ca(pems: &[u8], want: &str) -> Option<String> {
    CertificateDer::pem_slice_iter(pems)
        .filter_map(Result::ok)
        .find(|c| spki_hash(c.as_ref()).as_deref() == Some(want))
        .map(|c| pem_of(c.as_ref()))
}

pub async fn discover(
    host: &str,
    port: u16,
    token: &str,
    want_hash: &str,
) -> Result<String, String> {
    let (id, secret) = token_parts(token)?;
    let (code, body, chain) = insecure_get(
        host,
        port,
        "/api/v1/namespaces/kube-public/configmaps/cluster-info",
    )
    .await?;
    if code == 200 {
        let cm: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let kubeconfig = s(&cm, "/data/kubeconfig");
        if kubeconfig.is_empty() {
            return Err("cluster-info has no kubeconfig".into());
        }
        let jws = s(&cm, &format!("/data/jws-kubeconfig-{id}"));
        if !jws.is_empty() && !verify_jws(secret, kubeconfig, jws) {
            return Err("cluster-info signature does not match the bootstrap token".into());
        }
        let cfg = yaml::parse(kubeconfig);
        let ca = cfg["clusters"][0]["cluster"]["certificate-authority-data"]
            .as_str()
            .and_then(base64_decode)
            .ok_or("cluster-info has no certificate-authority-data")?;
        return pick_ca(&ca, want_hash)
            .ok_or_else(|| "no CA in cluster-info matches --ca-hash".to_string());
    }
    for der in &chain {
        if spki_hash(der).as_deref() == Some(want_hash) {
            return Ok(pem_of(der));
        }
    }
    Err(format!(
        "cluster-info unavailable (HTTP {code}) and no certificate in the server chain matches --ca-hash"
    ))
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    crate::kubelet_api::write_private(path, data).map_err(|e| format!("{}: {e}", path.display()))
}

fn remove_bootstrap(path: &Path) -> Option<String> {
    match std::fs::remove_file(path) {
        Ok(()) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(format!(
            "krab: {} did not go away after the certificate was issued: {e}; while the bootstrap token is still valid a reader of this file can request a client certificate, so delete the file by hand",
            path.display()
        )),
    }
}

fn kubeconfig_text(server: &str, ca: &str, user: &str) -> String {
    format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: krab\n  cluster:\n    server: {server}\n    certificate-authority-data: {}\ncontexts:\n- name: krab\n  context:\n    cluster: krab\n    user: node\ncurrent-context: krab\nusers:\n- name: node\n  user:\n{user}",
        b64::encode_std(ca.as_bytes())
    )
}

pub async fn request_client_cert(c: &Client, node: &str) -> Result<(String, String), String> {
    let req = csr::client_request(node).map_err(|e| e.to_string())?;
    let name = format!("csr-krab-client-{node}-{:08x}", rand_u64() as u32);
    let body = json!({
        "apiVersion": "certificates.k8s.io/v1",
        "kind": "CertificateSigningRequest",
        "metadata": {"name": name},
        "spec": {
            "request": b64::encode_std(req.csr_pem.as_bytes()),
            "signerName": "kubernetes.io/kube-apiserver-client-kubelet",
            "usages": ["digital signature", "key encipherment", "client auth"]
        }
    });
    let (code, out) = c.post(CSR_PATH, &body).await.map_err(|e| e.to_string())?;
    if !matches!(code, 200 | 201) {
        return Err(format!("create CSR: HTTP {code} {}", s(&out, "/message")));
    }
    let path = format!("{CSR_PATH}/{name}");
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let Ok((200, csr)) = c.get(&path).await else {
            continue;
        };
        let cert = s(&csr, "/status/certificate");
        if !cert.is_empty() {
            let pem = base64_decode(cert)
                .and_then(|b| String::from_utf8(b).ok())
                .ok_or("CSR certificate is not valid PEM")?;
            let expected = format!("system:node:{node}");
            let subject = CertificateDer::pem_slice_iter(pem.as_bytes())
                .next()
                .and_then(Result::ok)
                .and_then(|c| der::subject_cn_o(c.as_ref()));
            if subject.as_ref().is_some_and(|(cn, _)| cn == &expected) {
                return Ok((req.key_pem, pem));
            }
            let got = subject.map_or_else(
                || "a certificate with no parseable subject".to_string(),
                |(cn, _)| format!("subject {cn}"),
            );
            return Err(format!("CSR was signed for {got}, this node is {expected}"));
        }
        let failed = csr["status"]["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|x| matches!(s(x, "/type"), "Denied" | "Failed"));
        if let Some(f) = failed {
            return Err(format!("CSR {}: {}", s(f, "/type"), s(f, "/message")));
        }
    }
    Err("CSR was not approved within 5 minutes".into())
}

fn install(dir: &Path, key: &str, cert: &str) -> Result<(), String> {
    let pki = dir.join("pki");
    std::fs::create_dir_all(&pki).map_err(|e| e.to_string())?;
    write_private(&pki.join("client.key"), key.as_bytes())?;
    write_private(&pki.join("client.crt"), cert.as_bytes())
}

fn write_final(dir: &Path, server: &str, ca: &str) -> Result<PathBuf, String> {
    let pki = dir.join("pki");
    let user = format!(
        "    client-certificate: {}\n    client-key: {}\n",
        pki.join("client.crt").display(),
        pki.join("client.key").display()
    );
    let path = dir.join("kubeconfig");
    write_private(&path, kubeconfig_text(server, ca, &user).as_bytes())?;
    Ok(path)
}

fn cert_valid(dir: &Path, node: &str) -> bool {
    let Ok(pem) = std::fs::read(dir.join("pki").join("client.crt")) else {
        return false;
    };
    let Some(Ok(c)) = CertificateDer::pem_slice_iter(&pem).next() else {
        return false;
    };
    let ok_subject =
        der::subject_cn_o(c.as_ref()).is_some_and(|(cn, _)| cn == format!("system:node:{node}"));
    ok_subject && der::validity(c.as_ref()).is_some_and(|(_, na)| na > now_secs())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn existing(dir: &Path, node: &str) -> Option<PathBuf> {
    let kubeconfig = dir.join("kubeconfig");
    (kubeconfig.exists() && cert_valid(dir, node)).then_some(kubeconfig)
}

pub async fn join(o: &JoinOpts) -> Result<PathBuf, String> {
    if let Some(kubeconfig) = existing(&o.dir, &o.node_name) {
        return Ok(kubeconfig);
    }
    let (host, port) = parse_server(&o.server)?;
    let want = parse_hash(&o.ca_hash)?;
    token_parts(&o.token)?;
    std::fs::create_dir_all(&o.dir).map_err(|e| e.to_string())?;
    let ca = discover(&host, port, &o.token, &want).await?;
    let token_file = o.dir.join("bootstrap-token");
    write_private(&token_file, o.token.as_bytes())?;
    let user = format!("    tokenFile: {}\n", token_file.display());
    let boot = o.dir.join("bootstrap-kubeconfig");
    write_private(&boot, kubeconfig_text(&o.server, &ca, &user).as_bytes())?;
    let path = async {
        let client = Client::from_kubeconfig(&boot)?;
        let (key, cert) = request_client_cert(&client, &o.node_name).await?;
        install(&o.dir, &key, &cert)?;
        write_final(&o.dir, &o.server, &ca)
    }
    .await;
    for artifact in [&token_file, &boot] {
        if let Some(warning) = remove_bootstrap(artifact) {
            eprintln!("{warning}");
        }
    }
    path
}

pub fn rotation_wait(nb: i64, na: i64, now: i64) -> Option<Duration> {
    let due = nb + (na - nb) * 8 / 10;
    if now >= due {
        None
    } else {
        Some(Duration::from_secs(
            ((due - now) as u64 + 1).min(ROTATE_CHECK.as_secs()),
        ))
    }
}

pub async fn rotate_loop(kubeconfig: PathBuf, node: String, dir: PathBuf) {
    loop {
        let validity = std::fs::read(dir.join("pki").join("client.crt"))
            .ok()
            .and_then(|pem| {
                CertificateDer::pem_slice_iter(&pem)
                    .next()
                    .and_then(Result::ok)
                    .and_then(|c| der::validity(c.as_ref()))
            });
        if let Some((nb, na)) = validity
            && let Some(wait) = rotation_wait(nb, na, now_secs())
        {
            tokio::time::sleep(wait).await;
            continue;
        }
        if validity.is_some() {
            match Client::from_kubeconfig(&kubeconfig) {
                Ok(client) => match request_client_cert(&client, &node).await {
                    Ok((key, cert)) => {
                        let text = std::fs::read_to_string(&kubeconfig).unwrap_or_default();
                        if install(&dir, &key, &cert).is_ok()
                            && write_private(&kubeconfig, text.as_bytes()).is_ok()
                        {
                            eprintln!("krab-agent: client certificate rotated");
                            continue;
                        }
                    }
                    Err(e) => eprintln!("krab-agent: rotate: {e}"),
                },
                Err(e) => eprintln!("krab-agent: rotate: {e}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_cleanup_reports_artifacts_that_stayed_on_disk() {
        let d = tempfile::tempdir().unwrap();
        let issued = d.path().join("bootstrap-token");
        write_private(&issued, b"abcdef.0123456789abcdef").unwrap();
        assert_eq!(remove_bootstrap(&issued), None);
        assert!(!issued.exists());
        assert_eq!(remove_bootstrap(&issued), None);
        let stuck = d.path().join("bootstrap-kubeconfig");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("held"), b"x").unwrap();
        let warning = remove_bootstrap(&stuck).unwrap();
        assert!(warning.contains(&stuck.display().to_string()));
        assert!(warning.contains("delete the file by hand"));
        assert!(stuck.exists());
    }

    #[test]
    fn parses_inputs() {
        assert_eq!(
            parse_server("https://10.0.0.1:6443").unwrap(),
            ("10.0.0.1".into(), 6443)
        );
        assert_eq!(
            parse_server("https://k8s.example.com").unwrap(),
            ("k8s.example.com".into(), 443)
        );
        assert!(parse_server("http://x:1").is_err());
        assert!(parse_server("https://x:1/path").is_err());
        assert!(token_parts("abcdef.0123456789abcdef").is_ok());
        assert!(token_parts("ABCDEF.0123456789abcdef").is_err());
        assert!(token_parts("abcdef").is_err());
        let h = format!("sha256:{}", "AB".repeat(32));
        assert_eq!(parse_hash(&h).unwrap(), "ab".repeat(32));
        assert!(parse_hash("sha256:zz").is_err());
        assert!(parse_hash(&"ab".repeat(32)).is_err());
    }

    #[test]
    fn rotation_waits_until_eighty_percent_of_lifetime() {
        assert_eq!(rotation_wait(0, 1000, 0), Some(Duration::from_secs(600)));
        assert_eq!(rotation_wait(0, 1000, 790), Some(Duration::from_secs(11)));
        assert_eq!(rotation_wait(0, 1000, 800), None);
        assert_eq!(rotation_wait(0, 1000, 5000), None);
    }

    #[test]
    fn jws_roundtrip() {
        let payload = "apiVersion: v1\nkind: Config\n";
        let header = url_encode(br#"{"alg":"HS256","kid":"abcdef"}"#);
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"0123456789abcdef");
        let sig = hmac::sign(
            &key,
            format!("{header}.{}", url_encode(payload.as_bytes())).as_bytes(),
        );
        let jws = format!("{header}..{}", url_encode(sig.as_ref()));
        assert!(verify_jws("0123456789abcdef", payload, &jws));
        assert!(!verify_jws("0123456789abcdee", payload, &jws));
        assert!(!verify_jws("0123456789abcdef", "tampered", &jws));
        assert!(!verify_jws("0123456789abcdef", payload, "garbage"));
    }

    #[test]
    fn hashes_a_real_ca_and_picks_it() {
        let d = tempfile::tempdir().unwrap();
        let p = krab_tls::pki::ensure(d.path(), "n1", &[]).unwrap();
        let ders = CertificateDer::pem_slice_iter(p.ca_cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let h = spki_hash(ders[0].as_ref()).unwrap();
        assert_eq!(h.len(), 64);
        let picked = pick_ca(p.ca_cert_pem.as_bytes(), &h).unwrap();
        assert!(picked.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(pick_ca(p.ca_cert_pem.as_bytes(), &"0".repeat(64)).is_none());
        assert!(
            kubeconfig_text("https://x:1", &picked, "    tokenFile: /t\n")
                .contains("tokenFile: /t")
        );
    }

    #[test]
    fn ca_hash_accepts_the_kubeadm_print_join_command_pin() {
        // Operators paste the --discovery-token-ca-cert-hash value from
        // `kubeadm token create --print-join-command` into --ca-hash. kubeadm
        // pins the SHA-256 of the DER-encoded Subject Public Key Info
        // (cmd/kubeadm/app/util/pubkeypin, RFC 7469), not of the whole
        // certificate. Both digests below come from the openssl commands in the
        // kubeadm join docs, run independently against this fixture.
        let pem = "-----BEGIN CERTIFICATE-----
MIIDIzCCAgugAwIBAgIUF+6/ZgDY6akAH5PEfF3t0nmRUb0wDQYJKoZIhvcNAQEL
BQAwIDEeMBwGA1UEAwwVa3JhYiBqb2luIHBpbiB0ZXN0IENBMCAXDTI2MTIxNzE0
MjE0N1oYDzIxMjYxMTIzMTQyMTQ3WjAgMR4wHAYDVQQDDBVrcmFiIGpvaW4gcGlu
IHRlc3QgQ0EwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQC90W+H9R9G
Nu9WxXayT8NDOPv7ma4T3oS87mX6MZLIddGCFW5wQxx0OKGeR+ZjrCfAg4NwF9XV
EDFnKLPX4ngxlhAcCK77MH8UPYvLuq1XYVneIQcQun+mvk5HAehxN/Fz9VNhDKS8
y52Yzg7Z7wmxFoKo5UWxlltHy0Kq7lFl6u7g1Rp51kEhxxobtSVsWa10lXPvPN0t
4LSIyb+AFZOFDbE/cgpfWy9usPCLvO13RQBt+0jYopxm3mr7YshmKfmgvTTiEI3j
X64HVtb2Ebx+gn2T+3HqT9O+dNBGMXWZfeH9gRp7JHZKhpo37DK9Qo3wRdhibFmq
EX5bgTa19RK5AgMBAAGjUzBRMB0GA1UdDgQWBBTIC1zQebrzVkl2+hStLZXvk8uE
fzAfBgNVHSMEGDAWgBTIC1zQebrzVkl2+hStLZXvk8uEfzAPBgNVHRMBAf8EBTAD
AQH/MA0GCSqGSIb3DQEBCwUAA4IBAQBFiwv7eDQVAh10hfp+5Pimw7dqpi0i1vnp
7qmP9McTfYf8b1lgwjJV352U6cLovTY00hncbNaurzdK/IAQTgaYSyiUt15vipAC
YbCrUmTl90z+//tAClaKf3Mp/g+iC0Y/cKsG9gxZUvejUQAky53jNezy3C6e7sZC
Pupj9BxnpjNmyl0t4hA9RFOO6nPkkJfGD7mllncQ2YAmdSItUTmj6nXlizdDKivy
MMs+yUzTDQVwZtSgISTzI2IruLXlru34zQ1jJx7cBATybC1TmbSApFwJWe34uMms
Cj1MYSoLruF8QBB0pHWswnbkY4YvEpqDv0A9p9uaZASzGmgpJgXK
-----END CERTIFICATE-----
";
        let spki_pin = "cfc06e43c639063f8d86f0a95de47585c222bd55bea47fe968434d335138d8b7";
        let full_cert_pin = "e195bc14eaa070134634a733098f5d115ed42caf8e5259d5d1647a1139446cad";
        let ders = CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(spki_hash(ders[0].as_ref()).as_deref(), Some(spki_pin));
        let full = hex(digest::digest(&digest::SHA256, ders[0].as_ref()).as_ref());
        assert_eq!(full, full_cert_pin);
        assert_ne!(spki_pin, full);
        assert!(pick_ca(pem.as_bytes(), spki_pin).is_some());
        assert!(pick_ca(pem.as_bytes(), full_cert_pin).is_none());
    }

    fn signed_cert_for(node: &str) -> String {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, format!("system:node:{node}"));
        dn.push(rcgen::DnType::OrganizationName, "system:nodes");
        params.distinguished_name = dn;
        params.self_signed(&key).unwrap().pem()
    }

    async fn serve_subject_api(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        cert_pem: Arc<String>,
    ) {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acc, cert_pem) = (acceptor.clone(), cert_pem.clone());
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let io = TokioIo::new(tls);
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let cert_pem = cert_pem.clone();
                        async move {
                            use http_body_util::BodyExt;
                            let method = req.method().clone();
                            let path = req.uri().path().to_string();
                            let _ = req.into_body().collect().await;
                            let base = CSR_PATH;
                            let body = if method == hyper::Method::POST && path == base {
                                json!({})
                            } else if method == hyper::Method::GET
                                && path.starts_with(&format!("{base}/"))
                            {
                                json!({"status": {"certificate": b64::encode_std(cert_pem.as_bytes())}})
                            } else {
                                json!({"kind": "Status"})
                            };
                            let code = if path == base && method == hyper::Method::POST {
                                201
                            } else if body["status"]["certificate"].is_string() {
                                200
                            } else {
                                404
                            };
                            Ok::<_, std::io::Error>(
                                hyper::Response::builder()
                                    .status(code)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    async fn client_against_subject_api(cert_pem: String) -> (Client, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_subject_api(
            listener,
            krab_tls::tls::acceptor(&pki).unwrap(),
            Arc::new(cert_pem),
        ));
        std::fs::write(dir.path().join("ca-test.pem"), pki.ca_cert_pem.as_bytes()).unwrap();
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority: ca-test.pem\n    server: https://127.0.0.1:{port}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n"
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Client::from_kubeconfig(&dir.path().join("kc")).unwrap();
        (client, dir)
    }

    #[tokio::test]
    async fn a_certificate_signed_for_another_node_is_refused() {
        let (client, _dir) = client_against_subject_api(signed_cert_for("victim")).await;
        let e = request_client_cert(&client, "n1").await.unwrap_err();
        assert!(e.contains("system:node:victim"), "{e}");
        assert!(e.contains("system:node:n1"), "{e}");
    }

    #[tokio::test]
    async fn a_certificate_signed_for_this_node_is_accepted() {
        let pem = signed_cert_for("n1");
        let (client, _dir) = client_against_subject_api(pem.clone()).await;
        let (key, issued) = request_client_cert(&client, "n1").await.unwrap();
        assert!(key.contains("PRIVATE KEY"));
        assert_eq!(issued, pem);
    }
}
