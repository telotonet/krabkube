use crate::objects_util::base64;
use serde_json::{Map, Value, json};

fn obj<'a>(v: &'a mut Value, k: &str) -> Option<&'a mut Map<String, Value>> {
    if !v.get(k).is_some_and(Value::is_object) {
        if !v.is_object() {
            return None;
        }
        v[k] = json!({});
    }
    v.get_mut(k)?.as_object_mut()
}

fn dflt(m: &mut Map<String, Value>, k: &str, v: Value) {
    if m.get(k).is_none_or(Value::is_null) {
        m.insert(k.into(), v);
    }
}

fn pull_policy(image: &str) -> &'static str {
    let last = image.rsplit('/').next().unwrap_or(image);
    if image.contains('@') {
        return "IfNotPresent";
    }
    match last.split_once(':') {
        Some((_, "latest")) | None => "Always",
        Some(_) => "IfNotPresent",
    }
}

fn containers(spec: &mut Map<String, Value>, field: &str) {
    let Some(list) = spec.get_mut(field).and_then(Value::as_array_mut) else {
        return;
    };
    for c in list.iter_mut().filter_map(Value::as_object_mut) {
        let img = c
            .get("image")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        dflt(c, "imagePullPolicy", json!(pull_policy(&img)));
        dflt(c, "terminationMessagePath", json!("/dev/termination-log"));
        dflt(c, "terminationMessagePolicy", json!("File"));
        dflt(c, "resources", json!({}));
        if let Some(ports) = c.get_mut("ports").and_then(Value::as_array_mut) {
            for p in ports.iter_mut().filter_map(Value::as_object_mut) {
                dflt(p, "protocol", json!("TCP"));
            }
        }
    }
}

pub fn pod_spec(spec: &mut Value) {
    let Some(s) = spec.as_object_mut() else {
        return;
    };
    dflt(s, "restartPolicy", json!("Always"));
    dflt(s, "dnsPolicy", json!("ClusterFirst"));
    dflt(s, "terminationGracePeriodSeconds", json!(30));
    dflt(s, "schedulerName", json!("default-scheduler"));
    dflt(s, "securityContext", json!({}));
    containers(s, "containers");
    containers(s, "initContainers");
}

fn template(o: &mut Value) {
    if let Some(t) = o.pointer_mut("/spec/template") {
        if let Some(spec) = t.get_mut("spec") {
            pod_spec(spec);
        }
        if let Some(m) = obj(t, "metadata") {
            dflt(m, "creationTimestamp", Value::Null);
        }
    }
}

