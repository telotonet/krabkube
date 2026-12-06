use crate::client::Client;
use crate::projected::Projector;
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
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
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
    terminal: Option<&'static str>,
    issued: Option<Issued>,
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
    projector: Arc<Projector>,
    root: PathBuf,
    node: String,
    node_uid: String,
    volumes: HashMap<String, Projection>,
}

impl Mounter {
    pub fn new(
        client: Arc<Client>,
        projector: Arc<Projector>,
        root: PathBuf,
        node: String,
        node_uid: String,
    ) -> Self {
        Self {
            client,
            projector,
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
        let random = nonce().map_err(|_| "could not generate PodCertificateRequest name")?;
        let mut body = json!({
            "apiVersion": API,
            "kind": "PodCertificateRequest",
            "metadata": {
                "namespace": ns(pod),
                "name": format!("req-{random}"),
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
            terminal: None,
            issued: None,
        })
    }

    async fn prepare(&mut self, pod: &Value, volume: &Value) -> Result<VolSrc, String> {
        let volume_name = s(volume, "/name");
        let sources = Sources::parse(volume)?;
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
        let renewal_error = if current.is_some_and(|m| m.available(m.refresh_at)) {
            None
        } else {
            match self.renew(pod, volume_name, &sources, settings).await {
                Ok(source) => return Ok(source),
                Err(error) => Some(error),
            }
        };
        let current = self
            .volumes
            .get(volume_name)
            .and_then(|state| state.mounted.as_ref())
            .filter(|m| m.available(m.expires_at))
            .ok_or_else(|| {
                renewal_error.unwrap_or_else(|| "PodCertificate mount disappeared".into())
            })?;
        if !sources.trust.is_empty() {
            sources
                .refresh_trust(&self.projector, &current.path, settings)
                .await?;
        }
        Ok(current.source())
    }

    async fn renew(
        &mut self,
        pod: &Value,
        volume_name: &str,
        sources: &Sources<'_>,
        settings: BundleMode,
    ) -> Result<VolSrc, String> {
        let state = self.volumes.entry(volume_name.to_string()).or_default();
        if state
            .request
            .as_ref()
            .and_then(|r| r.issued.as_ref())
            .is_some_and(|i| now_secs() >= i.expires_at)
        {
            state.request = None;
        }
        if state.request.is_none() {
            let request = self.request(pod, sources.certificate).await?;
            self.volumes
                .entry(volume_name.to_string())
                .or_default()
                .request = Some(request);
        }
        let state = self.volumes.get_mut(volume_name).expect("volume inserted");
        let request = state.request.as_mut().expect("request inserted");
        if request.issued.is_none() {
            let Some(response) = request.poll(&self.client).await? else {
                state.request = None;
                return Err("PodCertificateRequest disappeared; retrying issuance".into());
            };
            request.issued = Some(issued_chain(&response, &request.private_key)?);
        }
        let issued = request.issued.as_ref().expect("certificate validated");
        let trust = sources.fetch_trust(&self.projector).await?;
        if now_secs() >= issued.expires_at {
            state.request = None;
            return Err("PodCertificate expired before projection".into());
        }
        let path = mount_dir(&self.root, uid(pod), volume_name)
            .map_err(|e| format!("could not prepare private PodCertificate mount: {e}"))?;
        let credentials = [request.private_key.as_bytes(), issued.pem.as_bytes()];
        let published = if trust.is_empty() {
            publish_file(&path, sources.bundle_path, &credentials, settings)
        } else {
            publish_mixed(&path, sources.bundle_path, &credentials, &trust, settings)
        };
        published.map_err(|e| format!("could not publish private PodCertificate bundle: {e}"))?;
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
        if let Some(rejection) = self.terminal {
            return Err(rejection.into());
        }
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
        if let Some(rejection) = rejection(&response["status"]) {
            self.terminal = Some(rejection);
            self.private_key = String::new();
            return Err(rejection.into());
        }
        Ok(Some(response))
    }
}

fn true_conditions(status: &Value) -> impl Iterator<Item = &str> {
    status["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|condition| condition["status"] == "True")
        .map(|condition| s(condition, "/type"))
}

fn rejection(status: &Value) -> Option<&'static str> {
    true_conditions(status).find_map(|kind| match kind {
        "Denied" => Some("PodCertificateRequest was denied"),
        "Failed" => Some("PodCertificateRequest issuance failed"),
        _ => None,
    })
}

struct Sources<'a> {
    certificate: &'a Value,
    bundle_path: &'a str,
    trust: Vec<(&'a str, &'a Value)>,
}

impl<'a> Sources<'a> {
    fn parse(volume: &'a Value) -> Result<Self, String> {
        let sources = volume["projected"]["sources"]
            .as_array()
            .ok_or("missing projected sources")?;
        let mut cert = None;
        let mut trust = Vec::new();
        let mut paths = BTreeSet::new();
        for source in sources {
            if let Some(certificate) = source.get("podCertificate").filter(|c| c.is_object()) {
                if cert.is_some() {
                    return Err("only one PodCertificate per projected volume is supported".into());
                }
                if certificate["keyType"] != "ECDSAP256" {
                    return Err("only ECDSAP256 PodCertificate keys are supported".into());
                }
                if !s(certificate, "/keyPath").is_empty()
                    || !s(certificate, "/certificateChainPath").is_empty()
                {
                    return Err("PodCertificate requires credentialBundlePath; separate files are unsupported".into());
                }
                let path = s(certificate, "/credentialBundlePath");
                add_output_path(&mut paths, path)?;
                cert = Some((certificate, path));
            } else if let Some(bundle) = source.get("clusterTrustBundle").filter(|b| b.is_object())
            {
                let path = s(bundle, "/path");
                add_output_path(&mut paths, path)?;
                trust.push((path, bundle));
            } else {
                return Err(
                    "PodCertificate volumes can only include ClusterTrustBundle sources".into(),
                );
            }
        }
        let (certificate, bundle_path) = cert.ok_or("missing PodCertificate source")?;
        Ok(Self {
            certificate,
            bundle_path,
            trust,
        })
    }

