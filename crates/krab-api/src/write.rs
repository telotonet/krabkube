use crate::defaults;
use crate::gc;
use crate::objects_util::{
    is_docker, new_uid, now_rfc3339, rand_u64, random_suffix, set_rv, to_bytes,
};
use crate::patch;
use crate::registry::ResDef;
use crate::status::{self, ApiError};
use bytes::Bytes;
use krab_runtime::policy::dns_label;
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::sync::Arc;

pub const PROTECTED_NAMESPACES: [&str; 4] =
    ["default", "kube-system", "kube-public", "kube-node-lease"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    Main,
    Status,
    Scale,
    Ephemeral,
}

impl Sub {
    pub fn from(s: Option<&str>) -> Sub {
        match s {
            Some("status") => Sub::Status,
            Some("scale") => Sub::Scale,
            Some("ephemeralcontainers") => Sub::Ephemeral,
            _ => Sub::Main,
        }
    }
}

#[derive(Default)]
pub struct Opts {
    pub dry: bool,
    pub manager: Option<String>,
    pub force: bool,
    pub propagation: Option<String>,
    pub allow_host: Arc<Vec<PathBuf>>,
    pub allow_caps: Arc<Vec<String>>,
    pub svc6: Option<Arc<Svc6>>,
}

enum Fail {
    Api(ApiError),
    Same(Bytes),
    Dry(Value),
}

impl From<ApiError> for Fail {
    fn from(e: ApiError) -> Self {
        Fail::Api(e)
    }
}

pub type Out = Result<(u16, Bytes), ApiError>;

pub fn parse_json(body: &[u8]) -> Result<Value, ApiError> {
    let v: Value = serde_json::from_slice(body).map_err(|e| {
        ApiError::bad_request(format!("couldn't get version/kind; json parse error: {e}"))
    })?;
    if !v.is_object() {
        return Err(ApiError::bad_request(
            "the request body must be a JSON object",
        ));
    }
    Ok(v)
}

fn s<'a>(v: &'a Value, p: &str) -> &'a str {
    v.pointer(p).and_then(Value::as_str).unwrap_or("")
}

fn meta(v: &mut Value) -> &mut serde_json::Map<String, Value> {
    if !v.get("metadata").is_some_and(Value::is_object) {
        v["metadata"] = json!({});
    }
    v["metadata"].as_object_mut().unwrap()
}

fn reserved(k: &str) -> bool {
    k.starts_with("krab.io/")
}

fn keep_reserved(m: &mut serde_json::Map<String, Value>, old: Option<&Value>) {
    if let Some(a) = m.get_mut("annotations").and_then(Value::as_object_mut) {
        a.retain(|k, _| !reserved(k));
    }
    let Some(prev) = old
        .and_then(|o| o.pointer("/metadata/annotations"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for (k, v) in prev.iter().filter(|(k, _)| reserved(k)) {
        if !m.get("annotations").is_some_and(Value::is_object) {
            m.insert("annotations".into(), json!({}));
        }
        if let Some(a) = m.get_mut("annotations").and_then(Value::as_object_mut) {
            a.insert(k.clone(), v.clone());
        }
    }
}

fn admit(def: &ResDef, name: &str, o: &Value, opts: &Opts) -> Result<(), ApiError> {
    match defaults::admit(def.kind, o, &opts.allow_host, &opts.allow_caps) {
        Some(msg) => Err(status::forbidden(def, name, &msg)),
        None => Ok(()),
    }
}

fn admit_claims(
    def: &ResDef,
    store: &MemStore,
    ns: Option<&str>,
    name: &str,
    o: &Value,
) -> Result<(), ApiError> {
    for v in o["spec"]["volumes"].as_array().into_iter().flatten() {
        let claim = s(v, "/persistentVolumeClaim/claimName");
        if claim.is_empty() {
            continue;
        }
        let key = format!(
            "persistentvolumeclaims/{}/{}",
            ns.unwrap_or_default(),
            claim
        );
        let Some(b) = store.get(&key) else {
            continue;
        };
        let Ok(pvc) = serde_json::from_slice::<Value>(&b) else {
            continue;
        };
        if !pvc["metadata"]["deletionTimestamp"].is_null() {
            return Err(status::forbidden(
                def,
                name,
                &format!("persistentvolumeclaim \"{claim}\" is being deleted"),
            ));
        }
    }
    Ok(())
}

fn check_type(def: &ResDef, o: &mut Value) -> Result<(), ApiError> {
    if !o.is_object() {
        return Err(ApiError::new(
            422,
            "Invalid",
            "the resulting object must be a JSON object",
        ));
    }
    let av = def.api_version();
    let (got_av, got_kind) = (s(o, "/apiVersion"), s(o, "/kind"));
    if (!got_av.is_empty() && got_av != av) || (!got_kind.is_empty() && got_kind != def.kind) {
        return Err(ApiError::bad_request(format!(
            "the API version in the data ({got_av}) does not match the expected API version ({av})"
        ))
        .with_kind(got_kind, def.kind));
    }
    o["apiVersion"] = json!(av);
    o["kind"] = json!(def.kind);
    Ok(())
}

trait KindMsg {
    fn with_kind(self, got: &str, want: &str) -> Self;
}

impl KindMsg for ApiError {
    fn with_kind(mut self, got: &str, want: &str) -> Self {
        if !got.is_empty() && got != want {
            self.message =
                format!("the kind in the data ({got}) does not match the expected kind ({want})");
        }
        self
    }
}

fn invalid(def: &ResDef, name: &str, causes: Vec<(String, String)>) -> ApiError {
    status::invalid(
        def,
        name,
        causes
            .iter()
            .map(|(f, m)| (f.as_str(), m.clone()))
            .collect(),
    )
}

pub struct SvcUsage {
    ips: HashSet<u32>,
    ips6: HashSet<Ipv6Addr>,
    ports: HashSet<u64>,
}

fn v6_mask(prefix: u8) -> u128 {
    u128::MAX << (128 - prefix as u128)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Svc6 {
    network: Ipv6Addr,
    prefix: u8,
}

impl Svc6 {
    pub fn parse(cidr: &str) -> Result<Svc6, String> {
        let (addr, plen) = cidr
            .split_once('/')
            .ok_or_else(|| format!("invalid CIDR {cidr}: expected ADDRESS/PREFIX"))?;
        let network: Ipv6Addr = addr
            .parse()
            .map_err(|_| format!("invalid CIDR {cidr}: {addr} is not an IPv6 address"))?;
        let prefix: u8 = plen
            .parse()
            .map_err(|_| format!("invalid CIDR {cidr}: prefix is not a number"))?;
        if !(64..=112).contains(&prefix) {
            return Err(format!(
                "invalid CIDR {cidr}: service prefix must be between 64 and 112"
            ));
        }
        if network.to_bits() & v6_mask(prefix) != network.to_bits() {
            return Err(format!("invalid CIDR {cidr}: {addr} has host bits set"));
        }
        let segs = network.segments();
        if network.is_unspecified()
            || network.is_loopback()
            || network.is_multicast()
            || (segs[..5] == [0, 0, 0, 0, 0] && segs[5] == 0xffff)
            || (segs[0] & 0xffc0) == 0xfe80
        {
            return Err(format!(
                "invalid CIDR {cidr}: service addresses must be globally routable unicast"
            ));
        }
        Ok(Svc6 { network, prefix })
    }

    fn contains(&self, a: Ipv6Addr) -> bool {
        a.to_bits() & v6_mask(self.prefix) == self.network.to_bits()
    }

    fn allocate(&self, used: &HashSet<Ipv6Addr>) -> Option<Ipv6Addr> {
        let hosts = (1u128 << (128 - self.prefix as u128)).saturating_sub(2);
        let cap = hosts.min(0xffff);
        if cap == 0 {
            return None;
        }
        let start = (rand_u64() as u128) % cap;
        for i in 0..cap {
            let a = Ipv6Addr::from_bits(self.network.to_bits() | (2 + (start + i) % cap));
            if !used.contains(&a) {
                return Some(a);
            }
        }
        None
    }

    fn range(&self) -> String {
        format!("{}/{}", self.network, self.prefix)
    }
}

const SVC_NET: u32 = 0x0a60_0000;

fn ip_u32(s: &str) -> Option<u32> {
    let p: Vec<u32> = s
        .split('.')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    (p.len() == 4 && p.iter().all(|x| *x < 256)).then(|| p[0] << 24 | p[1] << 16 | p[2] << 8 | p[3])
}

fn ip_str(n: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        n >> 24,
        (n >> 16) & 255,
        (n >> 8) & 255,
        n & 255
    )
}

pub fn svc_usage(store: &MemStore, exclude: &str) -> SvcUsage {
    let mut u = SvcUsage {
        ips: HashSet::new(),
        ips6: HashSet::new(),
        ports: HashSet::new(),
    };
    for (k, b) in store.list("services/").items {
        if &*k == exclude {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&b) else {
            continue;
        };
        if let Some(ip) = ip_u32(s(&v, "/spec/clusterIP")) {
            u.ips.insert(ip);
        }
        for ip in v
            .pointer("/spec/clusterIPs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(a) = ip.as_str().and_then(|x| x.parse::<Ipv6Addr>().ok()) {
                u.ips6.insert(a);
            }
        }
        for p in v
            .pointer("/spec/ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(n) = p.get("nodePort").and_then(Value::as_u64) {
                u.ports.insert(n);
            }
        }
    }
    u
}

