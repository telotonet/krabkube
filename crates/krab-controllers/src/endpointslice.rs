use crate::util::{self, ALPHABET, fnv32a, name, ns};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

const MANAGED: &str = "krab.io/managed-by";
const MANAGED_BY: &str = "endpointslice.kubernetes.io/managed-by";
const MANAGED_BY_VALUE: &str = "endpointslice-controller.k8s.io";
const SERVICE_NAME: &str = "kubernetes.io/service-name";
const SKIP_MIRROR: &str = "endpointslice.kubernetes.io/skip-mirror";
const LEADER_ELECTION: &str = "control-plane.alpha.kubernetes.io/leader";
const MAX_ENDPOINTS_PER_SLICE: usize = 100;

fn stable_suffix(seed: &str) -> String {
    let h = fnv32a(seed.as_bytes());
    let mut out = String::new();
    for i in 0..5 {
        let idx = (h >> (i * 6)) % ALPHABET.len() as u32;
        out.push(ALPHABET[idx as usize] as char);
    }
    out
}

fn slice_name(svc: &str, namespace: &str, family: &str, ports: &str, chunk: usize) -> String {
    let seed = format!("{namespace}/{svc}/{family}/{ports}/{chunk}");
    format!("{svc}-{}", stable_suffix(&seed))
}

fn endpoint(addr: &Value, ready: bool) -> Value {
    let mut e = json!({
        "addresses": [addr["ip"]],
        "conditions": {"ready": ready, "serving": ready, "terminating": false},
    });
    if let Some(tr) = addr.get("targetRef") {
        e["targetRef"] = tr.clone();
    }
    if let Some(node) = addr.get("nodeName") {
        e["nodeName"] = node.clone();
    }
    if let Some(host) = addr["hostname"].as_str().filter(|h| !h.is_empty()) {
        e["hostname"] = json!(host);
    }
    e
}

fn mirror_port(port: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for field in ["name", "port", "protocol", "appProtocol"] {
        if let Some(v) = port.get(field) {
            out.insert(field.into(), v.clone());
        }
    }
    Value::Object(out)
}