    async fn fetch_trust(&self, projector: &Projector) -> Result<Vec<(&str, Vec<u8>)>, String> {
        let mut files = Vec::with_capacity(self.trust.len());
        for &(path, bundle) in &self.trust {
            let bytes = projector
                .cluster_trust_bundle(bundle)
                .await?
                .ok_or("ClusterTrustBundle source is not available yet")?;
            files.push((path, bytes));
        }
        Ok(files)
    }

    async fn refresh_trust(
        &self,
        projector: &Projector,
        dir: &Path,
        mode: BundleMode,
    ) -> Result<(), String> {
        let trust = self.fetch_trust(projector).await?;
        let current = current_generation(dir)
            .and_then(|current| {
                current.ok_or_else(|| io::Error::other("missing projection generation"))
            })
            .map_err(|e| format!("could not read current projection generation: {e}"))?;
        let current = dir.join(current);
        if trust.iter().all(|(path, bytes)| {
            fs::read(current.join(path)).is_ok_and(|published| published == *bytes)
        }) {
            return Ok(());
        }
        let credential = fs::read(current.join(self.bundle_path))
            .map_err(|e| format!("could not read current PodCertificate bundle: {e}"))?;
        publish_mixed(dir, self.bundle_path, &[&credential], &trust, mode)
            .map_err(|e| format!("could not refresh private projection: {e}"))
    }
}

fn add_output_path<'a>(paths: &mut BTreeSet<&'a str>, path: &'a str) -> Result<(), String> {
    if !rel_path_ok(path) || path.split('/').any(|part| part.starts_with("..")) {
        return Err("invalid PodCertificate projection path".into());
    }
    if paths.iter().any(|other| {
        let other = Path::new(other);
        let path = Path::new(path);
        path.starts_with(other) || other.starts_with(path)
    }) {
        return Err("PodCertificate and ClusterTrustBundle paths must be distinct files".into());
    }
    paths.insert(path);
    Ok(())
}

fn nonce() -> io::Result<String> {
    let mut random = [0; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| io::Error::other("could not generate random projection identifier"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(random)))
}

#[derive(Debug)]
struct Issued {
    pem: String,
    refresh_at: i64,
    expires_at: i64,
}

