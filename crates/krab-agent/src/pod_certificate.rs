use crate::client::Client;
use krab_controllers::kubelet::{
    PodCertificateFuture, PodCertificateMounter,
    spec::{VolSrc, uid_ok},
};
use krab_controllers::util::{name, now_secs, ns, parse_rfc3339, s, uid};
use krab_runtime::policy::{dns_label, rel_path_ok};
use krab_runtime::subpath::POD_CERTIFICATES;
use ring::rand::{SecureRandom, SystemRandom};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const API: &str = "certificates.k8s.io/v1";
const PENDING: &str = "waiting for PodCertificateRequest issuance";

struct Request {
    body: Value,
    private_key: String,
    uid: Option<String>,
    next_poll: Instant,
}

#[derive(Default)]
struct Projection {
    request: Option<Request>,
    mounted: Option<Mounted>,
}

struct Mounted {
    path: PathBuf,
    refresh_at: i64,
    expires_at: i64,
}

impl Mounted {
    fn available(&self, before: i64) -> bool {
        now_secs() < before && krab_runtime::subpath::tmpfs_mounted(&self.path)
    }

    fn source(&self) -> VolSrc {
        VolSrc::ReadOnly(self.path.to_string_lossy().into_owned())
    }
}

pub struct Mounter {
    client: Arc<Client>,
    root: PathBuf,
    node: String,
    node_uid: String,
    volumes: HashMap<String, Projection>,
}

impl Mounter {
    pub fn new(client: Arc<Client>, root: PathBuf, node: String, node_uid: String) -> Self {
        Self {
            client,
            root,
            node,
            node_uid,
            volumes: HashMap::new(),
        }
    }

    async fn request(&self, pod: &Value, source: &Value) -> Result<Request, String> {
        let sa = s(pod, "/spec/serviceAccountName");
        let sa = if sa.is_empty() { "default" } else { sa };
        if !sa.split('.').all(dns_label) || sa.len() > 253 {
            return Err("invalid PodCertificate service account name".into());
        }
        let sa_path = format!("/api/v1/namespaces/{}/serviceaccounts/{sa}", ns(pod));
        let (code, account) = self
            .client
            .get(&sa_path)
            .await
            .map_err(|_| "could not read PodCertificate service account")?;
        if code != 200
            || name(&account) != sa
            || ns(&account) != ns(pod)
            || uid(&account).is_empty()
        {
            return Err(format!(
                "could not resolve PodCertificate service account (HTTP {code})"
            ));
        }
        let (private_key, csr) = krab_tls::csr::pod_certificate_request()
            .map_err(|_| "could not generate PodCertificate key and CSR")?;
        let mut random = [0; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| "could not generate PodCertificateRequest name")?;
        let mut body = json!({
            "apiVersion": API,
            "kind": "PodCertificateRequest",
            "metadata": {
                "namespace": ns(pod),
                "name": format!("req-{:032x}", u128::from_be_bytes(random)),
                "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": name(pod), "uid": uid(pod)}],
            },
            "spec": {
                "podName": name(pod),
                "podUID": uid(pod),
                "nodeName": self.node,
                "nodeUID": self.node_uid,
                "serviceAccountName": sa,
                "serviceAccountUID": uid(&account),
                "signerName": source["signerName"],
                "stubPKCS10Request": krab_tls::b64::encode_std(&csr),
            }
        });
        if !source["maxExpirationSeconds"].is_null() {
            body["spec"]["maxExpirationSeconds"] = source["maxExpirationSeconds"].clone();
        }
        if source["userAnnotations"]
            .as_object()
            .is_some_and(|map| !map.is_empty())
        {
            body["spec"]["unverifiedUserAnnotations"] = source["userAnnotations"].clone();
        }
        Ok(Request {
            body,
            private_key,
            uid: None,
            next_poll: Instant::now(),
        })
    }

    async fn prepare(&mut self, pod: &Value, volume: &Value) -> Result<VolSrc, String> {
        let volume_name = s(volume, "/name");
        let (source, rel) = bundle_source(volume)?;
        let settings = BundleMode::for_pod(pod, volume)?;
        if !uid_ok(uid(pod))
            || !dns_label(volume_name)
            || !dns_label(ns(pod))
            || self.node_uid.is_empty()
            || s(pod, "/spec/nodeName") != self.node
            || pod["metadata"]["annotations"]["kubernetes.io/config.mirror"].is_string()
            || pod["metadata"]["annotations"]["kubernetes.io/config.source"] == "file"
        {
            return Err("invalid PodCertificate volume or pod identity".into());
        }
        let current = self
            .volumes
            .get(volume_name)
            .and_then(|state| state.mounted.as_ref());
        if let Some(current) = current.filter(|m| m.available(m.refresh_at)) {
            return Ok(current.source());
        }
        let result = self.renew(pod, volume_name, source, rel, settings).await;
        if result.is_err()
            && let Some(current) = self
                .volumes
                .get(volume_name)
                .and_then(|state| state.mounted.as_ref())
            && current.available(current.expires_at)
        {
            return Ok(current.source());
        }
        result
    }

    async fn renew(
        &mut self,
        pod: &Value,
        volume_name: &str,
        source: &Value,
        relative_path: &str,
        settings: BundleMode,
    ) -> Result<VolSrc, String> {
        if self
            .volumes
            .get(volume_name)
            .is_none_or(|state| state.request.is_none())
        {
            let request = self.request(pod, source).await?;
            self.volumes
                .entry(volume_name.to_string())
                .or_default()
                .request = Some(request);
        }
        let state = self.volumes.get_mut(volume_name).expect("volume inserted");
        let request = state.request.as_mut().expect("request inserted");
        let Some(response) = request.poll(&self.client).await? else {
            state.request = None;
            return Err("PodCertificateRequest disappeared; retrying issuance".into());
        };
        let issued = issued_chain(&response, &request.private_key)?;
        let path = mount_dir(&self.root, uid(pod), volume_name)
            .map_err(|e| format!("could not prepare private PodCertificate mount: {e}"))?;
        publish_bundle(
            &path,
            relative_path,
            &request.private_key,
            &issued.pem,
            settings,
        )
        .map_err(|e| format!("could not publish private PodCertificate bundle: {e}"))?;
        let mounted = Mounted {
            path,
            refresh_at: issued.refresh_at,
            expires_at: issued.expires_at,
        };
        let source = mounted.source();
        state.request = None;
        state.mounted = Some(mounted);
        Ok(source)
    }
}