pub fn slices_for(svc: &str, ep: &Value) -> Vec<Value> {
    let namespace = ns(ep);
    let mut groups: BTreeMap<(String, String), Vec<(Value, bool)>> = BTreeMap::new();
    for sub in ep["subsets"].as_array().into_iter().flatten() {
        let ports: Vec<Value> = sub["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .map(mirror_port)
            .collect();
        let ports_json = serde_json::to_string(&ports).unwrap_or_default();
        for (field, ready) in [("addresses", true), ("notReadyAddresses", false)] {
            for addr in sub[field].as_array().into_iter().flatten() {
                let family = match addr["ip"].as_str().and_then(|ip| ip.parse::<IpAddr>().ok()) {
                    Some(IpAddr::V4(_)) => "IPv4",
                    Some(IpAddr::V6(_)) => "IPv6",
                    None => continue,
                };
                groups
                    .entry((family.to_string(), ports_json.clone()))
                    .or_default()
                    .push((addr.clone(), ready));
            }
        }
    }
    let mut out = Vec::new();
    for ((family, ports_json), members) in groups {
        let ports: Vec<Value> = serde_json::from_str(&ports_json).unwrap_or_default();
        for (chunk, part) in members.chunks(MAX_ENDPOINTS_PER_SLICE).enumerate() {
            let endpoints: Vec<Value> = part
                .iter()
                .map(|(addr, ready)| endpoint(addr, *ready))
                .collect();
            out.push(json!({
                "apiVersion": "discovery.k8s.io/v1",
                "kind": "EndpointSlice",
                "metadata": {
                    "name": slice_name(svc, namespace, &family, &ports_json, chunk),
                    "namespace": namespace,
                    "labels": {SERVICE_NAME: svc, MANAGED_BY: MANAGED_BY_VALUE},
                    "annotations": {MANAGED: "endpointslice-controller"},
                },
                "addressType": family,
                "endpoints": endpoints,
                "ports": ports,
            }));
        }
    }
    out
}

pub fn sync_all(store: &MemStore) {
    let mut desired: BTreeMap<String, Value> = BTreeMap::new();
    for (_, ep) in util::list(store, "endpoints/") {
        if ep["metadata"]["labels"][SKIP_MIRROR].as_str() == Some("true") {
            continue;
        }
        if ep["metadata"]["annotations"].get(LEADER_ELECTION).is_some() {
            continue;
        }
        let service = format!("services/{}/{}", ns(&ep), name(&ep));
        if util::get(store, &service).is_none() {
            continue;
        }
        for slice in slices_for(name(&ep), &ep) {
            let key = format!(
                "endpointslices/{}/{}",
                ns(&ep),
                slice["metadata"]["name"].as_str().unwrap_or_default()
            );
            desired.insert(key, slice);
        }
    }
    for (key, want) in &desired {
        if util::get(store, key).is_none() {
            util::create(store, key, want.clone());
        } else {
            util::update(store, key, |cur| {
                if !cur["metadata"]["annotations"][MANAGED].is_string() {
                    return false;
                }
                let mut changed = false;
                for field in ["addressType", "endpoints", "ports"] {
                    if cur[field] != want[field] {
                        cur[field] = want[field].clone();
                        changed = true;
                    }
                }
                for field in ["labels", "annotations"] {
                    let want_v = &want["metadata"][field];
                    if !want_v.is_null() && &cur["metadata"][field] != want_v {
                        cur["metadata"][field] = want_v.clone();
                        changed = true;
                    }
                }
                changed
            });
        }
    }
    for (key, slice) in util::list(store, "endpointslices/") {
        if !desired.contains_key(&key) && slice["metadata"]["annotations"][MANAGED].is_string() {
            util::delete(store, &key);
        }
    }
}

pub async fn run(store: Arc<MemStore>) {
    let st = store.clone();
    util::level_loop(
        &store,
        &["endpoints/", "services/"],
        Duration::from_secs(10),
        || sync_all(&st),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use krab_store::MemStore;

    fn service(store: &MemStore) {
        util::create(
            store,
            "services/default/web",
            json!({"metadata": {"name": "web", "namespace": "default"},
                "spec": {"selector": {"app": "web"}, "ports": [{"name": "http", "port": 80, "targetPort": 8080}]}}),
        );
    }

    fn endpoints(store: &MemStore, subsets: Value) {
        util::create(
            store,
            "endpoints/default/web",
            json!({"apiVersion": "v1", "kind": "Endpoints",
                "metadata": {"name": "web", "namespace": "default"},
                "subsets": subsets}),
        );
    }

    fn addr(ip: &str, pod: &str) -> Value {
        json!({"ip": ip, "targetRef": {"kind": "Pod", "namespace": "default", "name": pod, "uid": "u-pod"}})
    }

    fn listed(store: &MemStore) -> Vec<(String, Value)> {
        util::list(store, "endpointslices/")
    }

    #[test]
    fn slices_follow_service_endpoints() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        endpoints(
            &st,
            json!([{"addresses": [addr("10.0.0.1", "a")],
                    "notReadyAddresses": [addr("10.0.0.2", "b")],
                    "ports": [{"port": 8080, "protocol": "TCP", "name": "http"}]}]),
        );
        sync_all(&st);
        let slices = listed(&st);
        assert_eq!(slices.len(), 1);
        let (key, sl) = &slices[0];
        assert!(key.starts_with("endpointslices/default/web-"));
        assert_eq!(sl["apiVersion"], "discovery.k8s.io/v1");
        assert_eq!(sl["kind"], "EndpointSlice");
        assert_eq!(sl["metadata"]["namespace"], "default");
        assert_eq!(
            sl["metadata"]["labels"]["kubernetes.io/service-name"],
            "web"
        );
        assert_eq!(
            sl["metadata"]["labels"]["endpointslice.kubernetes.io/managed-by"],
            "endpointslice-controller.k8s.io"
        );
        assert_eq!(
            sl["metadata"]["annotations"][MANAGED],
            "endpointslice-controller"
        );
        assert_eq!(sl["addressType"], "IPv4");
        assert_eq!(sl["ports"][0]["name"], "http");
        assert_eq!(sl["ports"][0]["port"], 8080);
        assert_eq!(sl["ports"][0]["protocol"], "TCP");
        assert_eq!(sl["endpoints"][0]["addresses"][0], "10.0.0.1");
        assert_eq!(sl["endpoints"][0]["conditions"]["ready"], true);
        assert_eq!(sl["endpoints"][0]["conditions"]["serving"], true);
        assert_eq!(sl["endpoints"][0]["conditions"]["terminating"], false);
        assert_eq!(sl["endpoints"][0]["targetRef"]["name"], "a");
        assert_eq!(sl["endpoints"][1]["addresses"][0], "10.0.0.2");
        assert_eq!(sl["endpoints"][1]["conditions"]["ready"], false);
        let rev = st.rev();
        sync_all(&st);
        assert_eq!(st.rev(), rev);
    }

    #[test]
    fn names_survive_address_changes() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        endpoints(
            &st,
            json!([{"addresses": [addr("10.0.0.1", "a")],
                    "ports": [{"port": 8080, "protocol": "TCP"}]}]),
        );
        sync_all(&st);
        let before: Vec<String> = listed(&st).into_iter().map(|(k, _)| k).collect();
        util::update(&st, "endpoints/default/web", |e| {
            e["subsets"][0]["addresses"] = json!([addr("10.0.0.9", "z")]);
            true
        });
        sync_all(&st);
        let after: Vec<String> = listed(&st).into_iter().map(|(k, _)| k).collect();
        assert_eq!(before, after);
        let sl = util::get(&st, &after[0]).unwrap();
        assert_eq!(sl["endpoints"][0]["addresses"][0], "10.0.0.9");
        assert_eq!(sl["ports"][0]["port"], 8080);
        assert!(sl["ports"][0].get("name").is_none());
    }

    #[test]
    fn families_split_and_large_groups_chunk() {
        let st = MemStore::new(1 << 22, 4096);
        service(&st);
        let mut v4 = Vec::new();
        for i in 0..150 {
            v4.push(json!({"ip": format!("10.0.{i}.1")}));
        }
        endpoints(
            &st,
            json!([
                {"addresses": v4, "ports": [{"port": 8080, "protocol": "TCP"}]},
                {"addresses": [{"ip": "fd00::5"}], "ports": [{"port": 8080, "protocol": "TCP"}]},
                {"addresses": [{"ip": "not-an-ip"}], "ports": [{"port": 8080, "protocol": "TCP"}]},
            ]),
        );
        sync_all(&st);
        let slices = listed(&st);
        assert_eq!(slices.len(), 3);
        let total = slices
            .iter()
            .map(|(_, sl)| sl["endpoints"].as_array().unwrap().len())
            .sum::<usize>();
        assert_eq!(total, 151);
        assert_eq!(
            slices
                .iter()
                .filter(|(_, sl)| sl["addressType"] == "IPv6")
                .count(),
            1
        );
        let v4_only: Vec<&Value> = slices
            .iter()
            .filter(|(_, sl)| sl["addressType"] == "IPv4")
            .map(|(_, sl)| sl)
            .collect();
        let sizes: Vec<usize> = v4_only
            .iter()
            .map(|sl| sl["endpoints"].as_array().unwrap().len())
            .collect();
        assert_eq!(sizes.iter().sum::<usize>(), 150);
        assert!(sizes.iter().all(|n| *n <= 100));
        assert!(
            slices
                .iter()
                .all(|(_, sl)| sl["endpoints"][0]["addresses"][0] != "not-an-ip")
        );
    }

    #[test]
    fn slices_require_a_service_and_follow_its_removal() {
        let st = MemStore::new(1 << 22, 256);
        endpoints(
            &st,
            json!([{"addresses": [addr("10.0.0.1", "a")],
                    "ports": [{"port": 8080, "protocol": "TCP"}]}]),
        );
        sync_all(&st);
        assert!(listed(&st).is_empty());
        service(&st);
        sync_all(&st);
        assert_eq!(listed(&st).len(), 1);
        util::delete(&st, "services/default/web");
        sync_all(&st);
        assert!(listed(&st).is_empty());
    }

    #[test]
    fn skip_mirror_and_foreign_slices_stay_untouched() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        util::create(
            &st,
            "endpoints/default/web",
            json!({"apiVersion": "v1", "kind": "Endpoints",
                "metadata": {"name": "web", "namespace": "default",
                    "labels": {"endpointslice.kubernetes.io/skip-mirror": "true"}},
                "subsets": [{"addresses": [addr("10.0.0.1", "a")],
                              "ports": [{"port": 8080, "protocol": "TCP"}]}]}),
        );
        util::create(
            &st,
            "endpointslices/default/external-abc",
            json!({"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
                "metadata": {"name": "external-abc", "namespace": "default",
                    "labels": {"kubernetes.io/service-name": "web"}},
                "addressType": "IPv4",
                "endpoints": [{"addresses": ["10.9.9.9"], "conditions": {"ready": true}}],
                "ports": [{"port": 8080, "protocol": "TCP"}]}),
        );
        sync_all(&st);
        let slices = listed(&st);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].1["metadata"]["name"], "external-abc");
    }

    #[test]
    fn leader_election_endpoints_stay_out_of_slices() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        util::create(
            &st,
            "endpoints/default/web",
            json!({"apiVersion": "v1", "kind": "Endpoints",
                "metadata": {"name": "web", "namespace": "default",
                    "annotations": {LEADER_ELECTION: "{\"holderIdentity\":\"node-a\"}"}},
                "subsets": [{"addresses": [addr("10.0.0.1", "a")],
                              "ports": [{"port": 8080, "protocol": "TCP"}]}]}),
        );
        sync_all(&st);
        assert!(listed(&st).is_empty());
    }

    #[test]
    fn leader_annotation_reclaims_mirrored_slices() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        endpoints(
            &st,
            json!([{"addresses": [addr("10.0.0.1", "a")],
                    "ports": [{"port": 8080, "protocol": "TCP"}]}]),
        );
        sync_all(&st);
        assert_eq!(listed(&st).len(), 1);
        util::create(
            &st,
            "endpointslices/default/external-abc",
            json!({"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
                "metadata": {"name": "external-abc", "namespace": "default",
                    "labels": {"kubernetes.io/service-name": "web"}},
                "addressType": "IPv4",
                "endpoints": [{"addresses": ["10.9.9.9"], "conditions": {"ready": true}}],
                "ports": [{"port": 8080, "protocol": "TCP"}]}),
        );
        util::update(&st, "endpoints/default/web", |e| {
            e["metadata"]["annotations"] =
                json!({LEADER_ELECTION: "{\"holderIdentity\":\"node-b\"}"});
            true
        });
        sync_all(&st);
        let slices = listed(&st);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].1["metadata"]["name"], "external-abc");
    }

    #[test]
    fn mirror_carries_hostname_and_drops_unknown_port_fields() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        let mut named = addr("10.0.0.1", "a");
        named["hostname"] = json!("alpha");
        named["nodeName"] = json!("node-1");
        let mut blank = addr("10.0.0.2", "b");
        blank["hostname"] = json!("");
        endpoints(
            &st,
            json!([{"addresses": [named, blank],
                    "ports": [{"name": "http", "port": 8080, "protocol": "TCP",
                               "appProtocol": "http2", "hostPort": 30080}]}]),
        );
        sync_all(&st);
        let (key, sl) = listed(&st).remove(0);
        assert_eq!(sl["endpoints"][0]["hostname"], "alpha");
        assert_eq!(sl["endpoints"][0]["nodeName"], "node-1");
        assert!(sl["endpoints"][1].get("hostname").is_none());
        assert_eq!(
            sl["ports"][0],
            json!({"name": "http", "port": 8080, "protocol": "TCP", "appProtocol": "http2"})
        );
        let suffix = key
            .strip_prefix("endpointslices/default/web-")
            .expect("slice key")
            .to_string();
        assert_eq!(suffix.len(), 5);
        assert!(suffix.bytes().all(|b| ALPHABET.contains(&b)));
    }

    #[test]
    fn foreign_slice_keeps_a_contested_name_until_deleted() {
        let st = MemStore::new(1 << 22, 256);
        service(&st);
        endpoints(
            &st,
            json!([{"addresses": [addr("10.0.0.1", "a")],
                    "ports": [{"port": 8080, "protocol": "TCP"}]}]),
        );
        sync_all(&st);
        let (key, ours) = listed(&st).remove(0);
        let contested = ours["metadata"]["name"].as_str().unwrap().to_string();
        util::delete(&st, &key);
        util::create(
            &st,
            &key,
            json!({"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
                "metadata": {"name": contested, "namespace": "default"},
                "addressType": "IPv4",
                "endpoints": [{"addresses": ["10.9.9.9"], "conditions": {"ready": true}}],
                "ports": [{"port": 8080, "protocol": "TCP"}]}),
        );
        util::update(&st, "endpoints/default/web", |e| {
            e["subsets"][0]["addresses"] = json!([addr("10.0.0.7", "z")]);
            true
        });
        sync_all(&st);
        let slices = listed(&st);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].1["endpoints"][0]["addresses"][0], "10.9.9.9");
        assert!(
            slices[0].1["metadata"]["annotations"]
                .get(MANAGED)
                .is_none()
        );
        util::delete(&st, &key);
        sync_all(&st);
        let slices = listed(&st);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].1["endpoints"][0]["addresses"][0], "10.0.0.7");
        assert_eq!(
            slices[0].1["metadata"]["annotations"][MANAGED],
            "endpointslice-controller"
        );
    }

    #[test]
    fn suffixes_stay_unique_across_many_groups() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..1000 {
            let ports = format!("[{{\"port\":{i},\"protocol\":\"TCP\"}}]");
            assert!(seen.insert(slice_name("web", "default", "IPv4", &ports, i % 3)));
        }
    }
}