fn svc_alloc(
    o: &mut Value,
    old: Option<&Value>,
    used: &SvcUsage,
    net6: Option<&Svc6>,
) -> Result<(), Vec<(String, String)>> {
    let ty = s(o, "/spec/type").to_string();
    if ty == "ExternalName" {
        return Ok(());
    }
    let policy = s(o, "/spec/ipFamilyPolicy").to_string();
    if !policy.is_empty()
        && !matches!(
            policy.as_str(),
            "SingleStack" | "PreferDualStack" | "RequireDualStack"
        )
    {
        return Err(vec![(
            "spec.ipFamilyPolicy".into(),
            format!(
                "Unsupported value: \"{policy}\": supported values: \"SingleStack\", \"PreferDualStack\", \"RequireDualStack\""
            ),
        )]);
    }
    let mut fams: Vec<&str> = Vec::new();
    if let Some(f) = o.pointer("/spec/ipFamilies").filter(|v| !v.is_null()) {
        let list = f.as_array().ok_or_else(|| {
            vec![(
                "spec.ipFamilies".to_string(),
                "Invalid value: must be an array of IP family strings".to_string(),
            )]
        })?;
        for x in list {
            let fam = x.as_str().ok_or_else(|| {
                vec![(
                    "spec.ipFamilies".to_string(),
                    format!("Invalid value: {x}: must be a string"),
                )]
            })?;
            if !matches!(fam, "IPv4" | "IPv6") {
                return Err(vec![(
                    "spec.ipFamilies".into(),
                    format!("Invalid value: \"{fam}\": must be \"IPv4\" or \"IPv6\""),
                )]);
            }
            if fams.contains(&fam) {
                return Err(vec![(
                    "spec.ipFamilies".into(),
                    format!("Duplicate value: \"{fam}\""),
                )]);
            }
            fams.push(fam);
        }
    }
    let mut explicit6: Option<Ipv6Addr> = None;
    if let Some(list) = o.pointer("/spec/clusterIPs").and_then(Value::as_array) {
        for ip in list.iter().filter_map(Value::as_str) {
            if let Ok(a) = ip.parse::<Ipv6Addr>() {
                explicit6 = Some(a);
            }
        }
    }
    let v6_wanted = fams.contains(&"IPv6")
        || explicit6.is_some()
        || matches!(policy.as_str(), "PreferDualStack" | "RequireDualStack");
    if v6_wanted
        && net6.is_none()
        && (policy == "RequireDualStack" || fams.contains(&"IPv6") || explicit6.is_some())
    {
        return Err(vec![(
            "spec.ipFamilies".into(),
            "Invalid value: \"IPv6\": ipfamily IPv6 is not configured on cluster".into(),
        )]);
    }
    if fams.contains(&"IPv6") && !fams.contains(&"IPv4") {
        return Err(vec![(
            "spec.ipFamilies".into(),
            "Invalid value: [\"IPv6\"]: IPv4 must remain the primary IP family".into(),
        )]);
    }
    if policy == "SingleStack" && fams.len() > 1 {
        return Err(vec![(
            "spec.ipFamilyPolicy".into(),
            "Invalid value: \"SingleStack\": cannot be used with more than one IP family".into(),
        )]);
    }
    let dual = v6_wanted && net6.is_some();
    let new_ip = s(o, "/spec/clusterIP").to_string();
    let old_ip = old.map(|v| s(v, "/spec/clusterIP").to_string());
    let ip = match (&old_ip, new_ip.as_str()) {
        (Some(oi), "") if !oi.is_empty() => oi.clone(),
        (Some(oi), ni) if !oi.is_empty() && ni != oi => {
            return Err(vec![(
                "spec.clusterIPs[0]".into(),
                format!("Invalid value: []string{{\"{ni}\"}}: may not change once set"),
            )]);
        }
        (_, "None") => "None".into(),
        (Some(oi), _) if !oi.is_empty() => oi.clone(),
        (_, "") => {
            let start = (rand_u64() % 0xfffc) as u32;
            let mut found = None;
            for i in 0..0xffffu32 {
                let host = (start + i) % 0x10000;
                if host < 2 || host == 10 || host == 0xffff {
                    continue;
                }
                if !used.ips.contains(&(SVC_NET | host)) {
                    found = Some(SVC_NET | host);
                    break;
                }
            }
            match found {
                Some(n) => ip_str(n),
                None => {
                    return Err(vec![(
                        "spec.clusterIPs".into(),
                        "Internal error: range is full".into(),
                    )]);
                }
            }
        }
        (_, ni) => match ip_u32(ni) {
            Some(n) if n & 0xffff_0000 != SVC_NET => {
                return Err(vec![(
                    "spec.clusterIPs".into(),
                    format!(
                        "Invalid value: []string{{\"{ni}\"}}: failed to allocate IP {ni}: the provided IP ({ni}) is not in the valid range. The range of valid IPs is 10.96.0.0/16"
                    ),
                )]);
            }
            Some(n) if used.ips.contains(&n) => {
                return Err(vec![(
                    "spec.clusterIPs".into(),
                    format!(
                        "Invalid value: []string{{\"{ni}\"}}: failed to allocate IP {ni}: provided IP is already allocated"
                    ),
                )]);
            }
            Some(_) => ni.to_string(),
            None => {
                return Err(vec![(
                    "spec.clusterIPs[0]".into(),
                    format!("Invalid value: \"{ni}\": must be a valid IP address"),
                )]);
            }
        },
    };
    let old6 = old.and_then(|v| {
        v.pointer("/spec/clusterIPs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(|x| x.parse::<Ipv6Addr>().ok())
    });
    let ip6 = match (old6, dual, ip.as_str()) {
        (Some(a), true, _) => {
            if let Some(x) = explicit6.filter(|x| *x != a) {
                return Err(vec![(
                    "spec.clusterIPs[1]".into(),
                    format!("Invalid value: []string{{\"{x}\"}}: may not change once set"),
                )]);
            }
            Some(a)
        }
        (Some(_), false, _) => None,
        (None, true, "None") => None,
        (None, true, _) => {
            let n = net6.unwrap();
            match explicit6 {
                Some(x) => {
                    if !n.contains(x) {
                        return Err(vec![(
                            "spec.clusterIPs".into(),
                            format!(
                                "Invalid value: []string{{\"{x}\"}}: failed to allocate IP {x}: the provided IP ({x}) is not in the valid range. The range of valid IPs is {}",
                                n.range()
                            ),
                        )]);
                    }
                    if used.ips6.contains(&x) {
                        return Err(vec![(
                            "spec.clusterIPs".into(),
                            format!(
                                "Invalid value: []string{{\"{x}\"}}: failed to allocate IP {x}: provided IP is already allocated"
                            ),
                        )]);
                    }
                    Some(x)
                }
                None => Some(n.allocate(&used.ips6).ok_or_else(|| {
                    vec![(
                        "spec.clusterIPs".into(),
                        "Internal error: range is full".into(),
                    )]
                })?),
            }
        }
        (None, false, _) => None,
    };
    let spec = o["spec"].as_object_mut().unwrap();
    spec.insert("clusterIP".into(), json!(ip));
    let mut cluster_ips = vec![json!(ip)];
    if let Some(a) = ip6 {
        cluster_ips.push(json!(a.to_string()));
    }
    spec.insert("clusterIPs".into(), json!(cluster_ips));
    if dual {
        spec.insert("ipFamilies".into(), json!(["IPv4", "IPv6"]));
        spec.insert(
            "ipFamilyPolicy".into(),
            json!(if policy.is_empty() {
                "PreferDualStack"
            } else {
                policy.as_str()
            }),
        );
    } else {
        spec.entry("ipFamilies").or_insert_with(|| json!(["IPv4"]));
        spec.entry("ipFamilyPolicy")
            .or_insert_with(|| json!("SingleStack"));
    }
    if ty == "NodePort" || ty == "LoadBalancer" {
        let old_ports: Vec<Value> = old
            .and_then(|v| v.pointer("/spec/ports"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut taken: HashSet<u64> = HashSet::new();
        let mut errs = Vec::new();
        if let Some(ports) = spec.get_mut("ports").and_then(Value::as_array_mut) {
            for (i, p) in ports
                .iter_mut()
                .enumerate()
                .filter_map(|(i, p)| Some((i, p.as_object_mut()?)))
            {
                let want = p.get("nodePort").and_then(Value::as_u64);
                let prev = old_ports
                    .iter()
                    .find(|q| {
                        q.get("port") == p.get("port") && q.get("protocol") == p.get("protocol")
                    })
                    .and_then(|q| q.get("nodePort"))
                    .and_then(Value::as_u64);
                let n = match want.or(prev) {
                    Some(n) if used.ports.contains(&n) || taken.contains(&n) => {
                        errs.push((
                            format!("spec.ports[{i}].nodePort"),
                            format!("Invalid value: {n}: provided port is already allocated"),
                        ));
                        continue;
                    }
                    Some(n) if !(30000..=32767).contains(&n) => {
                        errs.push((format!("spec.ports[{i}].nodePort"), format!("Invalid value: {n}: provided port is not in the valid range. The range of valid ports is 30000-32767")));
                        continue;
                    }
                    Some(n) => n,
                    None => {
                        let start = rand_u64() % 2768;
                        match (0..2768u64)
                            .map(|j| 30000 + (start + j) % 2768)
                            .find(|n| !used.ports.contains(n) && !taken.contains(n))
                        {
                            Some(n) => n,
                            None => {
                                errs.push((
                                    format!("spec.ports[{i}].nodePort"),
                                    "Internal error: range is full".into(),
                                ));
                                continue;
                            }
                        }
                    }
                };
                taken.insert(n);
                p.insert("nodePort".into(), json!(n));
            }
        }
        if !errs.is_empty() {
            return Err(errs);
        }
    }
    Ok(())
}

fn ns_exists(store: &MemStore, ns: &str) -> bool {
    store.get(&format!("namespaces/{ns}")).is_some()
}

pub fn create(store: &MemStore, def: &ResDef, ns: Option<&str>, mut o: Value, opts: &Opts) -> Out {
    check_type(def, &mut o)?;
    let m = meta(&mut o);
    if def.namespaced {
        let ns = ns.ok_or_else(ApiError::not_found_path)?;
        let given = m.get("namespace").and_then(Value::as_str).unwrap_or("");
        if !given.is_empty() && given != ns {
            return Err(ApiError::bad_request(
                "the namespace of the provided object does not match the namespace sent on the request",
            ));
        }
        m.insert("namespace".into(), json!(ns));
        if !ns_exists(store, ns) {
            return Err(status::namespace_not_found(ns));
        }
    } else {
        m.remove("namespace");
    }
    for k in [
        "uid",
        "resourceVersion",
        "creationTimestamp",
        "deletionTimestamp",
        "deletionGracePeriodSeconds",
        "generation",
        "selfLink",
    ] {
        m.remove(k);
    }
    keep_reserved(m, None);
    let gen_name = m
        .get("generateName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut name = m
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        if gen_name.is_empty() {
            return Err(invalid(
                def,
                "",
                vec![(
                    "metadata.name".into(),
                    "Required value: name or generateName is required".into(),
                )],
            ));
        }
        for _ in 0..16 {
            name = format!("{gen_name}{}", random_suffix(5));
            if store.get(&def.key(ns, &name)).is_none() {
                break;
            }
        }
        m.insert("name".into(), json!(name));
    }
    if let Some(e) = defaults::validate_name(def.kind, &name) {
        return Err(invalid(def, &name, vec![("metadata.name".into(), e)]));
    }
    if let Some(st) = defaults::initial_status(def.kind) {
        o["status"] = st;
    }
    defaults::apply(def.kind, &mut o);
    let errs = defaults::validate(def.kind, &o);
    if !errs.is_empty() {
        return Err(invalid(def, &name, errs));
    }
    admit(def, &name, &o, opts)?;
    if def.kind == "Pod" {
        admit_claims(def, store, ns, &name, &o)?;
    }
    let key = def.key(ns, &name);
    if def.kind == "Service" {
        if !o.get("spec").is_some_and(Value::is_object) {
            o["spec"] = json!({});
        }
        svc_alloc(&mut o, None, &svc_usage(store, &key), opts.svc6.as_deref())
            .map_err(|e| invalid(def, &name, e))?;
    }
    let m = meta(&mut o);
    m.insert("uid".into(), json!(new_uid()));
    m.insert("creationTimestamp".into(), json!(now_rfc3339()));
    if defaults::has_generation(def.kind) {
        m.insert("generation".into(), json!(1));
    }
    if opts.dry {
        if store.get(&key).is_some() {
            return Err(status::already_exists(def, &name));
        }
        return Ok((201, to_bytes(&o)));
    }
    let (_, b) = store.put_checked(&key, |cur, rev| {
        if cur.is_some() {
            return Err(status::already_exists(def, &name));
        }
        set_rv(&mut o, rev);
        Ok(to_bytes(&o))
    })?;
    Ok((201, b))
}

fn compose(
    def: &ResDef,
    sub: Sub,
    old: &Value,
    mut new: Value,
    name: &str,
) -> Result<Value, ApiError> {
    let want_rv = s(&new, "/metadata/resourceVersion");
    if !want_rv.is_empty() && want_rv != s(old, "/metadata/resourceVersion") {
        return Err(status::stale(def, name));
    }
    let want_uid = s(&new, "/metadata/uid");
    if !want_uid.is_empty() && want_uid != s(old, "/metadata/uid") {
        return Err(status::conflict(
            def,
            name,
            &format!(
                "Precondition failed: UID in precondition: {want_uid}, UID in object meta: {}",
                s(old, "/metadata/uid")
            ),
        ));
    }
    match sub {
        Sub::Status => {
            let Some(st) = new.get("status").filter(|v| !v.is_null()) else {
                return Err(invalid(
                    def,
                    name,
                    vec![(
                        "status".into(),
                        "Required value: a status must be provided on the status subresource"
                            .into(),
                    )],
                ));
            };
            let mut res = old.clone();
            res["status"] = st.clone();
            Ok(res)
        }
        Sub::Scale => {
            let r = new.pointer("/spec/replicas").cloned().unwrap_or(json!(0));
            if r.as_i64().is_none_or(|n| n < 0) {
                return Err(invalid(
                    def,
                    name,
                    vec![(
                        "spec.replicas".into(),
                        format!("Invalid value: {r}: must be greater than or equal to 0"),
                    )],
                ));
            }
            let mut res = old.clone();
            if res.pointer("/spec/replicas") != Some(&r) {
                res["spec"]["replicas"] = r;
                let g = res
                    .pointer("/metadata/generation")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                res["metadata"]["generation"] = json!(g + 1);
            }
            Ok(res)
        }
        Sub::Ephemeral => {
            let field = "spec.ephemeralContainers";
            let bad = |msg: String| invalid(def, name, vec![(field.into(), msg)]);
            let want = new
                .get("ephemeralContainers")
                .or_else(|| new.pointer("/spec/ephemeralContainers"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let Some(want) = want.as_array() else {
                return Err(bad("Invalid value: must be an array".into()));
            };
            let cur = old
                .pointer("/spec/ephemeralContainers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut taken: Vec<String> = ["containers", "initContainers"]
                .iter()
                .flat_map(|f| old.pointer(&format!("/spec/{f}")))
                .filter_map(Value::as_array)
                .flatten()
                .map(|c| s(c, "/name").to_string())
                .collect();
            taken.extend(cur.iter().map(|c| s(c, "/name").to_string()));
            for prev in &cur {
                let cn = s(prev, "/name");
                let Some(now) = want.iter().find(|x| s(x, "/name") == cn) else {
                    return Err(bad(format!(
                        "Invalid value: \"{cn}\": ephemeral containers may not be removed after creation"
                    )));
                };
                if now != prev {
                    return Err(bad(format!(
                        "Invalid value: \"{cn}\": ephemeral containers may not be updated after creation"
                    )));
                }
            }
            for c in want {
                let cn = s(c, "/name");
                if cn.is_empty() {
                    return Err(bad("spec.ephemeralContainers[].name: required value".into()));
                }
                if cur.iter().any(|p| s(p, "/name") == cn) {
                    continue;
                }
                if taken.iter().any(|t| t == cn) {
                    return Err(bad(format!(
                        "Invalid value: \"{cn}\": container name conflicts with an existing container in this pod"
                    )));
                }
                if !dns_label(cn) {
                    return Err(bad(format!(
                        "Invalid value: \"{cn}\": must be a lowercase RFC 1123 label"
                    )));
                }
                taken.push(cn.to_string());
                if s(c, "/image").is_empty() {
                    return Err(bad(format!(
                        "Invalid value: \"{cn}\": image: required value"
                    )));
                }
            }
            let mut res = old.clone();
            res["spec"]["ephemeralContainers"] = json!(want);
            Ok(res)
        }
        Sub::Main => {
            check_type(def, &mut new)?;
            let m = meta(&mut new);
            let got = m.get("name").and_then(Value::as_str).unwrap_or("");
            if got.is_empty() {
                m.insert("name".into(), json!(name));
            } else if got != name {
                return Err(ApiError::bad_request(format!(
                    "the name of the object ({got}) does not match the name on the URL ({name})"
                )));
            }
            let old_ns = s(old, "/metadata/namespace");
            let got_ns = m.get("namespace").and_then(Value::as_str).unwrap_or("");
            if !got_ns.is_empty() && got_ns != old_ns {
                return Err(ApiError::bad_request(
                    "the namespace of the provided object does not match the namespace sent on the request",
                ));
            }
            for k in [
                "namespace",
                "uid",
                "creationTimestamp",
                "deletionTimestamp",
                "deletionGracePeriodSeconds",
                "generation",
            ] {
                match old.pointer(&format!("/metadata/{k}")) {
                    Some(v) => {
                        m.insert(k.into(), v.clone());
                    }
                    None => {
                        m.remove(k);
                    }
                }
            }
            if !m.contains_key("managedFields")
                && let Some(mf) = old.pointer("/metadata/managedFields")
            {
                m.insert("managedFields".into(), mf.clone());
            }
            keep_reserved(m, Some(old));
            if def.has_sub("status") {
                match old.get("status") {
                    Some(st) => new["status"] = st.clone(),
                    None => {
                        new.as_object_mut().unwrap().remove("status");
                    }
                }
            }
            defaults::apply(def.kind, &mut new);
            let errs = defaults::validate(def.kind, &new);
            if !errs.is_empty() {
                return Err(invalid(def, name, errs));
            }
            if defaults::has_generation(def.kind) && old.get("spec") != new.get("spec") {
                let g = old
                    .pointer("/metadata/generation")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                new["metadata"]["generation"] = json!(g + 1);
            }
            Ok(new)
        }
    }
}

pub fn scale_view(o: &Value) -> Value {
    let mut sel: Vec<String> = o
        .pointer("/spec/selector/matchLabels")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                .collect()
        })
        .unwrap_or_default();
    sel.sort();
    let m = &o["metadata"];
    json!({
        "kind": "Scale",
        "apiVersion": "autoscaling/v1",
        "metadata": {"name": m["name"], "namespace": m["namespace"], "uid": m["uid"], "resourceVersion": m["resourceVersion"], "creationTimestamp": m["creationTimestamp"]},
        "spec": {"replicas": o.pointer("/spec/replicas").cloned().unwrap_or(json!(0))},
        "status": {"replicas": o.pointer("/status/replicas").cloned().unwrap_or(json!(0)), "selector": sel.join(",")}
    })
}

fn finish(sub: Sub, b: Bytes) -> Bytes {
    if sub != Sub::Scale {
        return b;
    }
    serde_json::from_slice::<Value>(&b)
        .map(|v| to_bytes(&scale_view(&v)))
        .unwrap_or(b)
}

fn update_with(
    store: &MemStore,
    def: &ResDef,
    ns: Option<&str>,
    name: &str,
    sub: Sub,
    opts: &Opts,
    f: impl FnOnce(&Value) -> Result<Value, ApiError>,
) -> Out {
    let key = def.key(ns, name);
    let used = (def.kind == "Service").then(|| svc_usage(store, &key));
    let r = store.put_checked(&key, |cur, rev| {
        let cur = cur.ok_or_else(|| status::not_found(def, name))?;
        let old: Value = serde_json::from_slice(cur)
            .map_err(|_| ApiError::new(500, "InternalError", "corrupt object"))?;
        if is_docker(&old) {
            return Err(Fail::Api(status::forbidden(
                def,
                name,
                "object is managed by Docker (krab.io/source=docker) and is read-only",
            )));
        }
        let new = f(&old)?;
        if !new.is_object() {
            return Err(Fail::Api(ApiError::new(
                422,
                "Invalid",
                "the resulting object must be a JSON object",
            )));
        }
        let mut res = compose(def, sub, &old, new, name)?;
        if sub == Sub::Main {
            admit(def, name, &res, opts)?;
        } else {
            let errs = defaults::validate_shape(&res);
            if !errs.is_empty() {
                return Err(Fail::Api(invalid(def, name, errs)));
            }
        }
        if let Some(u) = &used {
            if !res.get("spec").is_some_and(Value::is_object) {
                res["spec"] = json!({});
            }
            svc_alloc(&mut res, Some(&old), u, opts.svc6.as_deref())
                .map_err(|e| invalid(def, name, e))?;
        }
        let mut cmp = res.clone();
        set_rv(&mut cmp, 0);
        let mut oc = old.clone();
        set_rv(&mut oc, 0);
        if cmp == oc {
            return Err(Fail::Same(cur.clone()));
        }
        if opts.dry {
            return Err(Fail::Dry(res));
        }
        set_rv(&mut res, rev);
        Ok(to_bytes(&res))
    });
    match r {
        Ok((_, b)) => Ok((200, finish(sub, b))),
        Err(Fail::Same(b)) => Ok((200, finish(sub, b))),
        Err(Fail::Dry(v)) => Ok((200, finish(sub, to_bytes(&v)))),
        Err(Fail::Api(e)) => Err(e),
    }
}

pub fn update(
    store: &MemStore,
    def: &ResDef,
    ns: Option<&str>,
    name: &str,
    sub: Sub,
    body: Value,
    opts: &Opts,
) -> Out {
    if sub == Sub::Scale {
        let k = s(&body, "/kind");
        if !k.is_empty() && k != "Scale" {
            return Err(ApiError::bad_request(format!(
                "the kind in the data ({k}) does not match the expected kind (Scale)"
            )));
        }
        let rv = body.pointer("/metadata/resourceVersion").cloned();
        return update_with(store, def, ns, name, sub, opts, move |_| {
            let mut b = body;
            if let Some(rv) = rv {
                b["metadata"]["resourceVersion"] = rv;
            }
            Ok(b)
        });
    }
    if sub == Sub::Ephemeral {
        let k = s(&body, "/kind");
        if !k.is_empty() && !matches!(k, "Pod" | "EphemeralContainers") {
            return Err(ApiError::bad_request(format!(
                "the kind in the data ({k}) does not match the expected kind (Pod)"
            )));
        }
    }
    update_with(store, def, ns, name, sub, opts, move |_| Ok(body))
}

fn ssa_err(e: String) -> ApiError {
    if e.to_lowercase().contains("conflict") {
        ApiError::new(409, "Conflict", e)
    } else {
        ApiError::new(422, "Invalid", e)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn patch(
    store: &MemStore,
    def: &ResDef,
    ns: Option<&str>,
    name: &str,
    sub: Sub,
    ctype: &str,
    body: &[u8],
    opts: &Opts,
) -> Out {
    let base = ctype.split(';').next().unwrap_or("").trim();
    let pkind = if sub == Sub::Scale { "Scale" } else { def.kind };
    let view = move |old: &Value| -> Value {
        if sub == Sub::Scale {
            scale_view(old)
        } else {
            old.clone()
        }
    };
    let bad = |e: String| ApiError::new(422, "Invalid", e);
    match base {
        "application/json-patch+json" => {
            let ops: Value =
                serde_json::from_slice(body).map_err(|e| ApiError::bad_request(e.to_string()))?;
            update_with(store, def, ns, name, sub, opts, |old| {
                let mut t = view(old);
                patch::json_patch(&mut t, &ops).map_err(bad)?;
                Ok(t)
            })
        }
        "application/merge-patch+json" => {
            let p = parse_json(body)?;
            update_with(store, def, ns, name, sub, opts, |old| {
                let mut t = view(old);
                patch::json_merge_patch(&mut t, &p);
                Ok(t)
            })
        }
        "application/strategic-merge-patch+json" => {
            let p = parse_json(body)?;
            update_with(store, def, ns, name, sub, opts, |old| {
                let mut t = view(old);
                patch::strategic_merge_patch(pkind, &mut t, &p).map_err(bad)?;
                Ok(t)
            })
        }
        "application/apply-patch+yaml" | "application/apply-patch+json" => {
            let applied: Value = serde_json::from_slice(body).map_err(|_| {
                ApiError::unsupported_media(
                    "krab accepts application/apply-patch+yaml only as JSON-compatible YAML (kubectl --server-side sends JSON); convert the manifest to JSON",
                )
            })?;
            if !applied.is_object() {
                return Err(ApiError::bad_request(
                    "the applied configuration must be an object",
                ));
            }
            let manager = opts
                .manager
                .clone()
                .filter(|m| !m.is_empty())
                .ok_or_else(|| ApiError::bad_request("PATCH, application/apply-patch+yaml requests must include a fieldManager query parameter"))?;
            let apply = |live: Option<&Value>| {
                if opts.force {
                    patch::apply_patch_force(pkind, &manager, live, &applied)
                } else {
                    patch::apply_patch(pkind, &manager, live, &applied)
                }
            };
            if sub == Sub::Main && store.get(&def.key(ns, name)).is_none() {
                let o = apply(None).map_err(ssa_err)?;
                let got = s(&o, "/metadata/name");
                if !got.is_empty() && got != name {
                    return Err(ApiError::bad_request(format!(
                        "the name of the object ({got}) does not match the name on the URL ({name})"
                    )));
                }
                let mut o = o;
                meta(&mut o).insert("name".into(), json!(name));
                return create(store, def, ns, o, opts);
            }
            update_with(store, def, ns, name, sub, opts, |old| {
                if sub == Sub::Scale {
                    let mut t = view(old);
                    patch::json_merge_patch(&mut t, &applied);
                    return Ok(t);
                }
                apply(Some(old)).map_err(ssa_err)
            })
        }
        _ => Err(ApiError::unsupported_media(format!(
            "the body of the request was in an unknown format - accepted media types include: application/json-patch+json, application/merge-patch+json, application/apply-patch+yaml, application/strategic-merge-patch+json (got {base:?})"
        ))),
    }
}

pub fn delete_opts(body: &[u8], opts: &mut Opts) -> (Option<String>, Option<String>) {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if let Some(p) = v.get("propagationPolicy").and_then(Value::as_str) {
        opts.propagation = Some(p.to_string());
    }
    if v.get("dryRun")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|x| x == "All"))
    {
        opts.dry = true;
    }
    (
        v.pointer("/preconditions/uid")
            .and_then(Value::as_str)
            .map(String::from),
        v.pointer("/preconditions/resourceVersion")
            .and_then(Value::as_str)
            .map(String::from),
    )
}

pub fn delete(
    store: &MemStore,
    def: &ResDef,
    ns: Option<&str>,
    name: &str,
    opts: &Opts,
    pre: (Option<String>, Option<String>),
) -> Out {
    if def.kind == "Namespace" && PROTECTED_NAMESPACES.contains(&name) {
        return Err(status::forbidden(
            def,
            name,
            "this namespace may not be deleted",
        ));
    }
    let key = def.key(ns, name);
    let check = |old: &Value| -> Result<(), ApiError> {
        if is_docker(old) {
            return Err(status::forbidden(
                def,
                name,
                "object is managed by Docker (krab.io/source=docker) and is read-only",
            ));
        }
        if let Some(u) = &pre.0
            && u != s(old, "/metadata/uid")
        {
            return Err(status::conflict(
                def,
                name,
                &format!(
                    "Precondition failed: UID in precondition: {u}, UID in object meta: {}",
                    s(old, "/metadata/uid")
                ),
            ));
        }
        if let Some(rv) = &pre.1
            && rv != s(old, "/metadata/resourceVersion")
        {
            return Err(status::conflict(
                def,
                name,
                &format!(
                    "Precondition failed: ResourceVersion in precondition: {rv}, ResourceVersion in object meta: {}",
                    s(old, "/metadata/resourceVersion")
                ),
            ));
        }
        Ok(())
    };
    let mark = |v: &mut Value| {
        if def.kind == "Namespace" {
            v["metadata"]["deletionTimestamp"] = json!(now_rfc3339());
            v["status"] = json!({"phase": "Terminating"});
        }
    };
    if opts.dry {
        let b = store
            .get(&key)
            .ok_or_else(|| status::not_found(def, name))?;
        let mut v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        check(&v)?;
        mark(&mut v);
        return Ok((200, to_bytes(&v)));
    }
    if opts.propagation.as_deref() == Some("Orphan")
        && let Some(b) = store.get(&key)
    {
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        check(&v)?;
        gc::orphan(store, s(&v, "/metadata/uid"));
    }
    if def.kind == "PersistentVolumeClaim"
        && let Some(b) = store.get(&key)
        && let Ok(v) = serde_json::from_slice::<Value>(&b)
        && v.pointer("/metadata/finalizers")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        check(&v)?;
        let (_, b) = store.put_checked(&key, |cur, rev| {
            let cur = cur.ok_or_else(|| status::not_found(def, name))?;
            let mut v: Value = serde_json::from_slice(cur)
                .map_err(|_| ApiError::new(500, "InternalError", "corrupt object"))?;
            if v["metadata"]["deletionTimestamp"].is_null() {
                v["metadata"]["deletionTimestamp"] = json!(now_rfc3339());
                v["metadata"]["deletionGracePeriodSeconds"] = json!(0);
            }
            set_rv(&mut v, rev);
            Ok(to_bytes(&v))
        })?;
        return Ok((200, b));
    }
    let r = store.delete_checked(&key, |old, rev| {
        let mut v: Value = serde_json::from_slice(old)
            .map_err(|_| ApiError::new(500, "InternalError", "corrupt object"))?;
        check(&v)?;
        mark(&mut v);
        set_rv(&mut v, rev);
        Ok(to_bytes(&v))
    })?;
    let Some((_, b)) = r else {
        return Err(status::not_found(def, name));
    };
    if def.kind == "Namespace" {
        gc::delete_namespace_contents(store, name);
    }
    Ok((200, b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::find;

    fn store() -> std::sync::Arc<MemStore> {
        let s = MemStore::new(1 << 20, 16);
        s.put("namespaces/d", |_| Bytes::from_static(b"{}"));
        s
    }

    #[test]
    fn pvc_defaults_and_deletion_protection() {
        let st = store();
        let d = find("", "v1", "persistentvolumeclaims").unwrap();
        let bad = json!({"metadata": {"name": "data"}, "spec": {}});
        assert_eq!(
            create(&st, d, Some("d"), bad, &Opts::default())
                .unwrap_err()
                .code,
            422
        );
        let o = json!({"metadata": {"name": "data"}, "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}});
        let (_, b) = create(&st, d, Some("d"), o, &Opts::default()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            v["metadata"]["finalizers"],
            json!(["kubernetes.io/pvc-protection"])
        );
        assert_eq!(v["status"]["phase"], "Pending");
        assert_eq!(v["spec"]["volumeMode"], "Filesystem");
        let (code, b) = delete(&st, d, Some("d"), "data", &Opts::default(), (None, None)).unwrap();
        assert_eq!(code, 200);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert!(v["metadata"]["deletionTimestamp"].is_string());
        let kept: Value =
            serde_json::from_slice(&st.get("persistentvolumeclaims/d/data").unwrap()).unwrap();
        assert_eq!(
            kept["metadata"]["deletionTimestamp"],
            v["metadata"]["deletionTimestamp"]
        );
        let sc = find("storage.k8s.io", "v1", "storageclasses").unwrap();
        let (_, b) = create(
            &st,
            sc,
            None,
            json!({"metadata": {"name": "fast"}, "provisioner": "krab.io/local-path"}),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["reclaimPolicy"], "Delete");
        assert!(
            create(
                &st,
                sc,
                None,
                json!({"metadata": {"name": "x"}}),
                &Opts::default()
            )
            .is_err()
        );
    }

    #[test]
    fn pods_reject_a_claim_being_deleted() {
        let st = store();
        let d = find("", "v1", "persistentvolumeclaims").unwrap();
        let p = find("", "v1", "pods").unwrap();
        st.put("namespaces/e", |_| Bytes::from_static(b"{}"));
        create(
            &st,
            d,
            Some("d"),
            json!({"metadata": {"name": "data"}, "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}}),
            &Opts::default(),
        )
        .unwrap();
        let pod = |name: &str, claim: &str| json!({"metadata": {"name": name}, "spec": {"containers": [{"name": "c", "image": "x"}], "volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": claim}}]}});
        create(&st, p, Some("d"), pod("one", "data"), &Opts::default()).unwrap();
        delete(&st, d, Some("d"), "data", &Opts::default(), (None, None)).unwrap();
        let e = create(&st, p, Some("d"), pod("two", "data"), &Opts::default()).unwrap_err();
        assert_eq!(e.code, 403);
        assert_eq!(e.reason, "Forbidden");
        assert!(
            e.message
                .contains("persistentvolumeclaim \"data\" is being deleted"),
            "{}",
            e.message
        );
        create(&st, p, Some("d"), pod("three", "ghost"), &Opts::default()).unwrap();
        create(&st, p, Some("e"), pod("four", "data"), &Opts::default()).unwrap();
    }

    #[test]
    fn create_update_conflict_generation() {
        let st = store();
        let d = find("apps", "v1", "deployments").unwrap();
        let o = json!({"metadata": {"name": "web"}, "spec": {"selector": {"matchLabels": {"a": "b"}}, "template": {"metadata": {"labels": {"a": "b"}}, "spec": {"containers": [{"name": "c", "image": "nginx:1"}]}}}});
        let (c, b) = create(&st, d, Some("d"), o.clone(), &Opts::default()).unwrap();
        assert_eq!(c, 201);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["metadata"]["generation"], 1);
        assert_eq!(
            create(&st, d, Some("d"), o.clone(), &Opts::default())
                .unwrap_err()
                .code,
            409
        );
        let mut u = v.clone();
        u["spec"]["replicas"] = json!(3);
        let (_, b2) = update(
            &st,
            d,
            Some("d"),
            "web",
            Sub::Main,
            u.clone(),
            &Opts::default(),
        )
        .unwrap();
        let v2: Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(v2["metadata"]["generation"], 2);
        let e = update(&st, d, Some("d"), "web", Sub::Main, u, &Opts::default()).unwrap_err();
        assert_eq!(e.reason, "Conflict");
        let rev = st.rev();
        update(
            &st,
            d,
            Some("d"),
            "web",
            Sub::Main,
            v2.clone(),
            &Opts::default(),
        )
        .unwrap();
        assert_eq!(st.rev(), rev);
    }

    #[test]
    fn service_ip_unique() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        let mut ips = HashSet::new();
        for i in 0..20 {
            let o =
                json!({"metadata": {"name": format!("s{i}")}, "spec": {"ports": [{"port": 80}]}});
            let (_, b) = create(&st, d, Some("d"), o, &Opts::default()).unwrap();
            let v: Value = serde_json::from_slice(&b).unwrap();
            assert!(ips.insert(v["spec"]["clusterIP"].as_str().unwrap().to_string()));
        }
        let o = json!({"metadata": {"name": "x"}, "spec": {"clusterIP": ips.iter().next().unwrap(), "ports": [{"port": 80}]}});
        assert_eq!(
            create(&st, d, Some("d"), o, &Opts::default())
                .unwrap_err()
                .code,
            422
        );
    }

    fn svc6() -> Arc<Svc6> {
        Arc::new(Svc6::parse("fd00:10:96::/112").unwrap())
    }

    fn dual_opts() -> Opts {
        Opts {
            svc6: Some(svc6()),
            ..Default::default()
        }
    }

    #[test]
    fn svc6_parses_only_usable_service_cidrs() {
        assert!(Svc6::parse("fd00:10:96::/112").is_ok());
        assert!(Svc6::parse("2000::/64").is_ok());
        assert!(Svc6::parse("fd00:10:96::").is_err());
        assert!(Svc6::parse("10.96.0.0/16").is_err());
        assert!(Svc6::parse("fd00:10:96::1/112").is_err());
        assert!(Svc6::parse("fd00:10:96::/63").is_err());
        assert!(Svc6::parse("fe80::/64").is_err());
        assert!(Svc6::parse("ff00::/64").is_err());
        assert!(Svc6::parse("::/64").is_err());
        assert!(Svc6::parse("::1/126").is_err());
        assert!(Svc6::parse("::ffff:1.2.3.4/96").is_err());
    }

    #[test]
    fn dual_service_allocates_second_cluster_ip() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        let o = json!({"metadata": {"name": "s"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack"}});
        let (_, b) = create(&st, d, Some("d"), o, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        let ips = v["spec"]["clusterIPs"].as_array().unwrap();
        assert_eq!(ips.len(), 2);
        assert!(ips[0].as_str().unwrap().starts_with("10.96."));
        assert_eq!(v["spec"]["clusterIP"], ips[0]);
        assert_eq!(v["spec"]["ipFamilies"], json!(["IPv4", "IPv6"]));
        assert_eq!(v["spec"]["ipFamilyPolicy"], "PreferDualStack");
        let net = Svc6::parse("fd00:10:96::/112").unwrap();
        let mut sixes = HashSet::new();
        sixes.insert(ips[1].as_str().unwrap().parse::<Ipv6Addr>().unwrap());
        for i in 0..20 {
            let o = json!({"metadata": {"name": format!("s{i}")}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "RequireDualStack"}});
            let (_, b) = create(&st, d, Some("d"), o, &dual_opts()).unwrap();
            let v: Value = serde_json::from_slice(&b).unwrap();
            let a: Ipv6Addr = v["spec"]["clusterIPs"][1]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(net.contains(a));
            assert!(sixes.insert(a));
        }
    }

    #[test]
    fn single_stack_objects_unchanged_with_service6() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        let o = json!({"metadata": {"name": "s"}, "spec": {"ports": [{"port": 80}]}});
        let (_, b) = create(&st, d, Some("d"), o, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["spec"]["clusterIPs"].as_array().unwrap().len(), 1);
        assert_eq!(v["spec"]["clusterIPs"][0], v["spec"]["clusterIP"]);
        assert_eq!(v["spec"]["ipFamilies"], json!(["IPv4"]));
        assert_eq!(v["spec"]["ipFamilyPolicy"], "SingleStack");
    }

    #[test]
    fn v6_requests_need_the_service_range() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        let fams = json!({"metadata": {"name": "a"}, "spec": {"ports": [{"port": 80}], "ipFamilies": ["IPv4", "IPv6"]}});
        let e = create(&st, d, Some("d"), fams, &Opts::default()).unwrap_err();
        assert_eq!(e.code, 422);
        assert!(e.message.contains("not configured"));
        let req = json!({"metadata": {"name": "b"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "RequireDualStack"}});
        assert_eq!(
            create(&st, d, Some("d"), req, &Opts::default())
                .unwrap_err()
                .code,
            422
        );
        let pref = json!({"metadata": {"name": "c"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack"}});
        let (_, b) = create(&st, d, Some("d"), pref, &Opts::default()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["spec"]["clusterIPs"].as_array().unwrap().len(), 1);
        assert_eq!(v["spec"]["ipFamilyPolicy"], "PreferDualStack");
    }

    #[test]
    fn bad_family_and_policy_values_rejected() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        for (name, spec) in [
            ("a", json!({"ports": [{"port": 80}], "ipFamilies": ["IPX"]})),
            (
                "b",
                json!({"ports": [{"port": 80}], "ipFamilies": ["IPv4", "IPv4"]}),
            ),
            (
                "c",
                json!({"ports": [{"port": 80}], "ipFamilyPolicy": "DualStack"}),
            ),
            (
                "d",
                json!({"ports": [{"port": 80}], "ipFamilies": ["IPv4", "IPv6"], "ipFamilyPolicy": "SingleStack"}),
            ),
            (
                "e",
                json!({"ports": [{"port": 80}], "ipFamilies": ["IPv6"]}),
            ),
        ] {
            let o = json!({"metadata": {"name": name}, "spec": spec});
            let opts = if name == "e" {
                dual_opts()
            } else {
                Opts::default()
            };
            assert_eq!(
                create(&st, d, Some("d"), o, &opts).unwrap_err().code,
                422,
                "{name}"
            );
        }
    }

    #[test]
    fn explicit_secondary_headless_and_conflicts() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        let o = json!({"metadata": {"name": "a"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack", "clusterIPs": ["fd00:10:96::beef"]}});
        let (_, b) = create(&st, d, Some("d"), o, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["spec"]["clusterIPs"][1], "fd00:10:96::beef");
        let o = json!({"metadata": {"name": "b"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack", "clusterIPs": ["fd00:10:96::beef"]}});
        assert_eq!(
            create(&st, d, Some("d"), o, &dual_opts()).unwrap_err().code,
            422
        );
        let o = json!({"metadata": {"name": "c"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack", "clusterIPs": ["fd00:ff::1"]}});
        assert_eq!(
            create(&st, d, Some("d"), o, &dual_opts()).unwrap_err().code,
            422
        );
        let o = json!({"metadata": {"name": "h"}, "spec": {"clusterIP": "None", "ipFamilyPolicy": "PreferDualStack", "selector": {"app": "x"}}});
        let (_, b) = create(&st, d, Some("d"), o, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["spec"]["clusterIPs"], json!(["None"]));
        assert_eq!(v["spec"]["ipFamilies"], json!(["IPv4", "IPv6"]));
    }

    #[test]
    fn updates_keep_immutable_and_release_secondary() {
        let st = store();
        let d = find("", "v1", "services").unwrap();
        let o = json!({"metadata": {"name": "s"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack", "clusterIPs": ["fd00:10:96::beef"]}});
        let (_, b) = create(&st, d, Some("d"), o, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        let mut put = v.clone();
        put["spec"]["ports"] = json!([{"port": 8080}]);
        let (_, b) = update(&st, d, Some("d"), "s", Sub::Main, put, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["spec"]["clusterIPs"][1], "fd00:10:96::beef");
        let mut put = v.clone();
        put["spec"]["clusterIPs"] = json!(["fd00:10:96::feed"]);
        assert_eq!(
            update(&st, d, Some("d"), "s", Sub::Main, put, &dual_opts())
                .unwrap_err()
                .code,
            422
        );
        let mut put = v.clone();
        let sp = put["spec"].as_object_mut().unwrap();
        sp.remove("ipFamilyPolicy");
        sp.remove("ipFamilies");
        sp.remove("clusterIPs");
        let (_, b) = update(&st, d, Some("d"), "s", Sub::Main, put, &dual_opts()).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["spec"]["clusterIPs"].as_array().unwrap().len(), 1);
        assert_eq!(v["spec"]["ipFamilyPolicy"], "SingleStack");
        let o = json!({"metadata": {"name": "t"}, "spec": {"ports": [{"port": 80}], "ipFamilyPolicy": "PreferDualStack", "clusterIPs": ["fd00:10:96::beef"]}});
        create(&st, d, Some("d"), o, &dual_opts()).unwrap();
    }

    #[test]
    fn status_writes_never_strip_a_live_status() {
        let st = store();
        let d = find("", "v1", "pods").unwrap();
        let o = json!({"metadata": {"name": "p"}, "spec": {"containers": [{"name": "c", "image": "app:1"}]}});
        create(&st, d, Some("d"), o, &Opts::default()).unwrap();
        let (_, b) = update(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Status,
            json!({"status": {"phase": "Failed"}}),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["status"]["phase"], "Failed");
        let key = d.key(Some("d"), "p");
        let stored = || -> Value { serde_json::from_slice(&st.get(&key).unwrap()).unwrap() };
        assert_eq!(stored()["status"]["phase"], "Failed");

        let mut stripped = stored();
        stripped.as_object_mut().unwrap().remove("status");
        assert_eq!(
            update(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Status,
                stripped,
                &Opts::default()
            )
            .unwrap_err()
            .code,
            422
        );
        let mut nul = stored();
        nul["status"] = Value::Null;
        assert_eq!(
            update(&st, d, Some("d"), "p", Sub::Status, nul, &Opts::default())
                .unwrap_err()
                .code,
            422
        );
        assert_eq!(
            patch(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Status,
                "application/merge-patch+json",
                json!({"status": null}).to_string().as_bytes(),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(
            patch(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Status,
                "application/json-patch+json",
                json!([{"op": "remove", "path": "/status"}])
                    .to_string()
                    .as_bytes(),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(stored()["status"]["phase"], "Failed");

        let (_, b) = patch(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Status,
            "application/merge-patch+json",
            json!({"metadata": {"labels": {"seen": "yes"}}})
                .to_string()
                .as_bytes(),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["status"]["phase"], "Failed");
        assert_eq!(stored()["status"]["phase"], "Failed");
    }

    #[test]
    fn ephemeral_subresource_adds_once_and_views() {
        let st = store();
        let d = find("", "v1", "pods").unwrap();
        let o = json!({"metadata": {"name": "p"}, "spec": {"containers": [{"name": "c", "image": "app:1"}]}});
        create(&st, d, Some("d"), o, &Opts::default()).unwrap();
        let dbg = json!({"name": "dbg", "image": "dbg:1", "stdin": true, "tty": true});
        let body = json!({"kind": "EphemeralContainers", "apiVersion": "v1", "ephemeralContainers": [dbg]});
        let (_, b) = update(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Ephemeral,
            body,
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["kind"], "Pod");
        assert_eq!(v["apiVersion"], "v1");
        assert_eq!(v["metadata"]["name"], "p");
        assert_eq!(v["metadata"]["namespace"], "d");
        assert_eq!(v["spec"]["ephemeralContainers"][0]["name"], "dbg");
        let pod: Value = serde_json::from_slice(&st.get(&d.key(Some("d"), "p")).unwrap()).unwrap();
        assert_eq!(pod["spec"]["ephemeralContainers"][0]["name"], "dbg");
        assert_eq!(pod["spec"]["containers"].as_array().unwrap().len(), 1);

        let (_, b) = update(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Ephemeral,
            json!({"ephemeralContainers": [dbg]}),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            v["spec"]["ephemeralContainers"].as_array().unwrap().len(),
            1
        );

        let two = json!({"ephemeralContainers": [dbg.clone(), {"name": "dbg2", "image": "dbg:2"}]});
        let (_, b) = update(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Ephemeral,
            two,
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            v["spec"]["ephemeralContainers"].as_array().unwrap().len(),
            2
        );

        let mut prev = dbg.clone();
        prev["tty"] = json!(false);
        assert_eq!(
            update(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                json!({"ephemeralContainers": [prev, {"name": "dbg2", "image": "dbg:2"}]}),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(
            update(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                json!({"ephemeralContainers": [dbg.clone()]}),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(
            update(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                json!({"ephemeralContainers": [dbg.clone(), {"name": "c", "image": "x:1"}]}),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(
            update(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                json!({"ephemeralContainers": [dbg.clone(), {"name": "", "image": "x:1"}]}),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(
            update(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                json!({"ephemeralContainers": [dbg.clone(), {"name": "noimg"}]}),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
    }

    #[test]
    fn ephemeral_subresource_strategic_patch_matches_kubectl_debug() {
        let st = store();
        let d = find("", "v1", "pods").unwrap();
        let o = json!({"metadata": {"name": "p"}, "spec": {"containers": [{"name": "c", "image": "app:1"}]}});
        create(&st, d, Some("d"), o, &Opts::default()).unwrap();
        let dbg = json!({"name": "dbg", "image": "dbg:1", "stdin": true, "tty": true});
        let smp = json!({"spec": {"ephemeralContainers": [dbg.clone()]}});
        let (_, b) = patch(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Ephemeral,
            "application/strategic-merge-patch+json",
            smp.to_string().as_bytes(),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["kind"], "Pod");
        assert_eq!(v["spec"]["ephemeralContainers"][0]["name"], "dbg");

        let (_, b) = patch(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Ephemeral,
            "application/strategic-merge-patch+json",
            json!({"spec": {"ephemeralContainers": [{"name": "dbg2", "image": "dbg:2"}]}})
                .to_string()
                .as_bytes(),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            v["spec"]["ephemeralContainers"].as_array().unwrap().len(),
            2
        );

        assert_eq!(
            patch(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                "application/strategic-merge-patch+json",
                json!({"spec": {"ephemeralContainers": [{"name": "dbg", "image": "dbg:2"}]}})
                    .to_string()
                    .as_bytes(),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );
        assert_eq!(
            patch(
                &st,
                d,
                Some("d"),
                "p",
                Sub::Ephemeral,
                "application/strategic-merge-patch+json",
                json!({"spec": {"ephemeralContainers": [{"name": "dbg", "$patch": "delete"}]}})
                    .to_string()
                    .as_bytes(),
                &Opts::default(),
            )
            .unwrap_err()
            .code,
            422
        );

        let (_, b) = patch(
            &st,
            d,
            Some("d"),
            "p",
            Sub::Ephemeral,
            "application/strategic-merge-patch+json",
            json!({"spec": {"ephemeralContainers": [dbg.clone()]}})
                .to_string()
                .as_bytes(),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            v["spec"]["ephemeralContainers"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn missing_namespace_and_bad_name() {
        let st = store();
        let d = find("", "v1", "configmaps").unwrap();
        let e = create(
            &st,
            d,
            Some("nope"),
            json!({"metadata": {"name": "a"}}),
            &Opts::default(),
        )
        .unwrap_err();
        assert_eq!(e.code, 404);
        let e = create(
            &st,
            d,
            Some("d"),
            json!({"metadata": {"name": "A_b"}}),
            &Opts::default(),
        )
        .unwrap_err();
        assert_eq!(e.code, 422);
        let (_, b) = create(
            &st,
            d,
            Some("d"),
            json!({"metadata": {"generateName": "x-"}}),
            &Opts::default(),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["metadata"]["name"].as_str().unwrap().len(), 7);
    }
}