impl PodCertificateMounter for Mounter {
    fn mount<'a>(&'a mut self, pod: &'a Value, volume: &'a Value) -> PodCertificateFuture<'a> {
        Box::pin(self.prepare(pod, volume))
    }
}

impl Request {
    async fn poll(&mut self, client: &Client) -> Result<Option<Value>, String> {
        if Instant::now() < self.next_poll {
            return Err(PENDING.into());
        }
        self.next_poll = Instant::now() + Duration::from_secs(2);
        let list = format!(
            "/apis/{API}/namespaces/{}/podcertificaterequests",
            ns(&self.body)
        );
        let path = format!("{list}/{}", name(&self.body));
        let (code, response) = if self.uid.is_some() {
            client.get(&path).await
        } else {
            match client.post(&list, &self.body).await {
                Ok((409, _)) => client.get(&path).await,
                other => other,
            }
        }
        .map_err(|_| "PodCertificateRequest API is unavailable")?;
        if code == 404 && self.uid.is_some() {
            return Ok(None);
        }
        if code != 200 && code != 201 {
            return Err(format!("PodCertificateRequest API returned HTTP {code}"));
        }
        let identity_matches = name(&response) == name(&self.body)
            && ns(&response) == ns(&self.body)
            && !uid(&response).is_empty()
            && self.uid.as_deref().is_none_or(|u| uid(&response) == u)
            && self.body["spec"].as_object().is_some_and(|spec| {
                spec.iter()
                    .all(|(field, value)| response["spec"][field] == *value)
            });
        if !identity_matches {
            return Err("PodCertificateRequest identity changed".into());
        }
        self.uid.get_or_insert_with(|| uid(&response).to_string());
        Ok(Some(response))
    }
}

