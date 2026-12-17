use crate::client::Client;
use krab_controllers::kubelet::spec::{PUBLISHED_PROJECTION, projected_volume_key};
use krab_controllers::util::{self, name, ns, s, uid};
use krab_runtime::policy::rel_path_ok;
use krab_store::MemStore;
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_SECONDS: u64 = 3607;
const MIN_SECONDS: u64 = 600;
const TOKEN_ROTATION_RETRY: Duration = Duration::from_secs(60);

const CTB_VERSIONS: [&str; 3] = ["v1", "v1beta1", "v1alpha1"];

type RefKey = (&'static str, String, String);

#[derive(Clone)]
struct Token {
    sa: String,
    pod: String,
    namespace: String,
    uid: String,
    vol: String,
    path: String,
    audiences: Vec<String>,
    seconds: u64,
    mode: u32,
    gid: Option<u32>,
    refresh_scheduled_at: Instant,
    refresh: Duration,
}

fn write_rotated_token(dir: &Path, t: &Token, value: &str) -> io::Result<()> {
    let id = ring::rand::generate::<[u8; 16]>(&ring::rand::SystemRandom::new())
        .map_err(|_| io::Error::other("could not generate token staging name"))?;
    let tmp = dir.join(format!(
        ".krab-token-{:032x}",
        u128::from_be_bytes(id.expose())
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(value.as_bytes())?;
        let mut mode = t.mode;
        if let Some(gid) = t.gid {
            fchown(&file, None, Some(gid))?;
            mode |= 0o040;
        }
        file.set_permissions(Permissions::from_mode(mode))?;
        fs::rename(&tmp, dir.join(&t.path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

enum Projection<'a> {
    Bytes(Vec<u8>, Option<u64>),
    Token(&'a Value),
}

enum Fetched<T = Value> {
    Found(T),
    NotFound,
    Unavailable,
}

enum Issuance {
    Issued(String, Duration),
    /// The API server refused the request itself (HTTP 4xx): repeating it
    /// before the request itself changes cannot help.
    Rejected,
    /// Transport or server-side failure: the next round may succeed.
    Transient,
}

pub struct Projector {
    client: Arc<Client>,
    root: PathBuf,
    tokens: Mutex<HashMap<String, Token>>,
    mirrored: Mutex<BTreeMap<RefKey, BTreeSet<String>>>,
    specs: Mutex<HashMap<String, Value>>,
    issuance_retries: Mutex<BTreeMap<String, Instant>>,
}

fn release(m: &mut BTreeMap<RefKey, BTreeSet<String>>, pod_uid: &str) -> Vec<String> {
    let mut orphaned = Vec::new();
    m.retain(|(kind, namespace, n), uids| {
        uids.remove(pod_uid);
        if uids.is_empty() {
            orphaned.push(format!("{kind}/{namespace}/{n}"));
        }
        !uids.is_empty()
    });
    orphaned
}

fn encode_b64(data: &[u8]) -> String {
    krab_tls::b64::encode_std(data)
}

fn trust_anchors(pem: &str) -> Option<BTreeSet<Vec<u8>>> {
    let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
        .map(|cert| cert.map(|cert| cert.as_ref().to_vec()))
        .collect::<Result<BTreeSet<_>, _>>()
        .ok()?;
    (!certs.is_empty()).then_some(certs)
}

fn encode_bundle(certs: BTreeSet<Vec<u8>>) -> Vec<u8> {
    let mut bundle = Vec::new();
    for cert in certs {
        bundle.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        for line in encode_b64(&cert).as_bytes().chunks(64) {
            bundle.extend_from_slice(line);
            bundle.push(b'\n');
        }
        bundle.extend_from_slice(b"-----END CERTIFICATE-----\n");
    }
    bundle
}

fn put_projection(
    store: &MemStore,
    key: &str,
    data: Map<String, Value>,
    bin: Map<String, Value>,
    modes: BTreeMap<String, u64>,
) {
    let obj = json!({"data": data, "binaryData": bin, "modes": modes});
    if util::get(store, key).is_some() {
        util::update(store, key, |current| {
            let changed = ["data", "binaryData", "modes"]
                .iter()
                .any(|field| current[field] != obj[field]);
            if changed {
                for field in ["data", "binaryData", "modes"] {
                    current[field] = obj[field].clone();
                }
            }
            changed
        });
    } else {
        util::create(store, key, obj);
    }
}

fn downward(pod: &Value, field: &str) -> Option<String> {
    if let Some(rest) = field.strip_suffix("']")
        && let Some((path, key)) = rest.split_once("['")
    {
        let map = match path {
            "metadata.labels" => "labels",
            "metadata.annotations" => "annotations",
            _ => return None,
        };
        return Some(
            pod["metadata"][map]
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
    }
    Some(match field {
        "metadata.name" => name(pod).to_string(),
        "metadata.namespace" => ns(pod).to_string(),
        "metadata.uid" => uid(pod).to_string(),
        "spec.nodeName" => s(pod, "/spec/nodeName").to_string(),
        "spec.serviceAccountName" => s(pod, "/spec/serviceAccountName").to_string(),
        "metadata.labels" | "metadata.annotations" => {
            let key = field.trim_start_matches("metadata.");
            let mut lines: Vec<String> = pod["metadata"][key]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| format!("{k}={:?}", v.as_str().unwrap_or("")))
                .collect();
            lines.sort();
            lines.join("\n")
        }
        _ => return None,
    })
}

fn mirror_object(store: &MemStore, kind: &str, mut obj: Value) {
    let namespace = ns(&obj).to_string();
    let key = format!("{kind}/{namespace}/{}", name(&obj));
    for f in ["managedFields", "ownerReferences"] {
        if let Some(m) = obj["metadata"].as_object_mut() {
            m.remove(f);
        }
    }
    if util::get(store, &key).is_some() {
        util::update(store, &key, |c| {
            let changed = c["data"] != obj["data"] || c["binaryData"] != obj["binaryData"];
            c["data"] = obj["data"].clone();
            c["binaryData"] = obj["binaryData"].clone();
            changed
        });
    } else {
        util::create(store, &key, obj);
    }
}

fn env_refs(c: &Value, out: &mut BTreeSet<(&'static str, String)>) {
    for e in c["env"].as_array().into_iter().flatten() {
        if let Some(n) = e["valueFrom"]["configMapKeyRef"]["name"].as_str() {
            out.insert(("configmaps", n.to_string()));
        }
        if let Some(n) = e["valueFrom"]["secretKeyRef"]["name"].as_str() {
            out.insert(("secrets", n.to_string()));
        }
    }
    for e in c["envFrom"].as_array().into_iter().flatten() {
        if let Some(n) = e["configMapRef"]["name"].as_str() {
            out.insert(("configmaps", n.to_string()));
        }
        if let Some(n) = e["secretRef"]["name"].as_str() {
            out.insert(("secrets", n.to_string()));
        }
    }
}

fn refs(pod: &Value) -> BTreeSet<(&'static str, String)> {
    let mut out = BTreeSet::new();
    for v in pod["spec"]["volumes"].as_array().into_iter().flatten() {
        if let Some(n) = v["configMap"]["name"].as_str() {
            out.insert(("configmaps", n.to_string()));
        }
        if let Some(n) = v["secret"]["secretName"].as_str() {
            out.insert(("secrets", n.to_string()));
        }
    }
    for field in ["initContainers", "containers", "ephemeralContainers"] {
        for c in pod["spec"][field].as_array().into_iter().flatten() {
            env_refs(c, &mut out);
        }
    }
    for v in pod["spec"]["imagePullSecrets"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(n) = v["name"].as_str() {
            out.insert(("secrets", n.to_string()));
        }
    }
    out
}

fn ephemeral_refs(pod: &Value) -> BTreeSet<(&'static str, String)> {
    let mut out = BTreeSet::new();
    for c in pod["spec"]["ephemeralContainers"]
        .as_array()
        .into_iter()
        .flatten()
    {
        env_refs(c, &mut out);
    }
    out
}

impl Projector {
    pub fn new(client: Arc<Client>, root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            client,
            root,
            tokens: Mutex::new(HashMap::new()),
            mirrored: Mutex::new(BTreeMap::new()),
            specs: Mutex::new(HashMap::new()),
            issuance_retries: Mutex::new(BTreeMap::new()),
        })
    }

    async fn fetch(&self, kind: &str, namespace: &str, n: &str) -> Fetched {
        let path = format!("/api/v1/namespaces/{namespace}/{kind}/{n}");
        match self.client.get(&path).await {
            Ok((200, o)) => Fetched::Found(o),
            Ok((404, _)) => Fetched::NotFound,
            _ => Fetched::Unavailable,
        }
    }

    async fn fetch_trust_bundle(&self, name: &str) -> Fetched<Vec<u8>> {
        for version in CTB_VERSIONS {
            let path = format!("/apis/certificates.k8s.io/{version}/clustertrustbundles/{name}");
            match self.client.get(&path).await {
                Ok((200, obj)) => {
                    return match trust_anchors(s(&obj, "/spec/trustBundle")) {
                        Some(certs) => Fetched::Found(encode_bundle(certs)),
                        None => Fetched::Unavailable,
                    };
                }
                Ok((404, status)) => {
                    if s(&status, "/details/name") == name
                        && s(&status, "/details/kind") == "clustertrustbundles"
                        && s(&status, "/details/group") == "certificates.k8s.io"
                    {
                        return Fetched::NotFound;
                    }
                }
                _ => return Fetched::Unavailable,
            }
        }
        Fetched::Unavailable
    }

    pub(crate) async fn cluster_trust_bundle(
        &self,
        bundle: &Value,
    ) -> Result<Option<Vec<u8>>, String> {
        let name = s(bundle, "/name");
        let signer = s(bundle, "/signerName");
        let labels = &bundle["labelSelector"];
        let valid_name = name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
        if !rel_path_ok(s(bundle, "/path")) {
            return Err("invalid ClusterTrustBundle projection path".into());
        }
        let lookup = if valid_name && signer.is_empty() && labels.is_null() {
            self.fetch_trust_bundle(name).await
        } else if name.is_empty() && !signer.is_empty() && (labels.is_object() || labels.is_null())
        {
            self.fetch_selected_trust_bundle(signer, labels).await
        } else {
            return Err("invalid ClusterTrustBundle name, signerName or labelSelector".into());
        };
        match lookup {
            Fetched::Found(bytes) => Ok(Some(bytes)),
            Fetched::NotFound if bundle["optional"].as_bool() == Some(true) => Ok(Some(Vec::new())),
            Fetched::NotFound if signer.is_empty() => {
                Err(format!("ClusterTrustBundle {name:?} not found"))
            }
            Fetched::NotFound => Err(format!(
                "no ClusterTrustBundles match signerName {signer:?} and labelSelector"
            )),
            Fetched::Unavailable => Ok(None),
        }
    }

    async fn fetch_selected_trust_bundle(&self, signer: &str, labels: &Value) -> Fetched<Vec<u8>> {
        let selector = crate::mirror::encode(&format!("spec.signerName={signer}"));
        for version in CTB_VERSIONS {
            let path = format!(
                "/apis/certificates.k8s.io/{version}/clustertrustbundles?limit=8&fieldSelector={selector}"
            );
            match self.client.get(&path).await {
                Ok((200, page)) => {
                    return self
                        .collect_trust_bundles(&path, signer, labels, page)
                        .await;
                }
                Ok((404, _)) => continue,
                _ => return Fetched::Unavailable,
            }
        }
        Fetched::Unavailable
    }

    async fn collect_trust_bundles(
        &self,
        path: &str,
        signer: &str,
        labels: &Value,
        mut page: Value,
    ) -> Fetched<Vec<u8>> {
        let mut anchors = BTreeSet::new();
        let mut seen_tokens = BTreeSet::new();
        loop {
            let Some(items) = page["items"].as_array() else {
                return Fetched::Unavailable;
            };
            if labels.is_null() {
                return Fetched::NotFound;
            }
            for bundle in items {
                if s(bundle, "/spec/signerName") == signer
                    && util::selector_matches(labels, &bundle["metadata"]["labels"])
                {
                    let Some(certs) = trust_anchors(s(bundle, "/spec/trustBundle")) else {
                        return Fetched::Unavailable;
                    };
                    anchors.extend(certs);
                }
            }
            let token = match &page["metadata"]["continue"] {
                Value::Null => "",
                Value::String(token) => token,
                _ => return Fetched::Unavailable,
            };
            if token.is_empty() {
                return if anchors.is_empty() {
                    Fetched::NotFound
                } else {
                    Fetched::Found(encode_bundle(anchors))
                };
            }
            if !seen_tokens.insert(token.to_string()) {
                return Fetched::Unavailable;
            }
            let next = format!("{path}&continue={}", crate::mirror::encode(token));
            match self.client.get(&next).await {
                Ok((200, next_page)) => page = next_page,
                _ => return Fetched::Unavailable,
            }
        }
    }

    fn refresh_delay(out: &Value, seconds: u64) -> Duration {
        match util::parse_rfc3339(s(out, "/status/expirationTimestamp")) {
            Some(exp) => {
                let remaining = (exp - util::now_secs()).max(0) as u64;
                let tail = seconds.min(remaining) / 5 + 10;
                Duration::from_secs(remaining.saturating_sub(tail))
            }
            None => Duration::from_secs(seconds - seconds / 5),
        }
    }

    async fn token(&self, t: &Token) -> Issuance {
        let mut spec = json!({
            "expirationSeconds": t.seconds,
            "boundObjectRef": {"apiVersion": "v1", "kind": "Pod", "name": t.pod, "uid": t.uid}
        });
        if !t.audiences.is_empty() {
            spec["audiences"] = json!(t.audiences);
        }
        let body =
            json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenRequest", "spec": spec});
        let path = format!(
            "/api/v1/namespaces/{}/serviceaccounts/{}/token",
            t.namespace, t.sa
        );
        match self.client.post(&path, &body).await {
            Ok((200 | 201, out)) => {
                let tok = s(&out, "/status/token").to_string();
                if tok.is_empty() {
                    return Issuance::Transient;
                }
                Issuance::Issued(tok, Self::refresh_delay(&out, t.seconds))
            }
            Ok((code @ 400..=499, out)) => {
                eprintln!(
                    "krab-agent: token request {}/{}: HTTP {code} {}",
                    t.namespace,
                    t.sa,
                    s(&out, "/message")
                );
                Issuance::Rejected
            }
            Ok((code, out)) => {
                eprintln!(
                    "krab-agent: token request {}/{}: HTTP {code} {}",
                    t.namespace,
                    t.sa,
                    s(&out, "/message")
                );
                Issuance::Transient
            }
            Err(e) => {
                eprintln!("krab-agent: token request {}/{}: {e}", t.namespace, t.sa);
                Issuance::Transient
            }
        }
    }

    fn issuance_held(&self, key: &str) -> bool {
        self.issuance_retries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|until| *until > Instant::now())
    }

    fn hold_issuance(&self, key: &str) {
        let now = Instant::now();
        let mut retries = self
            .issuance_retries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        retries.retain(|_, until| *until > now);
        retries.insert(key.to_string(), now + TOKEN_ROTATION_RETRY);
    }

    async fn hydrate(&self, store: &MemStore, pod: &Value, want: BTreeSet<(&'static str, String)>) {
        let namespace = ns(pod).to_string();
        for (kind, n) in want {
            if let Fetched::Found(o) = self.fetch(kind, &namespace, &n).await {
                mirror_object(store, kind, o);
            }
            self.mirrored
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry((kind, namespace.clone(), n))
                .or_default()
                .insert(uid(pod).to_string());
        }
    }

    pub async fn prepare(&self, store: &MemStore, pod: &mut Value) {
        self.hydrate(store, pod, refs(pod)).await;
        self.convert(store, pod, false).await;
    }

    pub async fn prepare_ephemeral(&self, store: &MemStore, pod: &Value) {
        self.hydrate(store, pod, ephemeral_refs(pod)).await;
    }

    async fn convert(&self, store: &MemStore, pod: &mut Value, refresh: bool) {
        let namespace = ns(pod).to_string();
        let has_proj = pod["spec"]["volumes"].as_array().is_some_and(|v| {
            v.iter()
                .any(|x| x["projected"].is_object() || x["downwardAPI"].is_object())
        });
        if has_proj && !refresh {
            self.specs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(uid(pod).to_string(), pod.clone());
        }
        let sa = match s(pod, "/spec/serviceAccountName") {
            "" => "default".to_string(),
            n => n.to_string(),
        };
        let pod_uid = uid(pod).to_string();
        let snapshot = pod.clone();
        let Some(vols) = pod["spec"]["volumes"].as_array_mut() else {
            return;
        };
        for v in vols.iter_mut() {
            if v["downwardAPI"].is_object() && !v["projected"].is_object() {
                let d = v["downwardAPI"].take();
                v["projected"] =
                    json!({"sources": [{"downwardAPI": d}], "defaultMode": d["defaultMode"]});
                if let Some(m) = v.as_object_mut() {
                    m.remove("downwardAPI");
                }
            }
            if !v["projected"].is_object() {
                continue;
            }
            let vname = s(v, "/name").to_string();
            let sources: Vec<Value> = v["projected"]["sources"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if sources.iter().any(|src| src["podCertificate"].is_object()) {
                v[krab_controllers::kubelet::spec::PROJECTION_REJECT] =
                    json!("PodCertificate projection is unsupported");
                continue;
            }
            let pod_key = format!("pods/{namespace}/{}", name(&snapshot));
            let mut fetched: HashMap<usize, Value> = HashMap::new();
            let mut bundles: HashMap<usize, Vec<u8>> = HashMap::new();
            let mut rejected: Option<String> = None;
            let mut unavailable = false;
            for (i, src) in sources.iter().enumerate() {
                if src["configMap"].is_object() || src["secret"].is_object() {
                    let (kind, body) = if src["secret"].is_object() {
                        ("secrets", &src["secret"])
                    } else {
                        ("configmaps", &src["configMap"])
                    };
                    match self.fetch(kind, &namespace, s(body, "/name")).await {
                        Fetched::Found(o) => {
                            if body["optional"].as_bool() != Some(true)
                                && let Some(items) = body["items"].as_array()
                            {
                                for item in items {
                                    let key = s(item, "/key");
                                    if o["data"].get(key).is_none()
                                        && o["binaryData"].get(key).is_none()
                                    {
                                        rejected.get_or_insert_with(|| {
                                            if kind == "secrets" {
                                                format!("references non-existent secret key: {key}")
                                            } else {
                                                format!(
                                                    "configmap references non-existent config key: {key}"
                                                )
                                            }
                                        });
                                    }
                                }
                            }
                            fetched.insert(i, o);
                        }
                        Fetched::NotFound if body["optional"].as_bool() != Some(true) => {
                            let name = s(body, "/name");
                            rejected.get_or_insert_with(|| format!("{kind} {name:?} not found"));
                        }
                        Fetched::NotFound => {}
                        Fetched::Unavailable => unavailable = true,
                    }
                } else if let Some(bundle) = src.get("clusterTrustBundle").filter(|b| b.is_object())
                {
                    match self.cluster_trust_bundle(bundle).await {
                        Ok(Some(bytes)) => {
                            bundles.insert(i, bytes);
                        }
                        Ok(None) => unavailable = true,
                        Err(error) => {
                            rejected.get_or_insert(error);
                        }
                    }
                } else if src["downwardAPI"].is_object() {
                    for item in src["downwardAPI"]["items"].as_array().into_iter().flatten() {
                        if item["fieldRef"].is_object() {
                            let field = s(item, "/fieldRef/fieldPath");
                            if downward(&snapshot, field).is_none() {
                                rejected.get_or_insert_with(|| {
                                    if field.contains("['") {
                                        format!("fieldPath {field:?} does not support subscript")
                                    } else {
                                        format!("unsupported fieldPath: {field}")
                                    }
                                });
                            }
                        }
                    }
                }
            }
            let deferred = refresh
                && util::get(store, &pod_key).is_some_and(|p| {
                    uid(&p) == pod_uid
                        && p["spec"]["volumes"].as_array().is_some_and(|vs| {
                            vs.iter()
                                .any(|x| s(x, "/name") == vname && x["projected"].is_object())
                        })
                });
            if let Some(reason) = rejected {
                v[krab_controllers::kubelet::spec::PROJECTION_REJECT] = json!(reason);
                continue;
            }
            if unavailable {
                continue;
            }
            let mut files = BTreeMap::new();
            let mut token_paths = Vec::new();
            for (i, src) in sources.iter().enumerate() {
                if let Some(token) = src.get("serviceAccountToken").filter(|t| t.is_object()) {
                    let path = s(token, "/path");
                    token_paths.push(path);
                    files.insert(path.to_string(), Projection::Token(token));
                } else if src["configMap"].is_object() || src["secret"].is_object() {
                    let secret = src["secret"].is_object();
                    let body = if secret {
                        &src["secret"]
                    } else {
                        &src["configMap"]
                    };
                    let Some(o) = fetched.get(&i) else {
                        continue;
                    };
                    let mut all: Vec<(String, Vec<u8>)> = o["data"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(k, val)| {
                            let raw = val.as_str().unwrap_or("");
                            let bytes = if secret {
                                util::base64_decode(raw).unwrap_or_default()
                            } else {
                                raw.as_bytes().to_vec()
                            };
                            (k.clone(), bytes)
                        })
                        .collect();
                    for (k, val) in o["binaryData"].as_object().into_iter().flatten() {
                        if !all.iter().any(|(n, _)| n == k) {
                            all.push((
                                k.clone(),
                                util::base64_decode(val.as_str().unwrap_or("")).unwrap_or_default(),
                            ));
                        }
                    }
                    let items: Vec<_> = match body["items"].as_array() {
                        Some(items) => items
                            .iter()
                            .map(|i| (s(i, "/key"), s(i, "/path"), i["mode"].as_u64()))
                            .collect(),
                        None => all
                            .iter()
                            .map(|(key, _)| (key.as_str(), key.as_str(), None))
                            .collect(),
                    };
                    for (key, path, mode) in items {
                        if let Some((_, bytes)) = all.iter().find(|(name, _)| name == key) {
                            files.insert(path.to_string(), Projection::Bytes(bytes.clone(), mode));
                        }
                    }
                } else if let Some(bytes) = bundles.remove(&i) {
                    let path = s(src, "/clusterTrustBundle/path");
                    let mode = snapshot["spec"]["securityContext"]["fsGroup"]
                        .is_i64()
                        .then_some(0o600);
                    files.insert(path.to_string(), Projection::Bytes(bytes, mode));
                } else if src["downwardAPI"].is_object() {
                    for i in src["downwardAPI"]["items"].as_array().into_iter().flatten() {
                        let field = s(i, "/fieldRef/fieldPath");
                        let value = if !field.is_empty() {
                            downward(&snapshot, field).unwrap_or_default()
                        } else if i["resourceFieldRef"].is_object() {
                            let want = s(i, "/resourceFieldRef/containerName");
                            let found = ["containers", "initContainers"]
                                .iter()
                                .filter_map(|f| snapshot["spec"][*f].as_array())
                                .flatten()
                                .find(|c| want.is_empty() || s(c, "/name") == want);
                            let Some(c) = found else { continue };
                            krab_controllers::kubelet::spec::resource_ref(c, &i["resourceFieldRef"])
                                .unwrap_or_default()
                        } else {
                            continue;
                        };
                        files.insert(
                            s(i, "/path").to_string(),
                            Projection::Bytes(value.into_bytes(), i["mode"].as_u64()),
                        );
                    }
                }
            }
            let shadowed: Vec<_> = token_paths
                .into_iter()
                .filter(|path| matches!(files.get(*path), Some(Projection::Bytes(..))))
                .collect();
            let projection_key = projected_volume_key(&namespace, &pod_uid, &vname);
            let current = if refresh && !deferred {
                util::get(store, &projection_key)
            } else {
                None
            };
            let mut data = Map::new();
            let mut bin = Map::new();
            let mut modes = BTreeMap::new();
            let mut token_states = Vec::new();
            let mut missing_token = false;
            for (path, file) in files {
                match file {
                    Projection::Bytes(bytes, mode) => {
                        if let Some(mode) = mode {
                            modes.insert(path.clone(), mode);
                        }
                        match String::from_utf8(bytes) {
                            Ok(text) => data.insert(path, json!(text)),
                            Err(e) => bin.insert(path, json!(encode_b64(e.as_bytes()))),
                        };
                    }
                    Projection::Token(source) => {
                        let key = format!("{pod_uid}/{vname}/{path}");
                        if let Some(value) = current.as_ref().and_then(|c| c["data"].get(&path))
                            && self
                                .tokens
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .contains_key(&key)
                        {
                            data.insert(path, value.clone());
                            continue;
                        }
                        if self.issuance_held(&key) {
                            missing_token = true;
                            continue;
                        }
                        let mut token = Token {
                            sa: sa.clone(),
                            pod: name(&snapshot).to_string(),
                            namespace: namespace.clone(),
                            uid: pod_uid.clone(),
                            vol: vname.clone(),
                            path: path.clone(),
                            audiences: source["audience"]
                                .as_str()
                                .filter(|a| !a.is_empty())
                                .map(|a| vec![a.to_string()])
                                .unwrap_or_default(),
                            seconds: source["expirationSeconds"]
                                .as_u64()
                                .unwrap_or(DEFAULT_SECONDS)
                                .max(MIN_SECONDS),
                            mode: v["projected"]["defaultMode"].as_u64().unwrap_or(0o644) as u32
                                & 0o777,
                            gid: snapshot["spec"]["securityContext"]["fsGroup"]
                                .as_u64()
                                .and_then(|gid| u32::try_from(gid).ok()),
                            refresh_scheduled_at: Instant::now(),
                            refresh: Duration::from_secs(DEFAULT_SECONDS * 4 / 5),
                        };
                        match self.token(&token).await {
                            Issuance::Issued(value, refresh) => {
                                token.refresh_scheduled_at = Instant::now();
                                token.refresh = refresh;
                                data.insert(path, json!(value));
                                self.issuance_retries
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&key);
                                token_states.push((key, token));
                            }
                            Issuance::Rejected => {
                                self.hold_issuance(&key);
                                missing_token = true;
                            }
                            Issuance::Transient => missing_token = true,
                        }
                    }
                }
            }
            if missing_token {
                continue;
            }
            put_projection(store, &projection_key, data, bin, modes);
            if !shadowed.is_empty() || !token_states.is_empty() {
                let mut g = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
                for path in shadowed {
                    g.remove(&format!("{pod_uid}/{vname}/{path}"));
                }
                g.extend(token_states);
            }
            if refresh && !deferred {
                continue;
            }
            let mode = v["projected"]["defaultMode"].as_u64().unwrap_or(0o644);
            let published = json!({"name": vname, PUBLISHED_PROJECTION: {"defaultMode": mode}});
            if deferred {
                util::update(store, &pod_key, |p| {
                    uid(p) == pod_uid
                        && p["spec"]["volumes"].as_array_mut().is_some_and(|vs| {
                            vs.iter_mut().any(|x| {
                                s(x, "/name") == vname && x["projected"].is_object() && {
                                    *x = published.clone();
                                    true
                                }
                            })
                        })
                });
            } else {
                *v = published;
            }
        }
    }

    pub fn forget(&self, store: &MemStore, pod: &Value) {
        let pod_uid = uid(pod);
        self.specs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pod_uid);
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| !k.starts_with(&format!("{pod_uid}/")));
        self.issuance_retries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| !k.starts_with(&format!("{pod_uid}/")));
        let orphaned = release(
            &mut self.mirrored.lock().unwrap_or_else(|e| e.into_inner()),
            pod_uid,
        );
        for k in orphaned {
            util::delete(store, &k);
        }
        let prefix = projected_volume_key(ns(pod), pod_uid, "");
        for (k, _) in store.list(&prefix).items {
            util::delete(store, &k);
        }
    }

    pub async fn refresh_loop(self: Arc<Self>, store: Arc<MemStore>) {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut round = 0u32;
        loop {
            tick.tick().await;
            round = round.wrapping_add(1);
            if round.is_multiple_of(2) {
                let keys: Vec<RefKey> = self
                    .mirrored
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .keys()
                    .cloned()
                    .collect();
                for (kind, namespace, n) in keys {
                    let path = format!("/api/v1/namespaces/{namespace}/{kind}/{n}");
                    match self.client.get(&path).await {
                        Ok((200, o)) => mirror_object(&store, kind, o),
                        Ok((404, _)) => {
                            util::delete(&store, &format!("{kind}/{namespace}/{n}"));
                        }
                        _ => {}
                    }
                }
                let specs: Vec<Value> = self
                    .specs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .cloned()
                    .collect();
                for mut scratch in specs {
                    let key = format!("pods/{}/{}", ns(&scratch), name(&scratch));
                    let Some(cur) = util::get(&store, &key).filter(|p| uid(p) == uid(&scratch))
                    else {
                        continue;
                    };
                    scratch["metadata"]["labels"] = cur["metadata"]["labels"].clone();
                    scratch["metadata"]["annotations"] = cur["metadata"]["annotations"].clone();
                    self.convert(&store, &mut scratch, true).await;
                }
            }
            self.rotate_due_tokens(&store, Instant::now()).await;
        }
    }

    async fn rotate_due_tokens(&self, store: &MemStore, now: Instant) {
        let due: Vec<String> = self
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, t)| now.saturating_duration_since(t.refresh_scheduled_at) >= t.refresh)
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            let snapshot = self
                .tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned();
            let Some(t) = snapshot else { continue };
            if !rel_path_ok(&t.path) {
                continue;
            }
            let refresh = match self.token(&t).await {
                Issuance::Issued(token, refresh) => {
                    let dir = self.root.join(&t.uid).join(&t.vol);
                    if write_rotated_token(&dir, &t, &token).is_err() {
                        continue;
                    }
                    let projection_key = projected_volume_key(&t.namespace, &t.uid, &t.vol);
                    util::update(store, &projection_key, |c| {
                        c["data"][&t.path] = json!(token);
                        true
                    });
                    refresh
                }
                _ => TOKEN_ROTATION_RETRY,
            };
            if let Some(entry) = self
                .tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&key)
                .filter(|entry| entry.refresh_scheduled_at == t.refresh_scheduled_at)
            {
                entry.refresh_scheduled_at = Instant::now();
                entry.refresh = refresh;
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn mirrored_objects_are_released_with_their_last_pod() {
        let mut m: BTreeMap<RefKey, BTreeSet<String>> = BTreeMap::new();
        let key = |n: &str| ("secrets", "d".to_string(), n.to_string());
        m.entry(key("shared"))
            .or_default()
            .extend(["u1".into(), "u2".into()]);
        m.entry(key("only1")).or_default().insert("u1".into());
        assert_eq!(release(&mut m, "u1"), vec!["secrets/d/only1".to_string()]);
        assert!(m.contains_key(&key("shared")));
        assert_eq!(release(&mut m, "u2"), vec!["secrets/d/shared".to_string()]);
        assert!(m.is_empty());
    }

    #[test]
    fn collects_references() {
        let pod = json!({"spec": {
            "volumes": [{"name": "a", "configMap": {"name": "cm1"}}, {"name": "b", "secret": {"secretName": "s1"}}, {"name": "c", "emptyDir": {}}],
            "containers": [{"name": "x", "env": [{"name": "E", "valueFrom": {"secretKeyRef": {"name": "s2", "key": "k"}}}], "envFrom": [{"configMapRef": {"name": "cm2"}}]}],
            "ephemeralContainers": [{"name": "dbg", "env": [{"name": "T", "valueFrom": {"secretKeyRef": {"name": "s3", "key": "k"}}}], "envFrom": [{"configMapRef": {"name": "cm3"}}]}]
        }});
        let r: Vec<(&str, String)> = refs(&pod).into_iter().collect();
        assert_eq!(
            r,
            vec![
                ("configmaps", "cm1".to_string()),
                ("configmaps", "cm2".to_string()),
                ("configmaps", "cm3".to_string()),
                ("secrets", "s1".to_string()),
                ("secrets", "s2".to_string()),
                ("secrets", "s3".to_string())
            ]
        );
        let e: Vec<(&str, String)> = ephemeral_refs(&pod).into_iter().collect();
        assert_eq!(
            e,
            vec![
                ("configmaps", "cm3".to_string()),
                ("secrets", "s3".to_string())
            ]
        );
    }

    #[test]
    fn downward_fields() {
        let pod = json!({"metadata": {"name": "p", "namespace": "n", "uid": "u", "labels": {"a": "b"}}, "spec": {"nodeName": "node"}});
        assert_eq!(downward(&pod, "metadata.namespace").as_deref(), Some("n"));
        assert_eq!(downward(&pod, "spec.nodeName").as_deref(), Some("node"));
        assert_eq!(
            downward(&pod, "metadata.labels").as_deref(),
            Some("a=\"b\"")
        );
        assert_eq!(downward(&pod, "metadata.labels['a']").as_deref(), Some("b"));
        assert_eq!(downward(&pod, "metadata.labels['zz']").as_deref(), Some(""));
        assert_eq!(downward(&pod, "metadata.name['a']"), None);
        assert_eq!(downward(&pod, "nope"), None);
    }

    #[test]
    fn trust_anchors_requires_every_pem_block_to_parse() {
        let dir = tempfile::tempdir().unwrap();
        let pem = krab_tls::pki::ensure(dir.path(), "agent", &[])
            .unwrap()
            .ca_cert_pem;
        assert_eq!(trust_anchors(&pem).unwrap().len(), 1);
        assert_eq!(trust_anchors(&format!("{pem}{pem}")).unwrap().len(), 1);
        assert!(trust_anchors("").is_none());
        assert!(trust_anchors("not a certificate").is_none());
        assert!(
            trust_anchors(&format!(
                "{pem}-----BEGIN CERTIFICATE-----\nbogus\n-----END CERTIFICATE-----\n"
            ))
            .is_none()
        );
    }

    #[derive(Clone)]
    pub(crate) struct FakeApi {
        pub(crate) objects: Arc<std::sync::Mutex<HashMap<String, Value>>>,
        pub(crate) unavailable: Arc<std::sync::Mutex<Vec<String>>>,
        pub(crate) disconnect: Arc<std::sync::Mutex<Option<String>>>,
        pub(crate) pcr_posts: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) deny_created_pcrs: Arc<std::sync::atomic::AtomicUsize>,
        token_posts: Arc<std::sync::atomic::AtomicUsize>,
        reject_token_posts: Arc<std::sync::atomic::AtomicUsize>,
        token_expiry: Arc<std::sync::Mutex<Option<String>>>,
    }

    fn json_response(
        code: u16,
        body: &Value,
    ) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
        hyper::Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                body.to_string(),
            )))
            .unwrap()
    }

    async fn handle_api(
        api: FakeApi,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> std::io::Result<hyper::Response<http_body_util::Full<bytes::Bytes>>> {
        use http_body_util::BodyExt;
        let authed = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            == Some("Bearer test");
        let method = req.method().clone();
        let path = req.uri().path_and_query().unwrap().as_str().to_string();
        let mut body = Vec::new();
        if let Ok(collected) = req.into_body().collect().await {
            use bytes::Buf;
            let mut buf = collected.aggregate();
            body.resize(buf.remaining(), 0);
            buf.copy_to_slice(&mut body);
        }
        if !authed {
            return Ok(json_response(401, &json!({"kind": "Status", "code": 401})));
        }
        if api.disconnect.lock().unwrap().as_deref() == Some(path.as_str()) {
            return Err(std::io::ErrorKind::ConnectionReset.into());
        }
        if method == hyper::Method::POST && path.ends_with("/token") {
            api.token_posts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if api
                .reject_token_posts
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
            {
                api.reject_token_posts
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(json_response(
                    400,
                    &json!({"kind": "Status", "code": 400, "message": "audiences[0]: Invalid value: \"nope\""}),
                ));
            }
            if api.unavailable.lock().unwrap().contains(&path) {
                return Ok(json_response(503, &json!({"kind": "Status", "code": 503})));
            }
            if let Some(response) = api.objects.lock().unwrap().get(&path) {
                return Ok(json_response(201, response));
            }
            let mut status = json!({"token": "tok-1"});
            if let Some(exp) = api.token_expiry.lock().unwrap().clone() {
                status["expirationTimestamp"] = json!(exp);
            }
            return Ok(json_response(201, &json!({"status": status})));
        }
        if api
            .unavailable
            .lock()
            .unwrap()
            .iter()
            .any(|p| *p == path && method == hyper::Method::GET)
        {
            return Ok(json_response(
                503,
                &json!({"kind": "Status", "code": 503, "message": "etcdserver: request timed out"}),
            ));
        }
        if method == hyper::Method::POST && path.ends_with("/podcertificaterequests") {
            let parsed: Result<Value, _> = serde_json::from_slice(&body);
            let empty = match parsed.as_ref() {
                Err(_) => true,
                Ok(object) => object["metadata"]["name"]
                    .as_str()
                    .is_none_or(str::is_empty),
            };
            if empty {
                return Ok(json_response(400, &json!({"kind": "Status", "code": 400})));
            }
            let mut object = parsed.expect("parsed above");
            let ordinal = api
                .pcr_posts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            object["metadata"]["uid"] = json!(format!("request-uid-{ordinal}"));
            if api
                .deny_created_pcrs
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
            {
                api.deny_created_pcrs
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                object["status"] = json!({
                    "conditions": [{"type": "Denied", "status": "True", "reason": "policy"}]
                });
            }
            let stored = format!(
                "{path}/{}",
                object["metadata"]["name"].as_str().expect("name")
            );
            api.objects.lock().unwrap().insert(stored, object.clone());
            return Ok(json_response(201, &object));
        }
        let objects = api.objects.lock().unwrap();
        if let Some(o) = objects.get(&path) {
            return Ok(json_response(200, o));
        }
        let mut status = json!({"kind": "Status", "code": 404});
        if let Some((collection, name)) = path.rsplit_once('/')
            && collection.ends_with("/clustertrustbundles")
            && objects.contains_key(collection)
        {
            status["details"] = json!({
                "name": name, "group": "certificates.k8s.io", "kind": "clustertrustbundles"
            });
        }
        Ok(json_response(404, &status))
    }

    async fn serve_api(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        api: FakeApi,
    ) {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acc, api) = (acceptor.clone(), api.clone());
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let io = hyper_util::rt::TokioIo::new(tls);
                let svc = hyper::service::service_fn(move |req| {
                    let api = api.clone();
                    async move { handle_api(api, req).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    pub(crate) async fn api_fixture() -> (tempfile::TempDir, Arc<Client>, FakeApi) {
        let dir = tempfile::tempdir().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor(&pki).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = FakeApi {
            objects: Arc::new(std::sync::Mutex::new(HashMap::new())),
            unavailable: Arc::new(std::sync::Mutex::new(Vec::new())),
            disconnect: Arc::new(std::sync::Mutex::new(None)),
            pcr_posts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            deny_created_pcrs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            token_posts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reject_token_posts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            token_expiry: Arc::new(std::sync::Mutex::new(None)),
        };
        tokio::spawn(serve_api(listener, acceptor, api.clone()));
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: {}\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            encode_b64(pki.ca_cert_pem.as_bytes()),
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        (dir, client, api)
    }

    fn proj_pod() -> Value {
        json!({
            "metadata": {"name": "p", "namespace": "d", "uid": "u1"},
            "spec": {"nodeName": "n", "serviceAccountName": "default",
                "volumes": [{"name": "cfg", "projected": {"defaultMode": 420, "sources": [
                    {"serviceAccountToken": {"path": "token", "expirationSeconds": 3600}},
                    {"configMap": {"name": "late", "items": [{"key": "k", "path": "k", "mode": 384}]}}
                ]}}],
                "containers": [{"name": "c"}]}
        })
    }

    fn trust_bundle_pod(optional: bool) -> Value {
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([{"clusterTrustBundle": {
            "name": "example.org:signer:root", "path": "certs/root.pem", "optional": optional
        }}]);
        pod
    }

    #[tokio::test]
    async fn named_trust_bundle_projects_normalized_certs_and_refreshes() {
        let (dir, client, api) = api_fixture().await;
        let path = "/apis/certificates.k8s.io/v1beta1/clustertrustbundles/example.org:signer:root";
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let pem = pki.ca_cert_pem;
        api.objects.lock().unwrap().insert(
            path.into(),
            json!({"spec": {"trustBundle": format!("{pem}{pem}")}}),
        );
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = trust_bundle_pod(false);
        pod["spec"]["securityContext"]["fsGroup"] = json!(2000);
        crate::mirror::admit(&store, &proj, pod.clone()).await;
        let key = "projectedvolumes/d/u1/cfg";
        assert_eq!(
            util::get(&store, key).unwrap()["data"]["certs/root.pem"],
            pem
        );
        assert_eq!(
            util::get(&store, key).unwrap()["modes"]["certs/root.pem"],
            0o600
        );

        api.unavailable.lock().unwrap().push(path.into());
        proj.convert(&store, &mut pod.clone(), true).await;
        assert_eq!(
            util::get(&store, key).unwrap()["data"]["certs/root.pem"],
            pem
        );

        api.unavailable.lock().unwrap().clear();
        let replacement = krab_tls::pki::ensure(&dir.path().join("replacement"), "agent", &[])
            .unwrap()
            .ca_cert_pem;
        api.objects
            .lock()
            .unwrap()
            .insert(path.into(), json!({"spec": {"trustBundle": replacement}}));
        proj.convert(&store, &mut pod, true).await;
        assert_eq!(
            util::get(&store, key).unwrap()["data"]["certs/root.pem"],
            replacement
        );
    }

    #[tokio::test]
    async fn optional_trust_bundle_requires_a_confirmed_missing_object() {
        let (dir, client, api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let key = "projectedvolumes/d/u1/cfg";
        let mut optional = trust_bundle_pod(true);
        proj.prepare(&store, &mut optional).await;
        assert!(util::get(&store, key).is_none());
        assert!(optional["spec"]["volumes"][0]["projected"].is_object());

        api.objects.lock().unwrap().insert(
            "/apis/certificates.k8s.io/v1/clustertrustbundles".into(),
            json!({"items": []}),
        );
        let mut required = trust_bundle_pod(false);
        proj.prepare(&store, &mut required).await;
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        assert_eq!(
            required["spec"]["volumes"][0][reject],
            "ClusterTrustBundle \"example.org:signer:root\" not found"
        );
        assert!(util::get(&store, key).is_none());

        proj.prepare(&store, &mut optional).await;
        assert_eq!(
            util::get(&store, key).unwrap()["data"]["certs/root.pem"],
            ""
        );
    }

    #[tokio::test]
    async fn signer_projection_filters_and_combines_trust_bundle_pages() {
        let (dir, client, api) = api_fixture().await;
        let signer = "example.org/signer";
        let first = krab_tls::pki::ensure(dir.path(), "agent", &[])
            .unwrap()
            .ca_cert_pem;
        let second = krab_tls::pki::ensure(&dir.path().join("second"), "agent", &[])
            .unwrap()
            .ca_cert_pem;
        let path = "/apis/certificates.k8s.io/v1/clustertrustbundles?limit=8&fieldSelector=spec.signerName%3Dexample.org%2Fsigner";
        let page2 = format!("{path}&continue=page%2F2%2B");
        let bundle = |signer, team, pem| {
            json!({"metadata": {"labels": {"team": team}},
                "spec": {"signerName": signer, "trustBundle": pem}})
        };
        api.objects.lock().unwrap().extend([
            (
                path.into(),
                json!({"metadata": {"continue": "page/2+"}, "items": [
                    bundle(signer, "blue", first.as_str()),
                    bundle("example.org/other", "blue", "invalid"),
                    bundle(signer, "green", second.as_str()),
                ]}),
            ),
            (
                page2.clone(),
                json!({"items": [bundle(signer, "blue", first.as_str())]}),
            ),
        ]);
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let read = || {
            util::get(&store, "projectedvolumes/d/u1/cfg").unwrap()["data"]["certs/root.pem"]
                .clone()
        };
        let mut pod = trust_bundle_pod(true);
        let source = "/spec/volumes/0/projected/sources/0/clusterTrustBundle";
        *pod.pointer_mut(source).unwrap() = json!({
            "signerName": signer, "path": "certs/root.pem", "optional": true,
        });
        proj.prepare(&store, &mut pod.clone()).await;
        assert_eq!(read(), "");

        pod.pointer_mut(source).unwrap()["labelSelector"] = json!({"matchExpressions": [
            {"key": "team", "operator": "In", "values": ["blue"]}
        ]});
        proj.prepare(&store, &mut pod.clone()).await;
        assert_eq!(read(), first);

        pod.pointer_mut(source).unwrap()["labelSelector"] = json!({});
        proj.prepare(&store, &mut pod.clone()).await;
        let data = read();
        let merged = data.as_str().unwrap();
        assert_eq!(merged.len(), first.len() + second.len());
        assert!(merged.contains(&first) && merged.contains(&second));

        api.unavailable.lock().unwrap().push(page2);
        proj.prepare(&store, &mut pod).await;
        assert!(pod["spec"]["volumes"][0]["projected"].is_object());
        assert_eq!(read(), merged);
    }

    #[tokio::test]
    async fn unsupported_pod_certificate_blocks_the_whole_projected_volume() {
        let (dir, client, api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        let volume = &mut pod["spec"]["volumes"][0];
        volume["projected"]["sources"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "podCertificate": {
                    "signerName": "example.org/test",
                    "keyType": "ECDSAP256",
                    "credentialBundlePath": "tls.pem"
                }
            }));
        proj.prepare(&store, &mut pod).await;
        let volume = &pod["spec"]["volumes"][0];
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        assert_eq!(volume[reject], "PodCertificate projection is unsupported");
        assert!(volume["projected"].is_object());
        assert!(util::get(&store, "projectedvolumes/d/u1/cfg").is_none());
        assert_eq!(token_posts(&api), 0);
    }

    fn late_cm() -> Value {
        json!({"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "late", "namespace": "d"}, "data": {"k": "v"}})
    }

    fn token_posts(api: &FakeApi) -> usize {
        api.token_posts.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[test]
    fn refresh_delay_anchors_on_the_granted_expiration() {
        let out = |grant: i64| {
            json!({"status": {
                "token": "t",
                "expirationTimestamp": util::rfc3339(util::now_secs() + grant)
            }})
        };
        let capped = Projector::refresh_delay(&out(600), 3607);
        assert!(
            (460..=470).contains(&capped.as_secs()),
            "a 600 s grant must refresh near the start of its final fifth: {capped:?}"
        );
        let full = Projector::refresh_delay(&out(3607), 3607);
        assert!(
            (2866..=2886).contains(&full.as_secs()),
            "a full grant must refresh in the final fifth, like the kubelet: {full:?}"
        );
        let extended = Projector::refresh_delay(&out(7200), 3607);
        assert!(
            (6459..=6469).contains(&extended.as_secs()),
            "an extended grant keeps the requested lifetime's refresh margin: {extended:?}"
        );
        let gone = Projector::refresh_delay(&out(-1), 3607);
        assert_eq!(gone, Duration::ZERO, "an expired grant is due now");
        let missing = json!({"status": {"token": "t"}});
        assert_eq!(
            Projector::refresh_delay(&missing, 3607).as_secs(),
            2886,
            "without an expirationTimestamp the requested lifetime keeps the old schedule"
        );
    }

    #[tokio::test]
    async fn an_entry_past_its_refresh_deadline_is_reissued() {
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        assert_eq!(token_posts(&api), 1);
        proj.tokens
            .lock()
            .unwrap()
            .get_mut("u1/cfg/token")
            .unwrap()
            .refresh = Duration::ZERO;
        tokio::spawn(proj.clone().refresh_loop(store.clone()));
        for _ in 0..200 {
            if token_posts(&api) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            token_posts(&api) >= 2,
            "an entry past its refresh deadline must be reissued"
        );
    }

    #[tokio::test]
    async fn failed_rotation_retains_the_token_until_its_scheduled_retry() {
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let root = dir.path().join("proj");
        let proj = Projector::new(client, root.clone());
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        let pod = util::get(&store, "pods/d/p").unwrap();
        krab_controllers::kubelet::spec::prepare_volumes(&store, &pod, &root, &[], false).unwrap();
        let file = root.join("u1/cfg/token");
        let projection = || util::get(&store, "projectedvolumes/d/u1/cfg").unwrap();
        assert_eq!(token_posts(&api), 1);

        let key = "u1/cfg/token";
        let api_path = "/api/v1/namespaces/d/serviceaccounts/default/token";
        proj.tokens.lock().unwrap().get_mut(key).unwrap().refresh = Duration::ZERO;
        api.unavailable.lock().unwrap().push(api_path.into());
        proj.rotate_due_tokens(&store, Instant::now()).await;
        assert_eq!(token_posts(&api), 2);
        assert_eq!(projection()["data"]["token"], "tok-1");
        assert_eq!(fs::read_to_string(&file).unwrap(), "tok-1");

        let attempted = proj.tokens.lock().unwrap()[key].refresh_scheduled_at;
        proj.rotate_due_tokens(&store, attempted + Duration::from_secs(59))
            .await;
        assert_eq!(
            token_posts(&api),
            2,
            "the failed token must wait a full minute before retrying"
        );

        api.unavailable.lock().unwrap().clear();
        api.objects
            .lock()
            .unwrap()
            .insert(api_path.into(), json!({"status": {"token": "tok-2"}}));
        proj.rotate_due_tokens(&store, attempted + Duration::from_secs(60))
            .await;
        assert_eq!(token_posts(&api), 3);
        assert_eq!(projection()["data"]["token"], "tok-2");
        assert_eq!(fs::read_to_string(&file).unwrap(), "tok-2");

        let rotated = proj.tokens.lock().unwrap()[key].refresh_scheduled_at;
        proj.rotate_due_tokens(&store, rotated + Duration::from_secs(60))
            .await;
        assert_eq!(
            token_posts(&api),
            3,
            "success restores the normal refresh schedule"
        );
    }

    #[tokio::test]
    async fn every_service_account_token_in_a_volume_rotates() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (dir, client, api) = api_fixture().await;
        let default_gid = dir.path().metadata().unwrap().gid();
        let groups = std::process::Command::new("id").arg("-G").output().unwrap();
        assert!(groups.status.success());
        let gid = String::from_utf8_lossy(&groups.stdout)
            .split_whitespace()
            .filter_map(|group| group.parse::<u32>().ok())
            .find(|&gid| gid != default_gid)
            .unwrap_or(default_gid);
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["securityContext"]["fsGroup"] = json!(gid);
        pod["spec"]["volumes"][0]["projected"]["defaultMode"] = json!(0o400);
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"serviceAccountToken": {"path": "first", "expirationSeconds": 3600, "audience": "a"}},
            {"serviceAccountToken": {"path": "second", "expirationSeconds": 3600, "audience": "b"}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        assert_eq!(token_posts(&api), 2, "each source issues its own token");
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").expect("published volume");
        assert_eq!(cm["data"]["first"], "tok-1");
        assert_eq!(cm["data"]["second"], "tok-1");
        {
            let mut g = proj.tokens.lock().unwrap();
            assert_eq!(
                g.get("u1/cfg/first").map(|t| t.path.as_str()),
                Some("first"),
                "the first token must be tracked for rotation"
            );
            assert_eq!(
                g.get("u1/cfg/second").map(|t| t.path.as_str()),
                Some("second"),
                "the second token must be tracked for rotation"
            );
            assert_eq!(
                g.get("u1/cfg/first").map(|t| t.audiences.as_slice()),
                Some(["a".to_string()].as_slice())
            );
            assert_eq!(
                g.get("u1/cfg/second").map(|t| t.audiences.as_slice()),
                Some(["b".to_string()].as_slice())
            );
            for t in g.values_mut() {
                t.refresh = Duration::ZERO;
            }
        }
        let mount = dir.path().join("proj/u1/cfg");
        std::fs::create_dir_all(&mount).unwrap();
        for p in ["first", "second"] {
            let path = mount.join(p);
            std::fs::write(&path, "stale").unwrap();
            std::os::unix::fs::chown(&path, None, Some(gid)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();
        }
        let refresh = tokio::spawn(proj.clone().refresh_loop(store));
        let rotated = |p: &str| std::fs::read_to_string(mount.join(p)).is_ok_and(|c| c == "tok-1");
        for _ in 0..200 {
            if rotated("first") && rotated("second") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(rotated("first"), "the first token file must be rotated");
        assert!(rotated("second"), "the second token file must be rotated");
        refresh.abort();
        for p in ["first", "second"] {
            let metadata = mount.join(p).metadata().unwrap();
            assert_eq!(metadata.gid(), gid, "{p} keeps fsGroup");
            assert_eq!(metadata.mode() & 0o777, 0o440, "{p} stays group-readable");
        }
    }

    #[tokio::test]
    async fn only_visible_projected_tokens_are_rotated() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (dir, client, api) = api_fixture().await;
        let source_key = "/api/v1/namespaces/d/configmaps/overlay";
        let cm_key = "projectedvolumes/d/u1/cfg";
        api.objects
            .lock()
            .unwrap()
            .insert(source_key.into(), json!({"data": {"first": "overlay"}}));
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        let gid = dir.path().metadata().unwrap().gid();
        pod["spec"]["securityContext"]["fsGroup"] = json!(gid);
        pod["spec"]["volumes"][0]["projected"]["defaultMode"] = json!(0o400);
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"serviceAccountToken": {"path": "first"}},
            {"serviceAccountToken": {"path": "second"}},
            {"configMap": {"name": "overlay", "optional": true,
                "items": [{"key": "first", "path": "first", "mode": 0o644}]}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        assert_eq!(
            util::get(&store, cm_key).unwrap()["data"]["first"],
            "overlay"
        );
        assert!(!proj.tokens.lock().unwrap().contains_key("u1/cfg/first"));
        assert!(proj.tokens.lock().unwrap().contains_key("u1/cfg/second"));
        assert_eq!(token_posts(&api), 1);
        let mounted = util::get(&store, "pods/d/p").unwrap();
        let root = dir.path().join("proj");
        let file = root.join("u1/cfg/first");
        let assert_mounted = |bytes: &[u8], mode| {
            krab_controllers::kubelet::spec::prepare_volumes(&store, &mounted, &root, &[], false)
                .unwrap();
            assert_eq!(fs::read(&file).unwrap(), bytes);
            let meta = file.metadata().unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, mode);
            assert_eq!(meta.gid(), gid);
        };
        assert_mounted(b"overlay", 0o644);

        let scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        api.objects.lock().unwrap().remove(source_key);
        proj.convert(&store, &mut scratch.clone(), true).await;
        assert_eq!(util::get(&store, cm_key).unwrap()["data"]["first"], "tok-1");
        assert!(proj.tokens.lock().unwrap().contains_key("u1/cfg/first"));
        assert_eq!(token_posts(&api), 2);
        assert_mounted(b"tok-1", 0o440);
        proj.convert(&store, &mut scratch.clone(), true).await;
        assert_mounted(b"tok-1", 0o440);
        assert_eq!(token_posts(&api), 2);

        api.objects
            .lock()
            .unwrap()
            .insert(source_key.into(), json!({"binaryData": {"first": "/w=="}}));
        proj.convert(&store, &mut scratch.clone(), true).await;
        let cm = util::get(&store, cm_key).unwrap();
        assert_eq!(cm["binaryData"]["first"], "/w==");
        assert!(cm["data"].get("first").is_none());
        assert!(!proj.tokens.lock().unwrap().contains_key("u1/cfg/first"));
        assert!(proj.tokens.lock().unwrap().contains_key("u1/cfg/second"));
        assert_eq!(token_posts(&api), 2);
        assert_mounted(&[0xff], 0o644);
    }

    #[tokio::test]
    async fn capped_grant_refreshes_before_it_expires() {
        let (dir, client, api) = api_fixture().await;
        *api.token_expiry.lock().unwrap() = Some(util::rfc3339(util::now_secs() + 600));
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let root = dir.path().join("proj");
        let proj = Projector::new(client, root.clone());
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        let pod = util::get(&store, "pods/d/p").unwrap();
        krab_controllers::kubelet::spec::prepare_volumes(&store, &pod, &root, &[], false).unwrap();
        let file = root.join("u1/cfg/token");
        let scheduled_at = proj.tokens.lock().unwrap()["u1/cfg/token"].refresh_scheduled_at;
        assert_eq!(token_posts(&api), 1);
        proj.rotate_due_tokens(&store, scheduled_at + Duration::from_secs(15))
            .await;
        assert_eq!(token_posts(&api), 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), "tok-1");

        api.objects.lock().unwrap().insert(
            "/api/v1/namespaces/d/serviceaccounts/default/token".into(),
            json!({"status": {
                "token": "tok-2",
                "expirationTimestamp": util::rfc3339(util::now_secs() + 600)
            }}),
        );
        proj.rotate_due_tokens(&store, scheduled_at + Duration::from_secs(480))
            .await;
        assert_eq!(token_posts(&api), 2);
        assert_eq!(fs::read_to_string(&file).unwrap(), "tok-2");
    }

    #[tokio::test]
    async fn missing_required_projected_source_defers_the_volume() {
        let (dir, client, api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        assert!(
            util::get(&store, "projectedvolumes/d/u1/cfg").is_none(),
            "an unresolved projection must not publish a synthetic ConfigMap"
        );
        let stored = util::get(&store, "pods/d/p").unwrap();
        assert!(stored["spec"]["volumes"][0]["projected"].is_object());
        assert_eq!(token_posts(&api), 0);
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").unwrap();
        assert_eq!(cm["data"]["k"], "v");
        assert_eq!(cm["data"]["token"], "tok-1");
        assert_eq!(token_posts(&api), 1);
        let stored = util::get(&store, "pods/d/p").unwrap();
        let vol = &stored["spec"]["volumes"][0];
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        assert_eq!(cm["modes"]["k"], 0o600);
        api.objects
            .lock()
            .unwrap()
            .remove("/api/v1/namespaces/d/configmaps/late");
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").unwrap();
        assert_eq!(cm["data"]["k"], "v");
        assert_eq!(cm["data"]["token"], "tok-1");
        assert_eq!(token_posts(&api), 1);
    }

    #[tokio::test]
    async fn a_failed_token_request_defers_the_volume_until_the_token_is_issued() {
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let token_path = "/api/v1/namespaces/d/serviceaccounts/default/token";
        *api.disconnect.lock().unwrap() = Some(token_path.into());
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        assert!(
            util::get(&store, "projectedvolumes/d/u1/cfg").is_none(),
            "a failed token request must not publish a ConfigMap without the credential"
        );
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(
            vol["projected"].is_object(),
            "a failed token request must keep the volume projected for a retry"
        );
        assert!(
            vol.get(reject).is_none(),
            "a transient failure must not claim the projection is rejected"
        );
        *api.disconnect.lock().unwrap() = None;
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").expect("published after recovery");
        assert_eq!(cm["data"]["token"], "tok-1");
        assert_eq!(cm["data"]["k"], "v");
        assert_eq!(
            token_posts(&api),
            1,
            "a deferred volume issues its token on retry"
        );
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        assert!(
            proj.tokens.lock().unwrap().contains_key("u1/cfg/token"),
            "the issued token must be tracked for rotation"
        );
    }

    #[tokio::test]
    async fn a_rejected_token_request_waits_the_retry_window_before_issuing_again() {
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        api.reject_token_posts
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        assert_eq!(token_posts(&api), 1, "the first attempt issues");
        assert!(util::get(&store, "projectedvolumes/d/u1/cfg").is_none());
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(
            vol["projected"].is_object(),
            "a rejected token must keep the volume projected"
        );
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        assert_eq!(
            token_posts(&api),
            1,
            "a request the API server rejected must wait out the retry window, not be reposted every round"
        );
        assert!(
            proj.issuance_retries
                .lock()
                .unwrap()
                .contains_key("u1/cfg/token")
        );
        for until in proj.issuance_retries.lock().unwrap().values_mut() {
            *until = Instant::now() - Duration::from_secs(1);
        }
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        assert_eq!(
            token_posts(&api),
            2,
            "after the window the token request is issued again"
        );
        let cm =
            util::get(&store, "projectedvolumes/d/u1/cfg").expect("published after the window");
        assert_eq!(cm["data"]["token"], "tok-1");
        assert_eq!(cm["data"]["k"], "v");
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        assert!(
            proj.issuance_retries.lock().unwrap().is_empty(),
            "a successful issuance clears the retry window"
        );
    }

    #[tokio::test]
    async fn a_configmap_that_lost_its_token_is_republished_with_a_fresh_one() {
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        let key = "projectedvolumes/d/u1/cfg";
        assert_eq!(util::get(&store, key).unwrap()["data"]["token"], "tok-1");
        util::delete(&store, key);
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let cm = util::get(&store, key).expect("a lost ConfigMap must be rebuilt with its token");
        assert_eq!(cm["data"]["token"], "tok-1");
        assert_eq!(cm["data"]["k"], "v");
        assert_eq!(token_posts(&api), 2, "the lost token must be reissued");
        assert_eq!(token_posts(&api), 2);
        proj.convert(&store, &mut scratch, true).await;
        assert_eq!(
            token_posts(&api),
            2,
            "a cached token is not reissued every round"
        );
    }

    #[tokio::test]
    async fn rejected_projection_names_the_missing_source() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol["projected"].is_object());
        assert_eq!(
            vol[reject],
            json!("configmaps \"late\" not found"),
            "the rejection must carry the reason the kubelet would give"
        );
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        assert!(
            vol.get(reject).is_none(),
            "a resolved projection must drop the rejection"
        );
    }

    #[tokio::test]
    async fn a_source_the_api_server_cannot_serve_yet_defers_without_naming_it_missing() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, api) = api_fixture().await;
        api.unavailable
            .lock()
            .unwrap()
            .push("/api/v1/namespaces/d/configmaps/late".into());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        crate::mirror::admit(&store, &proj, proj_pod()).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(
            vol["projected"].is_object(),
            "a 503 source must keep the volume deferred, not publish it without the source"
        );
        assert!(
            vol.get(reject).is_none(),
            "a transient failure must not claim the source is missing"
        );
        assert!(util::get(&store, "projectedvolumes/d/u1/cfg").is_none());
        assert_eq!(token_posts(&api), 0, "the deferred volume issues no token");
        api.unavailable.lock().unwrap().clear();
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
    }

    #[tokio::test]
    async fn rejected_projection_names_a_missing_key() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] =
            json!([{"configMap": {"name": "late", "items": [{"key": "absent", "path": "a"}]}}]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol["projected"].is_object());
        assert_eq!(
            vol[reject],
            json!("configmap references non-existent config key: absent"),
            "a missing item key must fail the volume with the reason the kubelet reports"
        );
        assert!(
            util::get(&store, "projectedvolumes/d/u1/cfg").is_none(),
            "a rejected projection must not publish a synthetic ConfigMap"
        );
        api.objects.lock().unwrap().insert(
            "/api/v1/namespaces/d/configmaps/late".into(),
            json!({"metadata": {"name": "late", "namespace": "d"}, "data": {"absent": "x"}}),
        );
        let mut scratch = proj.specs.lock().unwrap().get("u1").cloned().unwrap();
        proj.convert(&store, &mut scratch, true).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        assert!(vol.get(reject).is_none());
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").unwrap();
        assert_eq!(cm["data"]["a"], "x");
    }

    #[tokio::test]
    async fn rejected_projection_names_the_empty_key() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] =
            json!([{"configMap": {"name": "late", "items": [{"key": "", "path": "e"}]}}]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert_eq!(
            vol[reject],
            json!("configmap references non-existent config key: "),
            "an empty key is never found and says so with the kubelet's message"
        );
    }

    #[tokio::test]
    async fn rejected_secret_projection_names_the_missing_key() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, api) = api_fixture().await;
        api.objects.lock().unwrap().insert(
            "/api/v1/namespaces/d/secrets/s1".into(),
            json!({"metadata": {"name": "s1", "namespace": "d"}, "data": {"present": "cHJlc2VudA=="}}),
        );
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] =
            json!([{"secret": {"name": "s1", "items": [{"key": "gone", "path": "g"}]}}]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert_eq!(
            vol[reject],
            json!("references non-existent secret key: gone"),
            "the secret payload reports the secret's own wording"
        );
    }

    #[tokio::test]
    async fn optional_projection_skips_a_missing_key() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, api) = api_fixture().await;
        api.objects
            .lock()
            .unwrap()
            .insert("/api/v1/namespaces/d/configmaps/late".into(), late_cm());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"configMap": {"name": "late", "optional": true,
                "items": [{"key": "gone", "path": "g"}, {"key": "k", "path": "k"}]}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        assert!(vol.get(reject).is_none());
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").unwrap();
        assert_eq!(cm["data"]["k"], "v");
        assert!(cm["data"].get("g").is_none());
    }

    #[tokio::test]
    async fn binary_data_projected_key_is_published() {
        let (dir, client, api) = api_fixture().await;
        let raw = [0xffu8, 0xfeu8];
        api.objects.lock().unwrap().insert(
            "/api/v1/namespaces/d/configmaps/late".into(),
            json!({"metadata": {"name": "late", "namespace": "d"},
                   "binaryData": {"b": encode_b64(&raw)}}),
        );
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] =
            json!([{"configMap": {"name": "late", "items": [{"key": "b", "path": "b"}]}}]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert!(vol[PUBLISHED_PROJECTION].is_object());
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").unwrap();
        assert_eq!(cm["binaryData"]["b"], encode_b64(&raw));
    }

    #[tokio::test]
    async fn rejected_projection_names_an_unknown_field_path() {
        let reject = krab_controllers::kubelet::spec::PROJECTION_REJECT;
        let (dir, client, _api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client.clone(), dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"downwardAPI": {"items": [{"path": "x", "fieldRef": {"fieldPath": "spec.podIP"}}]}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert_eq!(
            vol[reject],
            json!("unsupported fieldPath: spec.podIP"),
            "an unknown field path must fail the volume with the kubelet's message"
        );
        assert!(util::get(&store, "projectedvolumes/d/u1/cfg").is_none());
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj2"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"downwardAPI": {"items": [
                {"path": "x", "fieldRef": {"fieldPath": "metadata.name['a']"}}
            ]}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        let vol = util::get(&store, "pods/d/p").unwrap()["spec"]["volumes"][0].clone();
        assert_eq!(
            vol[reject],
            json!("fieldPath \"metadata.name['a']\" does not support subscript")
        );
    }

    #[tokio::test]
    async fn subscripted_label_projection_publishes_values() {
        let (dir, client, _api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["metadata"]["labels"] = json!({"app": "prod"});
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"downwardAPI": {"items": [
                {"path": "app", "fieldRef": {"fieldPath": "metadata.labels['app']"}},
                {"path": "none", "fieldRef": {"fieldPath": "metadata.labels['nope']"}}
            ]}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").expect("published");
        assert_eq!(cm["data"]["app"], "prod");
        assert_eq!(
            cm["data"]["none"], "",
            "a valid subscript naming an absent label is an empty file, not an error"
        );
    }

    #[tokio::test]
    async fn optional_missing_projected_source_still_publishes() {
        let (dir, client, api) = api_fixture().await;
        let store = MemStore::new(1 << 20, 16);
        let proj = Projector::new(client, dir.path().join("proj"));
        let mut pod = proj_pod();
        pod["spec"]["volumes"][0]["projected"]["sources"] = json!([
            {"secret": {"name": "gone", "optional": true, "items": [{"key": "x", "path": "x"}]}},
            {"downwardAPI": {"items": [{"path": "ns", "fieldRef": {"fieldPath": "metadata.namespace"}}]}}
        ]);
        crate::mirror::admit(&store, &proj, pod).await;
        let cm = util::get(&store, "projectedvolumes/d/u1/cfg").expect("published");
        assert_eq!(cm["data"]["ns"], "d");
        assert!(cm["data"].get("x").is_none());
        let stored = util::get(&store, "pods/d/p").unwrap();
        assert!(stored["spec"]["volumes"][0][PUBLISHED_PROJECTION].is_object());
        assert_eq!(token_posts(&api), 0);
    }

    #[test]
    fn local_projection_roundtrip() {
        let st = MemStore::new(1 << 20, 16);
        let mut d = Map::new();
        d.insert("token".into(), json!("t1"));
        let key = projected_volume_key("d", "u", "v");
        let modes = BTreeMap::from([("token".into(), 0o600)]);
        put_projection(&st, &key, d.clone(), Map::new(), modes);
        d.insert("token".into(), json!("t2"));
        put_projection(&st, &key, d.clone(), Map::new(), BTreeMap::new());
        let c = util::get(&st, &key).unwrap();
        assert_eq!(c["data"]["token"], "t2");
        assert!(c["modes"]["token"].is_null());
        put_projection(
            &st,
            &key,
            d,
            Map::new(),
            BTreeMap::from([("token".into(), 0o400)]),
        );
        assert_eq!(util::get(&st, &key).unwrap()["modes"]["token"], 0o400);
    }
}