pub fn apply(kind: &str, o: &mut Value) {
    match kind {
        "Pod" => {
            if let Some(s) = o.get_mut("spec") {
                pod_spec(s);
            }
        }
        "Deployment" => {
            if let Some(s) = obj(o, "spec") {
                dflt(s, "replicas", json!(1));
                dflt(s, "revisionHistoryLimit", json!(10));
                dflt(s, "progressDeadlineSeconds", json!(600));
                dflt(
                    s,
                    "strategy",
                    json!({"type": "RollingUpdate", "rollingUpdate": {"maxUnavailable": "25%", "maxSurge": "25%"}}),
                );
                if let Some(st) = s.get_mut("strategy").and_then(Value::as_object_mut) {
                    dflt(st, "type", json!("RollingUpdate"));
                    if st.get("type") == Some(&json!("RollingUpdate")) {
                        let ru = st.entry("rollingUpdate").or_insert_with(|| json!({}));
                        if let Some(ru) = ru.as_object_mut() {
                            dflt(ru, "maxUnavailable", json!("25%"));
                            dflt(ru, "maxSurge", json!("25%"));
                        }
                    }
                }
            }
            template(o);
        }
        "ReplicaSet" => {
            if let Some(s) = obj(o, "spec") {
                dflt(s, "replicas", json!(1));
            }
            template(o);
        }
        "Service" => {
            if let Some(s) = obj(o, "spec") {
                dflt(s, "type", json!("ClusterIP"));
                dflt(s, "sessionAffinity", json!("None"));
                if s.get("type") != Some(&json!("ExternalName")) {
                    dflt(s, "internalTrafficPolicy", json!("Cluster"));
                }
                if let Some(ports) = s.get_mut("ports").and_then(Value::as_array_mut) {
                    for p in ports.iter_mut().filter_map(Value::as_object_mut) {
                        dflt(p, "protocol", json!("TCP"));
                        if let Some(port) = p.get("port").cloned() {
                            dflt(p, "targetPort", port);
                        }
                    }
                }
            }
        }
        "Namespace" => {
            let name = o.pointer("/metadata/name").cloned().unwrap_or(Value::Null);
            if let Some(m) = obj(o, "metadata") {
                let labels = m.entry("labels").or_insert_with(|| json!({}));
                if let Some(l) = labels.as_object_mut() {
                    l.insert("kubernetes.io/metadata.name".into(), name);
                }
            }
            if let Some(s) = obj(o, "spec") {
                dflt(s, "finalizers", json!(["kubernetes"]));
            }
            if let Some(s) = obj(o, "status") {
                dflt(s, "phase", json!("Active"));
            }
        }
        "Secret" => {
            if let Some(m) = o.as_object_mut() {
                dflt(m, "type", json!("Opaque"));
                if let Some(Value::Object(sd)) = m.remove("stringData") {
                    let data = m.entry("data").or_insert_with(|| json!({}));
                    if let Some(d) = data.as_object_mut() {
                        for (k, v) in sd {
                            let s = v
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string());
                            d.insert(k, json!(base64(s.as_bytes())));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

pub fn initial_status(kind: &str) -> Option<Value> {
    match kind {
        "Pod" => Some(json!({"phase": "Pending", "qosClass": "BestEffort"})),
        "Deployment" | "ReplicaSet" => Some(json!({})),
        "Service" => Some(json!({"loadBalancer": {}})),
        "Namespace" => Some(json!({"phase": "Active"})),
        _ => None,
    }
}

pub fn has_generation(kind: &str) -> bool {
    matches!(kind, "Pod" | "Deployment" | "ReplicaSet")
}

fn is_label(s: &str, first_alpha: bool) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && if first_alpha {
            b[0].is_ascii_lowercase()
        } else {
            b[0].is_ascii_alphanumeric()
        }
        && b[b.len() - 1].is_ascii_alphanumeric()
}

pub fn validate_name(kind: &str, name: &str) -> Option<String> {
    match kind {
        "Namespace" => (!is_label(name, false)).then(|| format!("Invalid value: \"{name}\": a lowercase RFC 1123 label must consist of lower case alphanumeric characters or '-', and must start and end with an alphanumeric character (e.g. 'my-name',  or '123-abc', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?')")),
        "Service" => (!is_label(name, true)).then(|| format!("Invalid value: \"{name}\": a DNS-1035 label must consist of lower case alphanumeric characters or '-', start with an alphabetic character, and end with an alphanumeric character (e.g. 'my-name',  or 'abc-123', regex used for validation is '[a-z]([-a-z0-9]*[a-z0-9])?')")),
        _ => (name.len() > 253 || !name.split('.').all(|l| is_label(l, false))).then(|| format!("Invalid value: \"{name}\": a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character (e.g. 'example.com', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*')")),
    }
}

fn check_pod_spec(spec: Option<&Value>, at: &str, out: &mut Vec<(String, String)>) {
    let cs = spec
        .and_then(|s| s.get("containers"))
        .and_then(Value::as_array);
    match cs {
        None => out.push((format!("{at}.containers"), "Required value".into())),
        Some(cs) if cs.is_empty() => {
            out.push((format!("{at}.containers"), "Required value".into()))
        }
        Some(cs) => {
            for (i, c) in cs.iter().enumerate() {
                if c.get("name")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    out.push((
                        format!("{at}.containers[{i}].name"),
                        "Required value".into(),
                    ));
                }
                if c.get("image")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    out.push((
                        format!("{at}.containers[{i}].image"),
                        "Required value".into(),
                    ));
                }
            }
        }
    }
}

pub fn validate(kind: &str, o: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match kind {
        "Pod" => check_pod_spec(o.get("spec"), "spec", &mut out),
        "Deployment" | "ReplicaSet" => {
            let sel = o.pointer("/spec/selector");
            if sel.is_none_or(|s| s.as_object().is_none_or(Map::is_empty)) {
                out.push(("spec.selector".into(), "Required value".into()));
            }
            check_pod_spec(
                o.pointer("/spec/template/spec"),
                "spec.template.spec",
                &mut out,
            );
            if let Some(ml) = o
                .pointer("/spec/selector/matchLabels")
                .and_then(Value::as_object)
            {
                let tl = o.pointer("/spec/template/metadata/labels");
                if ml.iter().any(|(k, v)| tl.and_then(|l| l.get(k)) != Some(v)) {
                    out.push((
                        "spec.template.metadata.labels".into(),
                        "Invalid value: `selector` does not match template `labels`".into(),
                    ));
                }
            }
            if o.pointer("/spec/replicas")
                .is_some_and(|r| r.as_i64().is_none_or(|n| n < 0))
            {
                out.push((
                    "spec.replicas".into(),
                    "Invalid value: must be greater than or equal to 0".into(),
                ));
            }
        }
        "Service" => {
            let ty = o
                .pointer("/spec/type")
                .and_then(Value::as_str)
                .unwrap_or("ClusterIP");
            if !matches!(
                ty,
                "ClusterIP" | "NodePort" | "LoadBalancer" | "ExternalName"
            ) {
                out.push((
                    "spec.type".into(),
                    format!("Unsupported value: \"{ty}\": supported values: \"ClusterIP\", \"ExternalName\", \"LoadBalancer\", \"NodePort\""),
                ));
            }
            let headless = o.pointer("/spec/clusterIP").and_then(Value::as_str) == Some("None");
            let ports = o.pointer("/spec/ports").and_then(Value::as_array);
            if ty != "ExternalName" && !headless && ports.is_none_or(Vec::is_empty) {
                out.push(("spec.ports".into(), "Required value".into()));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_defaults() {
        let mut d = json!({"spec": {"selector": {"matchLabels": {"a": "b"}}, "template": {"metadata": {"labels": {"a": "b"}}, "spec": {"containers": [{"name": "c", "image": "nginx"}]}}}});
        apply("Deployment", &mut d);
        assert_eq!(d["spec"]["replicas"], 1);
        assert_eq!(d["spec"]["strategy"]["rollingUpdate"]["maxSurge"], "25%");
        let c = &d["spec"]["template"]["spec"]["containers"][0];
        assert_eq!(c["imagePullPolicy"], "Always");
        assert_eq!(d["spec"]["template"]["spec"]["dnsPolicy"], "ClusterFirst");
        assert!(validate("Deployment", &d).is_empty());
    }

    #[test]
    fn service_and_secret() {
        let mut s = json!({"spec": {"ports": [{"port": 80}]}});
        apply("Service", &mut s);
        assert_eq!(s["spec"]["ports"][0]["targetPort"], 80);
        assert_eq!(s["spec"]["type"], "ClusterIP");
        let mut sec = json!({"stringData": {"k": "hello"}});
        apply("Secret", &mut sec);
        assert_eq!(sec["data"]["k"], "aGVsbG8=");
        assert!(sec.get("stringData").is_none());
    }

    #[test]
    fn names() {
        assert!(validate_name("Pod", "a.b-c").is_none());
        assert!(validate_name("Pod", "Bad_Name").is_some());
        assert!(validate_name("Service", "1abc").is_some());
        assert!(validate_name("Namespace", "a.b").is_some());
        assert_eq!(pull_policy("nginx:1.27"), "IfNotPresent");
        assert_eq!(pull_policy("reg:5000/nginx"), "Always");
    }
}