fn bundle_source(volume: &Value) -> Result<(&Value, &str), String> {
    let source = match volume["projected"]["sources"].as_array().map(Vec::as_slice) {
        Some([source]) if source["podCertificate"].is_object() => &source["podCertificate"],
        _ => return Err("mixed PodCertificate projections are unsupported".into()),
    };
    if source["keyType"] != "ECDSAP256" {
        return Err("only ECDSAP256 PodCertificate keys are supported".into());
    }
    let path = s(source, "/credentialBundlePath");
    if !rel_path_ok(path)
        || path.split('/').any(|part| part.starts_with(".."))
        || !s(source, "/keyPath").is_empty()
        || !s(source, "/certificateChainPath").is_empty()
    {
        return Err(
            "PodCertificate requires a valid credentialBundlePath; separate files are unsupported"
                .into(),
        );
    }
    Ok((source, path))
}

#[derive(Debug)]
struct Issued {
    pem: String,
    refresh_at: i64,
    expires_at: i64,
}

fn issued_chain(response: &Value, private_key: &str) -> Result<Issued, String> {
    let status = &response["status"];
    let mut issued = false;
    for condition in status["conditions"].as_array().into_iter().flatten() {
        if condition["status"] != "True" {
            continue;
        }
        match s(condition, "/type") {
            "Denied" => return Err("PodCertificateRequest was denied".into()),
            "Failed" => return Err("PodCertificateRequest issuance failed".into()),
            "Issued" => issued = true,
            _ => {}
        }
    }
    if !issued {
        return Err(PENDING.into());
    }
    let now = now_secs();
    let timestamp = |field: &str| status[field].as_str().and_then(parse_rfc3339);
    let Some((_, refresh_at, expires_at)) = timestamp("notBefore")
        .zip(timestamp("beginRefreshAt"))
        .zip(timestamp("notAfter"))
        .map(|((start, refresh), expires)| (start, refresh, expires))
        .filter(|&(start, refresh, expires)| {
            start <= now && now < expires && start <= refresh && refresh < expires
        })
    else {
        return Err("PodCertificateRequest certificate is outside its validity interval".into());
    };
    let chain = CertificateDer::pem_slice_iter(s(status, "/certificateChain").as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "PodCertificateRequest returned invalid certificate PEM")?;
    let key = PrivateKeyDer::from_pem_slice(private_key.as_bytes())
        .map_err(|_| "invalid local PodCertificate private key")?;
    rustls::sign::CertifiedKey::from_der(
        chain.clone(),
        key,
        &rustls::crypto::ring::default_provider(),
    )
    .map_err(|_| "PodCertificateRequest certificate does not match the local key")?;
    let mut pem = String::new();
    for cert in chain {
        pem.push_str("-----BEGIN CERTIFICATE-----\n");
        let encoded = krab_tls::b64::encode_std(cert.as_ref());
        for line in encoded.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");
    }
    Ok(Issued {
        pem,
        refresh_at,
        expires_at,
    })
}

struct BundleMode {
    uid: Option<u32>,
    gid: Option<u32>,
    mode: u32,
}

impl BundleMode {
    fn for_pod(pod: &Value, volume: &Value) -> Result<Self, String> {
        let projection = &volume["projected"];
        if !projection["defaultUser"].is_null()
            || !projection["sources"][0]["podCertificate"]["user"].is_null()
        {
            return Err("PodCertificate projection user fields are unsupported".into());
        }
        let pod_user = pod["spec"]["securityContext"]["runAsUser"].as_u64();
        let mut users = ["containers", "initContainers", "ephemeralContainers"]
            .iter()
            .flat_map(|field| pod["spec"][field].as_array().into_iter().flatten())
            .map(|c| c["securityContext"]["runAsUser"].as_u64().or(pod_user));
        let uid = users
            .next()
            .flatten()
            .filter(|&first| users.all(|u| u == Some(first)))
            .and_then(|u| u32::try_from(u).ok());
        let gid = pod["spec"]["securityContext"]["fsGroup"]
            .as_u64()
            .and_then(|g| u32::try_from(g).ok());
        let mode = if gid.is_some() {
            0o640
        } else if uid.is_some() {
            0o600
        } else {
            projection["defaultMode"].as_u64().unwrap_or(0o644) as u32 & 0o777
        };
        Ok(Self { uid, gid, mode })
    }
}