fn issued_chain(response: &Value, private_key: &str) -> Result<Issued, String> {
    let status = &response["status"];
    if let Some(reason) = rejection(status) {
        return Err(reason.into());
    }
    if !true_conditions(status).any(|kind| kind == "Issued") {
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

#[derive(Clone, Copy)]
struct BundleMode {
    uid: Option<u32>,
    gid: Option<u32>,
    mode: u32,
}

impl BundleMode {
    fn for_pod(pod: &Value, volume: &Value) -> Result<Self, String> {
        let projection = &volume["projected"];
        if !projection["defaultUser"].is_null()
            || projection["sources"]
                .as_array()
                .iter()
                .flat_map(|sources| sources.iter())
                .any(|source| {
                    !source["podCertificate"]["user"].is_null()
                        || !source["clusterTrustBundle"]["user"].is_null()
                })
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
    let mount = krab_runtime::subpath::ensure_tmpfs(&target, None, Some(0))?;
    fs::set_permissions(&mount, Permissions::from_mode(0o755))?;
    Ok(mount)
}

fn is_generation_name(name: &str) -> bool {
    name.strip_prefix("..gen-")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn current_generation(dir: &Path) -> io::Result<Option<PathBuf>> {
    match fs::read_link(dir.join("..data")) {
        Ok(path) if path.to_str().is_some_and(is_generation_name) => Ok(Some(path)),
        Ok(_) => Err(io::Error::other("invalid projection generation link")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn publish_mixed(
    dir: &Path,
    bundle_path: &str,
    credentials: &[&[u8]],
    trust: &[(&str, Vec<u8>)],
    mode: BundleMode,
) -> io::Result<()> {
    let active = current_generation(dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if active.as_deref() != Some(Path::new(&name))
            && name.to_str().is_some_and(is_generation_name)
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    let generation = format!("..gen-{}", nonce()?);
    let staged = dir.join(&generation);
    DirBuilder::new().mode(0o755).create(&staged)?;
    let link = dir.join("..next");
    let result = (|| {
        publish_file(&staged, bundle_path, credentials, mode)?;
        for (path, bytes) in trust {
            publish_file(&staged, path, &[bytes], mode)?;
        }
        let roots: BTreeSet<_> = std::iter::once(bundle_path)
            .chain(trust.iter().map(|(path, _)| *path))
            .filter_map(|path| path.split('/').next())
            .collect();
        for root in roots {
            let visible = dir.join(root);
            let target = Path::new("..data").join(root);
            match fs::read_link(&visible) {
                Ok(actual) if actual == target => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    symlink(target, visible)?;
                }
                _ => return Err(io::Error::other("unexpected projection entry")),
            }
        }
        match fs::remove_file(&link) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        symlink(&generation, &link)?;
        fs::rename(&link, dir.join("..data"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(link);
        let _ = fs::remove_dir_all(staged);
    } else if let Some(active) = active {
        let _ = fs::remove_dir_all(dir.join(active));
    }
    result
}

fn publish_file(dir: &Path, rel: &str, chunks: &[&[u8]], mode: BundleMode) -> io::Result<()> {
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
                for chunk in chunks {
                    file.write_all(chunk)?;
                }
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
        response["status"]["conditions"] = json!([{"type": "Denied", "status": "True"}]);
        assert_eq!(
            issued_chain(&response, &key).unwrap_err(),
            "PodCertificateRequest was denied"
        );
        response["status"]["conditions"] = json!([{"type": "Issued", "status": "True"}]);
        response["status"]["notAfter"] = json!(rfc3339(now - 1));
        assert!(issued_chain(&response, &key).is_err());
    }

    #[tokio::test]
    async fn issued_certificate_survives_trust_lookup_failure_and_request_deletion() {
        let (dir, client, api) = crate::projected::tests::api_fixture().await;
        let mut mounter = Mounter::new(
            client.clone(),
            Projector::new(client, dir.path().into()),
            dir.path().into(),
            "n".into(),
            "node-uid".into(),
        );
        let pod = json!({"metadata": {"name": "p", "uid": "pod-uid", "namespace": "d"},
                         "spec": {"nodeName": "n"}});
        let volume = json!({"name": "tls", "projected": {"sources": [
            {"podCertificate": {"keyType": "ECDSAP256", "credentialBundlePath": "tls.pem"}},
            {"clusterTrustBundle": {"name": "ca", "path": "ca.pem"}}
        ]}});
        let (certificate, private_key) =
            krab_tls::csr::self_signed_serving("n", &["n".into()]).unwrap();
        let now = now_secs();
        let mut response = json!({
            "metadata": {"namespace": "d", "name": "req", "uid": "request-uid"},
            "spec": {"podUID": "pod-uid"}
        });
        mounter.volumes.entry("tls".into()).or_default().request = Some(Request {
            body: response.clone(),
            private_key,
            uid: Some("request-uid".into()),
            next_poll: Instant::now(),
            terminal: None,
            issued: None,
        });
        response["status"] = json!({
            "certificateChain": certificate,
            "notBefore": rfc3339(now - 60),
            "beginRefreshAt": rfc3339(now + 30),
            "notAfter": rfc3339(now + 60),
            "conditions": [{"type": "Issued", "status": "True"}]
        });
        let request_path = format!("/apis/{API}/namespaces/d/podcertificaterequests/req");
        api.objects
            .lock()
            .unwrap()
            .insert(request_path.clone(), response);
        api.unavailable
            .lock()
            .unwrap()
            .push(format!("/apis/{API}/clustertrustbundles/ca"));

        assert!(
            mounter
                .prepare(&pod, &volume)
                .await
                .is_err_and(|error| error.contains("ClusterTrustBundle"))
        );
        api.objects.lock().unwrap().remove(&request_path);
        let request = mounter
            .volumes
            .get_mut("tls")
            .unwrap()
            .request
            .as_mut()
            .unwrap();
        assert!(request.issued.is_some());
        request.next_poll = Instant::now();
        assert!(
            mounter
                .prepare(&pod, &volume)
                .await
                .is_err_and(|error| error.contains("ClusterTrustBundle"))
        );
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
        assert!(publish_file(dir.path(), "link/key", &[b"key", b"chain"], mode()).is_err());
        assert!(!external.path().join("key").exists());

        publish_file(dir.path(), "nested/bundle", &[b"key", b"chain"], mode()).unwrap();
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
        assert_eq!(
            Sources::parse(&volume).unwrap().bundle_path,
            "tls/credential.pem"
        );
        volume["projected"]["sources"][0]["podCertificate"]["credentialBundlePath"] =
            json!("../credential.pem");
        assert!(Sources::parse(&volume).is_err());
        volume["projected"]["sources"][0]["podCertificate"]["credentialBundlePath"] =
            json!("credential.pem");
        volume["projected"]["sources"]
            .as_array_mut()
            .unwrap()
            .push(json!({"clusterTrustBundle":{"path":"credential.pem/ca.pem"}}));
        assert!(Sources::parse(&volume).is_err());
        volume["projected"]["sources"][1]["clusterTrustBundle"]["path"] = json!("trust/ca.pem");
        let sources = Sources::parse(&volume).unwrap();
        assert_eq!(sources.trust[0].0, "trust/ca.pem");
        volume["projected"]["sources"][1] = json!({"configMap":{"name":"unsupported"}});
        assert!(Sources::parse(&volume).is_err());
    }

    #[test]
    fn publishes_credentials_and_trust_as_one_generation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mode = BundleMode {
            uid: None,
            gid: None,
            mode: 0o600,
        };
        let credentials = "tls/credential.pem";
        let trust = "tls/ca.pem";
        publish_mixed(
            root,
            credentials,
            &[b"first"],
            &[(trust, b"ca1".to_vec())],
            mode,
        )
        .unwrap();
        let first = current_generation(root).unwrap().unwrap();
        assert_eq!(fs::read(root.join(credentials)).unwrap(), b"first");
        assert_eq!(fs::read(root.join(trust)).unwrap(), b"ca1");

        fs::write(root.join("blocked"), b"foreign").unwrap();
        assert!(
            publish_mixed(
                root,
                credentials,
                &[b"second"],
                &[("blocked/ca", b"ca2".to_vec())],
                mode
            )
            .is_err()
        );
        assert_eq!(current_generation(root).unwrap(), Some(first.clone()));
        assert_eq!(fs::read(root.join(credentials)).unwrap(), b"first");
        assert_eq!(fs::read(root.join(trust)).unwrap(), b"ca1");

        publish_mixed(
            root,
            credentials,
            &[b"second"],
            &[(trust, b"ca2".to_vec())],
            mode,
        )
        .unwrap();
        assert_eq!(fs::read(root.join(credentials)).unwrap(), b"second");
        assert_eq!(fs::read(root.join(trust)).unwrap(), b"ca2");
        assert!(!root.join(first).exists());
    }
}
