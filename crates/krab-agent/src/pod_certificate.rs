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
// The identity a returned request must carry. Other spec fields are not compared:
// stubPKCS10Request is self-referential (the chain is validated against the local
// private key) and server-side defaulting into spec must not fail every issuance.
const IDENTITY_FIELDS: [&str; 7] = [
    "podName",
    "podUID",
    "nodeName",
    "nodeUID",
    "serviceAccountName",
    "serviceAccountUID",
    "signerName",
];

struct Request {
    body: Value,
    private_key: String,
    uid: Option<String>,
    next_poll: Instant,
    terminal: Option<&'static str>,
    issued: Option<Issued>,
}

const ISSUANCE_RETRY: Duration = Duration::from_secs(2);
const ISSUANCE_RETRY_MAX: Duration = Duration::from_secs(300);

#[derive(Default)]
struct Projection {
    request: Option<Request>,
    mounted: Option<Mounted>,
    retry_at: Option<Instant>,
    backoff: Duration,
}

impl Projection {
    fn issuance_rejected(&mut self) {
        self.backoff = if self.backoff.is_zero() {
            ISSUANCE_RETRY
        } else {
            (self.backoff * 2).min(ISSUANCE_RETRY_MAX)
        };
        self.request = None;
        self.retry_at = Some(Instant::now() + self.backoff);
    }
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
        if !current.is_some_and(|m| m.available(m.refresh_at)) {
            self.adopt(volume_name, uid(pod), sources.bundle_path);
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

    fn adopt(&mut self, volume_name: &str, pod_uid: &str, bundle: &str) {
        let state = self.volumes.entry(volume_name.to_string()).or_default();
        if state.mounted.is_some() {
            return;
        }
        let Ok(dir) = fs::canonicalize(
            self.root
                .join(pod_uid)
                .join(POD_CERTIFICATES)
                .join(volume_name),
        ) else {
            return;
        };
        let Ok(Some((refresh_at, expires_at))) = adopt_local(&dir, bundle) else {
            return;
        };
        state.mounted = Some(Mounted {
            path: dir,
            refresh_at,
            expires_at,
        });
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
            if state.retry_at.is_some_and(|at| Instant::now() < at) {
                return Err("PodCertificate issuance is backing off after a rejection".into());
            }
            let request = self.request(pod, sources.certificate).await?;
            self.volumes
                .entry(volume_name.to_string())
                .or_default()
                .request = Some(request);
        }
        let state = self.volumes.get_mut(volume_name).expect("volume inserted");
        let request = state.request.as_mut().expect("request inserted");
        let rejection = if request.issued.is_some() {
            request
                .check_rejection(&self.client)
                .await
                .map(|error| (error.into(), true))
        } else {
            match request.poll(&self.client).await {
                Ok(Some(response)) => match issued_chain(&response, &request.private_key) {
                    Ok(issued) => {
                        request.issued = Some(issued);
                        None
                    }
                    Err(error) => {
                        let terminal = is_rejection(&error);
                        Some((error, terminal))
                    }
                },
                Ok(None) => {
                    state.request = None;
                    return Err("PodCertificateRequest disappeared; retrying issuance".into());
                }
                Err(error) => Some((error, request.terminal.is_some())),
            }
        };
        if let Some((error, terminal)) = rejection {
            if terminal {
                state.issuance_rejected();
            }
            return Err(error);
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
        persist_state(&path, sources.bundle_path, &credentials.concat(), issued);
        let mounted = Mounted {
            path,
            refresh_at: issued.refresh_at,
            expires_at: issued.expires_at,
        };
        let source = mounted.source();
        state.request = None;
        state.retry_at = None;
        state.backoff = Duration::ZERO;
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
    async fn check_rejection(&mut self, client: &Client) -> Option<&'static str> {
        if Instant::now() < self.next_poll {
            return None;
        }
        self.next_poll = Instant::now() + Duration::from_secs(2);
        let path = format!(
            "/apis/{API}/namespaces/{}/podcertificaterequests/{}",
            ns(&self.body),
            name(&self.body)
        );
        let (200, response) = client.get(&path).await.ok()? else {
            return None;
        };
        if self.uid.as_deref() != Some(uid(&response)) {
            return None;
        }
        rejection(&response["status"])
    }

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
            && IDENTITY_FIELDS
                .iter()
                .all(|field| response["spec"][field] == self.body["spec"][field]);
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

fn is_rejection(error: &str) -> bool {
    error == "PodCertificateRequest was denied" || error == "PodCertificateRequest issuance failed"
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

fn bundle_digest(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn persist_state(dir: &Path, bundle: &str, bundle_bytes: &[u8], issued: &Issued) {
    let Ok(state) = serde_json::to_vec(&json!({
        "bundle": bundle,
        "digest": bundle_digest(bundle_bytes),
        "refreshAt": issued.refresh_at,
        "expiresAt": issued.expires_at,
    })) else {
        return;
    };
    let staged = dir.join("..state.next");
    let _ = fs::remove_file(&staged);
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(&state)?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        fs::rename(&staged, dir.join("..state"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
}

fn adopt_local(dir: &Path, bundle: &str) -> io::Result<Option<(i64, i64)>> {
    let state = match fs::read(dir.join("..state")) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let (Some(stored), Some(refresh_at), Some(expires_at)) = (
        state["bundle"].as_str(),
        state["refreshAt"].as_i64(),
        state["expiresAt"].as_i64(),
    ) else {
        return Ok(None);
    };
    if stored != bundle || refresh_at >= expires_at || now_secs() >= expires_at {
        return Ok(None);
    }
    let Some(generation) = current_generation(dir)? else {
        return Ok(None);
    };
    let Ok(bytes) = fs::read(dir.join(generation).join(bundle)) else {
        return Ok(None);
    };
    if state["digest"].as_str() != Some(bundle_digest(&bytes).as_str()) {
        return Ok(None);
    }
    let Ok(key) = PrivateKeyDer::from_pem_slice(&bytes) else {
        return Ok(None);
    };
    let Ok(chain) = CertificateDer::pem_slice_iter(&bytes).collect::<Result<Vec<_>, _>>() else {
        return Ok(None);
    };
    if chain.is_empty()
        || rustls::sign::CertifiedKey::from_der(
            chain,
            key,
            &rustls::crypto::ring::default_provider(),
        )
        .is_err()
    {
        return Ok(None);
    }
    Ok(Some((refresh_at, expires_at)))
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
    let created = match DirBuilder::new().mode(mode).create(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    if !created && !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other(
            "projection directory is not a real directory",
        ));
    }
    fs::set_permissions(path, Permissions::from_mode(mode))?;
    Ok(())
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
    real_dir(&staged, 0o755)?;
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
    fn real_directories_keep_the_requested_mode_regardless_of_umask() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        real_dir(&fresh, 0o750).unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o750,
            "a hardened umask must not hide a projection directory from containers"
        );
        let existing = dir.path().join("gen");
        DirBuilder::new().mode(0o700).create(&existing).unwrap();
        real_dir(&existing, 0o755).unwrap();
        assert_eq!(
            fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o755,
            "a generation directory keeps its readable mode even after the first publish"
        );
    }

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
    async fn issued_certificate_survives_transport_failure_and_request_deletion() {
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
        let request = mounter
            .volumes
            .get_mut("tls")
            .unwrap()
            .request
            .as_mut()
            .unwrap();
        assert!(request.issued.is_some());
        request.next_poll = Instant::now();
        *api.disconnect.lock().unwrap() = Some(request_path.clone());
        assert!(
            mounter
                .prepare(&pod, &volume)
                .await
                .is_err_and(|error| error.contains("ClusterTrustBundle"))
        );
        *api.disconnect.lock().unwrap() = None;
        api.objects.lock().unwrap().remove(&request_path);
        let state = mounter.volumes.get_mut("tls").unwrap();
        assert!(state.retry_at.is_none());
        let request = state.request.as_mut().unwrap();
        assert!(request.issued.is_some());
        request.next_poll = Instant::now();
        assert!(
            mounter
                .prepare(&pod, &volume)
                .await
                .is_err_and(|error| error.contains("ClusterTrustBundle"))
        );
        let state = mounter.volumes.get_mut("tls").unwrap();
        assert!(
            state.request.as_ref().unwrap().issued.is_some(),
            "the issued chain must survive a 404 on the request object"
        );
        assert!(
            state.retry_at.is_none(),
            "a deleted request must not start the rejection backoff"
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

    fn write_published_bundle(
        dir: &Path,
        bundle: &str,
        credentials: &[u8],
        refresh_at: i64,
        expires_at: i64,
    ) {
        let generation = "..gen-0123456789abcdef0123456789abcdef";
        let _ = fs::remove_file(dir.join("..data"));
        let _ = fs::remove_dir_all(dir.join(generation));
        let _ = fs::remove_file(dir.join(bundle));
        fs::create_dir(dir.join(generation)).unwrap();
        fs::write(dir.join(generation).join(bundle), credentials).unwrap();
        symlink(generation, dir.join("..data")).unwrap();
        symlink(format!("..data/{bundle}"), dir.join(bundle)).unwrap();
        fs::write(
            dir.join("..state"),
            serde_json::to_vec(&json!({
                "bundle": bundle,
                "digest": bundle_digest(credentials),
                "refreshAt": refresh_at,
                "expiresAt": expires_at,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn readoption_requires_an_unexpired_matching_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path();
        let (certificate, key) = krab_tls::csr::self_signed_serving("n", &["n".into()]).unwrap();
        let bundle = [key.as_bytes(), certificate.as_bytes()].concat();
        let now = now_secs();
        write_published_bundle(mount, "tls.pem", &bundle, now + 30, now + 60);
        assert_eq!(
            adopt_local(mount, "tls.pem").unwrap(),
            Some((now + 30, now + 60))
        );
        fs::write(
            mount.join("..state"),
            serde_json::to_vec(&json!({
                "bundle": "tls.pem",
                "digest": bundle_digest(&bundle),
                "refreshAt": now - 1,
                "expiresAt": now + 60,
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            adopt_local(mount, "tls.pem").unwrap(),
            Some((now - 1, now + 60))
        );
        fs::write(mount.join("..state"), b"not json").unwrap();
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
        fs::remove_file(mount.join("..state")).unwrap();
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
        write_published_bundle(mount, "other.pem", &bundle, now + 30, now + 60);
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
        fs::remove_dir_all(mount.join("..gen-0123456789abcdef0123456789abcdef")).unwrap();
        fs::remove_file(mount.join("..data")).unwrap();
        write_published_bundle(mount, "tls.pem", &bundle, now, now);
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
        write_published_bundle(mount, "tls.pem", &bundle, now + 30, now + 60);
        let mut tampered = bundle.clone();
        tampered[10] ^= 0x20;
        write_published_bundle(mount, "tls.pem", &tampered, now + 30, now + 60);
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
        let (foreign_cert, _) = krab_tls::csr::self_signed_serving("m", &["m".into()]).unwrap();
        let crossed = [key.as_bytes(), foreign_cert.as_bytes()].concat();
        write_published_bundle(mount, "tls.pem", &crossed, now + 30, now + 60);
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
        write_published_bundle(mount, "tls.pem", &bundle, now + 30, now + 60);
        fs::write(
            mount.join("..state"),
            serde_json::to_vec(&json!({
                "bundle": "tls.pem",
                "digest": "0".repeat(64),
                "refreshAt": now + 30,
                "expiresAt": now + 60,
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(adopt_local(mount, "tls.pem").unwrap(), None);
    }

    #[test]
    fn persisted_state_is_private_and_leaves_no_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let issued = Issued {
            pem: String::new(),
            refresh_at: now_secs() + 30,
            expires_at: now_secs() + 60,
        };
        persist_state(dir.path(), "tls.pem", b"bundle", &issued);
        let state = dir.path().join("..state");
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!dir.path().join("..state.next").exists());
        fs::write(dir.path().join("..state.next"), b"crash residue").unwrap();
        persist_state(dir.path(), "tls.pem", b"bundle", &issued);
        assert!(!dir.path().join("..state.next").exists());
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn prepare_readopts_the_published_generation_without_the_api() {
        let (dir, client, api) = crate::projected::tests::api_fixture().await;
        let mount = dir
            .path()
            .join("pod-uid")
            .join(POD_CERTIFICATES)
            .join("tls");
        fs::create_dir_all(&mount).unwrap();
        let (certificate, key) = krab_tls::csr::self_signed_serving("n", &["n".into()]).unwrap();
        let bundle = [key.as_bytes(), certificate.as_bytes()].concat();
        let now = now_secs();
        write_published_bundle(&mount, "tls.pem", &bundle, now + 30, now + 60);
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
            {"podCertificate": {"keyType": "ECDSAP256", "credentialBundlePath": "tls.pem"}}
        ]}});
        let VolSrc::ReadOnly(path) = mounter.prepare(&pod, &volume).await.unwrap() else {
            panic!("expected a read-only mount source");
        };
        assert_eq!(
            fs::canonicalize(&path).unwrap(),
            fs::canonicalize(&mount).unwrap()
        );
        assert!(fs::read(Path::new(&path).join("tls.pem")).is_ok_and(|bytes| bytes == bundle));
        assert_eq!(
            mounter
                .volumes
                .get("tls")
                .and_then(|state| state.mounted.as_ref())
                .map(|mounted| (mounted.refresh_at, mounted.expires_at)),
            Some((now + 30, now + 60))
        );
        assert!(
            api.objects
                .lock()
                .unwrap()
                .keys()
                .all(|key| !key.contains("podcertificaterequests"))
        );
        assert!(
            mounter
                .volumes
                .get("tls")
                .and_then(|state| state.request.as_ref())
                .is_none()
        );
    }

    #[tokio::test]
    async fn denied_issuance_is_retried_with_a_fresh_request_after_backoff() {
        let (dir, client, api) = crate::projected::tests::api_fixture().await;
        api.objects.lock().unwrap().insert(
            "/api/v1/namespaces/d/serviceaccounts/default".into(),
            json!({"metadata": {"name": "default", "namespace": "d", "uid": "sa-uid"}}),
        );
        api.deny_created_pcrs
            .store(1, std::sync::atomic::Ordering::SeqCst);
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
            {"podCertificate": {"keyType": "ECDSAP256", "credentialBundlePath": "tls.pem"}}
        ]}});

        assert_eq!(
            mounter.prepare(&pod, &volume).await.err().unwrap(),
            "PodCertificateRequest was denied"
        );
        let state = mounter.volumes.get("tls").expect("volume tracked");
        assert!(state.request.is_none(), "denied request is discarded");
        assert!(state.retry_at.is_some(), "issuance retry is scheduled");
        assert_eq!(state.backoff, ISSUANCE_RETRY);

        let posts = api.pcr_posts.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            mounter.prepare(&pod, &volume).await.err().unwrap(),
            "PodCertificate issuance is backing off after a rejection"
        );
        assert_eq!(
            api.pcr_posts.load(std::sync::atomic::Ordering::SeqCst),
            posts,
            "the backoff window must not create another request"
        );

        mounter.volumes.get_mut("tls").unwrap().retry_at = Some(Instant::now());
        assert_eq!(mounter.prepare(&pod, &volume).await.err().unwrap(), PENDING);
        assert_eq!(
            api.pcr_posts.load(std::sync::atomic::Ordering::SeqCst),
            posts + 1,
            "after the backoff a brand-new request object is created"
        );
        let request = mounter
            .volumes
            .get("tls")
            .unwrap()
            .request
            .as_ref()
            .expect("fresh request tracked");
        assert!(request.terminal.is_none());
        assert_eq!(request.uid.as_deref(), Some("request-uid-2"));
    }

    #[tokio::test]
    async fn a_denial_after_issuance_stops_the_cached_chain() {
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
        let state = mounter.volumes.get("tls").expect("volume tracked");
        assert!(state.request.as_ref().unwrap().issued.is_some());

        {
            let mut objects = api.objects.lock().unwrap();
            let response = objects.get_mut(&request_path).expect("stored request");
            response["metadata"]["uid"] = json!("replacement-uid");
            response["status"]["conditions"] =
                json!([{"type": "Denied", "status": "True", "reason": "policy"}]);
        }
        mounter
            .volumes
            .get_mut("tls")
            .unwrap()
            .request
            .as_mut()
            .unwrap()
            .next_poll = Instant::now();
        assert!(
            mounter
                .prepare(&pod, &volume)
                .await
                .is_err_and(|error| error.contains("ClusterTrustBundle"))
        );
        {
            let mut objects = api.objects.lock().unwrap();
            objects.get_mut(&request_path).expect("stored request")["metadata"]["uid"] =
                json!("request-uid");
        }
        mounter
            .volumes
            .get_mut("tls")
            .unwrap()
            .request
            .as_mut()
            .unwrap()
            .next_poll = Instant::now();
        assert_eq!(
            mounter.prepare(&pod, &volume).await.err().unwrap(),
            "PodCertificateRequest was denied"
        );
        let state = mounter.volumes.get("tls").expect("volume tracked");
        assert!(
            state.request.is_none(),
            "the rejected request and its cached chain are discarded"
        );
        assert!(state.retry_at.is_some(), "issuance retries with backoff");
    }

    #[tokio::test]
    async fn server_defaulted_spec_fields_do_not_fail_identity() {
        let (_dir, client, api) = crate::projected::tests::api_fixture().await;
        let body = json!({
            "apiVersion": API,
            "kind": "PodCertificateRequest",
            "metadata": {"namespace": "d", "name": "req"},
            "spec": {
                "podName": "p", "podUID": "pod-uid", "nodeName": "n", "nodeUID": "node-uid",
                "serviceAccountName": "sa", "serviceAccountUID": "sa-uid",
                "signerName": "signer.example.org/root", "stubPKCS10Request": "stub",
            }
        });
        let mut response = json!({
            "metadata": {"namespace": "d", "name": "req", "uid": "request-uid"},
            "spec": body["spec"].clone()
        });
        // A future server may default new spec fields and re-encode the stub.
        response["spec"]["stubPKCS10Request"] = json!("re-encoded stub");
        response["spec"]["someFutureDefaultedField"] = json!("default");
        let path = format!("/apis/{API}/namespaces/d/podcertificaterequests/req");
        api.objects.lock().unwrap().insert(path.clone(), response);
        let mut request = Request {
            body: body.clone(),
            private_key: "k".into(),
            uid: Some("request-uid".into()),
            next_poll: Instant::now(),
            terminal: None,
            issued: None,
        };
        assert!(
            request
                .poll(&client)
                .await
                .is_ok_and(|found| found.is_some())
        );

        // A request for a different signer stays foreign despite the loose spec check.
        {
            let mut objects = api.objects.lock().unwrap();
            objects.get_mut(&path).expect("stored request")["spec"]["signerName"] =
                json!("evil.example.org/x");
        }
        let mut foreign = Request {
            body,
            private_key: "k".into(),
            uid: Some("request-uid".into()),
            next_poll: Instant::now(),
            terminal: None,
            issued: None,
        };
        assert_eq!(
            foreign.poll(&client).await.unwrap_err(),
            "PodCertificateRequest identity changed"
        );
    }
}