fn real_dir(path: &Path, mode: u32) -> io::Result<()> {
    match DirBuilder::new().mode(mode).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(io::Error::other(
                    "projection directory is not a real directory",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

fn mount_dir(root: &Path, pod_uid: &str, volume: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let pod = root.join(pod_uid);
    real_dir(&pod, 0o755)?;
    let private = pod.join(POD_CERTIFICATES);
    real_dir(&private, 0o700)?;
    fs::set_permissions(&private, Permissions::from_mode(0o700))?;
    let target = private.join(volume);
    real_dir(&target, 0o700)?;
    let mount = krab_runtime::subpath::ensure_tmpfs(&target, Some(2 << 20), Some(0))?;
    fs::set_permissions(&mount, Permissions::from_mode(0o755))?;
    Ok(mount)
}

fn publish_bundle(
    dir: &Path,
    rel: &str,
    key: &str,
    chain: &str,
    mode: BundleMode,
) -> io::Result<()> {
    let mut parent = dir.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            let target = parent.join(part);
            let staging = parent.join("..krab-bundle");
            let _ = fs::remove_file(&staging);
            let result = (|| {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&staging)?;
                file.write_all(key.as_bytes())?;
                file.write_all(chain.as_bytes())?;
                if mode.uid.is_some() || mode.gid.is_some() {
                    std::os::unix::fs::fchown(&file, mode.uid, mode.gid)?;
                }
                file.set_permissions(Permissions::from_mode(mode.mode))?;
                fs::rename(&staging, target)
            })();
            if result.is_err() {
                let _ = fs::remove_file(&staging);
            }
            return result;
        }
        parent.push(part);
        real_dir(&parent, 0o755)?;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "empty bundle path",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use krab_controllers::util::rfc3339;

    #[test]
    fn only_issued_matching_credentials_can_be_published() {
        let (certificate, key) = krab_tls::csr::self_signed_serving("n1", &["n1".into()]).unwrap();
        let now = now_secs();
        let mut response = json!({"status": {
            "certificateChain": format!("ignored text\n{certificate}"),
            "notBefore": rfc3339(now - 60),
            "beginRefreshAt": rfc3339(now + 30),
            "notAfter": rfc3339(now + 60)
        }});
        assert_eq!(issued_chain(&response, &key).unwrap_err(), PENDING);
        response["status"]["conditions"] = json!([{"type": "Issued", "status": "True"}]);
        let issued = issued_chain(&response, &key).unwrap();
        assert_eq!(issued.pem, certificate);
        assert_eq!((issued.refresh_at, issued.expires_at), (now + 30, now + 60));
        let (unrelated_key, _) = krab_tls::csr::pod_certificate_request().unwrap();
        assert!(issued_chain(&response, &unrelated_key).is_err());
        response["status"]["notAfter"] = json!(rfc3339(now - 1));
        assert!(issued_chain(&response, &key).is_err());
    }

    #[test]
    fn publishes_one_bundle_and_rejects_symlinked_parent() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join("link")).unwrap();
        let mode = || BundleMode {
            uid: None,
            gid: None,
            mode: 0o600,
        };
        assert!(publish_bundle(dir.path(), "link/key", "key", "chain", mode()).is_err());
        assert!(!external.path().join("key").exists());

        publish_bundle(dir.path(), "nested/bundle", "key", "chain", mode()).unwrap();
        let bundle = dir.path().join("nested/bundle");
        assert_eq!(fs::read_to_string(&bundle).unwrap(), "keychain");
        assert_eq!(
            fs::metadata(bundle).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(dir.path().join("nested")).unwrap().count(), 1);
    }

    #[test]
    fn rejects_unimplemented_projection_shapes_before_issuing() {
        let mut volume = json!({"projected":{"sources":[{
            "podCertificate":{"keyType":"ECDSAP256","credentialBundlePath":"tls/credential.pem"}
        }]}});
        assert_eq!(bundle_source(&volume).unwrap().1, "tls/credential.pem");
        volume["projected"]["sources"][0]["podCertificate"]["credentialBundlePath"] =
            json!("../credential.pem");
        assert!(bundle_source(&volume).is_err());
        volume["projected"]["sources"][0]["podCertificate"]["credentialBundlePath"] =
            json!("credential.pem");
        volume["projected"]["sources"]
            .as_array_mut()
            .unwrap()
            .push(json!({"clusterTrustBundle":{}}));
        assert!(bundle_source(&volume).is_err());
    }
}
