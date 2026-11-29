use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
const MANAGED: &str = "managedFields";

pub fn last_applied_annotation_key() -> &'static str {
    LAST_APPLIED
}

fn same(a: &Value, b: &Value) -> bool {
    a == b || matches!((a, b), (Value::Number(x), Value::Number(y)) if x.as_f64() == y.as_f64())
}

pub fn json_merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Value::Object(t) = target {
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                json_merge_patch(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    }
}

fn unescape(token: &str) -> String {
    token.replace("~1", "/").replace("~0", "~")
}

fn split_pointer(path: &str) -> Result<(&str, String), String> {
    let i = path
        .rfind('/')
        .filter(|_| path.starts_with('/'))
        .ok_or_else(|| format!("invalid JSON pointer: {path:?}"))?;
    Ok((&path[..i], unescape(&path[i + 1..])))
}

fn array_index(token: &str) -> Option<usize> {
    if token.is_empty()
        || (token.len() > 1 && token.starts_with('0'))
        || !token.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    token.parse().ok()
}

fn op_add(doc: &mut Value, path: &str, value: Value) -> Result<(), String> {
    if path.is_empty() {
        *doc = value;
        return Ok(());
    }
    let (parent, last) = split_pointer(path)?;
    match doc.pointer_mut(parent) {
        Some(Value::Object(m)) => {
            m.insert(last, value);
            Ok(())
        }
        Some(Value::Array(a)) => {
            if last == "-" {
                a.push(value);
                return Ok(());
            }
            let i = array_index(&last)
                .filter(|i| *i <= a.len())
                .ok_or_else(|| format!("invalid array index in {path}"))?;
            a.insert(i, value);
            Ok(())
        }
        _ => Err(format!("add target parent does not exist: {path}")),
    }
}

fn op_remove(doc: &mut Value, path: &str) -> Result<Value, String> {
    if path.is_empty() {
        return Err("cannot remove the document root".into());
    }
    let (parent, last) = split_pointer(path)?;
    match doc.pointer_mut(parent) {
        Some(Value::Object(m)) => m
            .remove(&last)
            .ok_or_else(|| format!("path does not exist: {path}")),
        Some(Value::Array(a)) => {
            let i = array_index(&last)
                .filter(|i| *i < a.len())
                .ok_or_else(|| format!("invalid array index in {path}"))?;
            Ok(a.remove(i))
        }
        _ => Err(format!("path does not exist: {path}")),
    }
}

const MAX_OPS: usize = 10_000;
const MAX_DEPTH: usize = 100;
const MAX_COPY_BYTES: usize = 8 << 20;

fn measure(v: &Value) -> (usize, usize) {
    let mut stack = vec![(v, 1usize)];
    let (mut depth, mut size) = (0, 0);
    while let Some((v, d)) = stack.pop() {
        depth = depth.max(d);
        size += 8;
        match v {
            Value::String(s) => size += s.len(),
            Value::Array(a) => stack.extend(a.iter().map(|x| (x, d + 1))),
            Value::Object(m) => {
                for (k, x) in m {
                    size += k.len();
                    stack.push((x, d + 1));
                }
            }
            _ => {}
        }
    }
    (depth, size)
}

fn ptr_depth(p: &str) -> usize {
    p.matches('/').count()
}

struct Budget {
    depth: usize,
    copied: usize,
}

impl Budget {
    fn place(&mut self, path: &str, value_depth: usize) -> Result<(), String> {
        let d = ptr_depth(path) + value_depth;
        if d > MAX_DEPTH {
            return Err(format!(
                "resulting document is nested deeper than {MAX_DEPTH} levels"
            ));
        }
        self.depth = self.depth.max(d);
        Ok(())
    }
}

fn guard(doc: &Value, op: &Value, b: &mut Budget) -> Result<(), String> {
    let name = op.get("op").and_then(Value::as_str).unwrap_or("");
    let path = op.get("path").and_then(Value::as_str).unwrap_or("");
    match name {
        "add" | "replace" => {
            let vd = op.get("value").map(|v| measure(v).0).unwrap_or(0);
            b.place(path, vd)
        }
        "move" => {
            let from = op.get("from").and_then(Value::as_str).unwrap_or("");
            let vd = b.depth.saturating_sub(ptr_depth(from));
            b.place(path, vd)
        }
        "copy" => {
            let from = op.get("from").and_then(Value::as_str).unwrap_or("");
            let (vd, size) = doc.pointer(from).map(measure).unwrap_or((0, 0));
            b.copied += size;
            if b.copied > MAX_COPY_BYTES {
                return Err("copy operations exceed the size limit".into());
            }
            b.place(path, vd)
        }
        _ => Ok(()),
    }
}

fn apply_op(doc: &mut Value, op: &Value) -> Result<(), String> {
    let name = op
        .get("op")
        .and_then(Value::as_str)
        .ok_or("missing \"op\"")?;
    let path = op
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing \"path\"")?;
    let value = || {
        op.get("value")
            .cloned()
            .ok_or_else(|| "missing \"value\"".to_string())
    };
    let from = || {
        op.get("from")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing \"from\"".to_string())
    };
    match name {
        "add" => op_add(doc, path, value()?),
        "remove" => op_remove(doc, path).map(|_| ()),
        "replace" => {
            let v = value()?;
            if path.is_empty() {
                *doc = v;
                return Ok(());
            }
            let slot = doc
                .pointer_mut(path)
                .ok_or_else(|| format!("path does not exist: {path}"))?;
            *slot = v;
            Ok(())
        }
        "move" => {
            let from = from()?;
            if from == path {
                return doc
                    .pointer(from)
                    .map(|_| ())
                    .ok_or_else(|| format!("path does not exist: {from}"));
            }
            if path.starts_with(&format!("{from}/")) {
                return Err("cannot move a value into one of its children".into());
            }
            let v = op_remove(doc, from)?;
            op_add(doc, path, v)
        }
        "copy" => {
            let from = from()?;
            let v = doc
                .pointer(from)
                .cloned()
                .ok_or_else(|| format!("path does not exist: {from}"))?;
            op_add(doc, path, v)
        }
        "test" => {
            let want = value()?;
            match doc.pointer(path) {
                Some(have) if same(have, &want) => Ok(()),
                Some(_) => Err(format!("test failed at {path}")),
                None => Err(format!("path does not exist: {path}")),
            }
        }
        other => Err(format!("unknown operation: {other}")),
    }
}

pub fn json_patch(target: &mut Value, ops: &Value) -> Result<(), String> {
    let Value::Array(list) = ops else {
        return Err("JSON patch must be an array".into());
    };
    if list.len() > MAX_OPS {
        return Err(format!("JSON patch has more than {MAX_OPS} operations"));
    }
    let mut work = target.clone();
    let mut b = Budget {
        depth: measure(&work).0,
        copied: 0,
    };
    for (i, op) in list.iter().enumerate() {
        guard(&work, op, &mut b).map_err(|e| format!("operation {i}: {e}"))?;
        apply_op(&mut work, op).map_err(|e| format!("operation {i}: {e}"))?;
    }
    *target = work;
    Ok(())
}

#[derive(Clone, Copy)]
enum List {
    Key(&'static str),
    Set,
}

struct Field {
    parent: &'static str,
    name: &'static str,
    list: Option<List>,
    child: &'static str,
}

const fn obj(parent: &'static str, name: &'static str, child: &'static str) -> Field {
    Field {
        parent,
        name,
        list: None,
        child,
    }
}

const fn keyed(
    parent: &'static str,
    name: &'static str,
    key: &'static str,
    child: &'static str,
) -> Field {
    Field {
        parent,
        name,
        list: Some(List::Key(key)),
        child,
    }
}

const fn set(parent: &'static str, name: &'static str) -> Field {
    Field {
        parent,
        name,
        list: Some(List::Set),
        child: "",
    }
}

const ROOTS: &[&str] = &[
    "Object",
    "Pod",
    "PodTemplate",
    "Workload",
    "CronJob",
    "Service",
];

static ROOT_FIELDS: &[Field] = &[
    obj("", "metadata", "ObjectMeta"),
    obj("", "status", "Status"),
];

static FIELDS: &[Field] = &[
    obj("Pod", "spec", "PodSpec"),
    obj("Workload", "spec", "WorkloadSpec"),
    obj("PodTemplate", "template", "PodTemplateSpec"),
    obj("CronJob", "spec", "CronJobSpec"),
    obj("Service", "spec", "ServiceSpec"),
    obj("CronJobSpec", "jobTemplate", "JobTemplateSpec"),
    obj("JobTemplateSpec", "metadata", "ObjectMeta"),
    obj("JobTemplateSpec", "spec", "WorkloadSpec"),
    obj("WorkloadSpec", "template", "PodTemplateSpec"),
    obj("PodTemplateSpec", "metadata", "ObjectMeta"),
    obj("PodTemplateSpec", "spec", "PodSpec"),
    keyed("ObjectMeta", "ownerReferences", "uid", ""),
    set("ObjectMeta", "finalizers"),
    keyed("Status", "conditions", "type", ""),
    keyed("PodSpec", "containers", "name", "Container"),
    keyed("PodSpec", "initContainers", "name", "Container"),
    keyed("PodSpec", "ephemeralContainers", "name", "Container"),
    keyed("PodSpec", "volumes", "name", ""),
    keyed("PodSpec", "imagePullSecrets", "name", ""),
    keyed("PodSpec", "hostAliases", "ip", ""),
    keyed("Container", "env", "name", ""),
    keyed("Container", "ports", "containerPort", ""),
    keyed("Container", "volumeMounts", "mountPath", ""),
    keyed("Container", "volumeDevices", "devicePath", ""),
    keyed("ServiceSpec", "ports", "port", ""),
];

fn lookup(parent: &str, name: &str) -> Option<&'static Field> {
    FIELDS
        .iter()
        .find(|f| f.parent == parent && f.name == name)
        .or_else(|| {
            ROOTS
                .contains(&parent)
                .then(|| ROOT_FIELDS.iter().find(|f| f.name == name))
                .flatten()
        })
}

fn root_type(kind: &str) -> &'static str {
    match kind {
        "Pod" => "Pod",
        "PodTemplate" => "PodTemplate",
        "Deployment"
        | "ReplicaSet"
        | "StatefulSet"
        | "DaemonSet"
        | "Job"
        | "ReplicationController" => "Workload",
        "CronJob" => "CronJob",
        "Service" => "Service",
        _ => "Object",
    }
}

fn is_directive(key: &str) -> bool {
    key == "$patch"
        || key == "$retainKeys"
        || key.starts_with("$setElementOrder/")
        || key.starts_with("$deleteFromPrimitiveList/")
}

fn directive(v: &Value) -> Option<&str> {
    v.get("$patch").and_then(Value::as_str)
}

fn element_id(v: &Value, key: Option<&str>) -> Value {
    match key {
        Some(k) => v.get(k).cloned().unwrap_or(Value::Null),
        None => v.clone(),
    }
}

fn reorder(arr: &mut Vec<Value>, order: &[Value], key: Option<&str>) {
    let mut pool = std::mem::take(arr);
    let mut out = Vec::with_capacity(pool.len());
    for o in order {
        let want = element_id(o, key);
        if let Some(i) = pool.iter().position(|x| element_id(x, key) == want) {
            out.push(pool.remove(i));
        }
    }
    out.extend(pool);
    *arr = out;
}

fn merge_keyed(
    child: &str,
    key: &str,
    target: &mut Vec<Value>,
    patch: &[Value],
) -> Result<(), String> {
    let is_marker =
        |e: &Value| directive(e) == Some("replace") && e.as_object().is_some_and(|o| o.len() == 1);
    if patch.iter().any(is_marker) {
        *target = patch.iter().filter(|e| !is_marker(e)).cloned().collect();
        return Ok(());
    }
    for e in patch {
        let Value::Object(eo) = e else {
            return Err(format!("list element is not an object: {e}"));
        };
        let kv = eo
            .get(key)
            .ok_or_else(|| format!("map: {e} does not contain declared merge key: {key}"))?;
        let pos = target.iter().position(|x| x.get(key) == Some(kv));
        match (directive(e), pos) {
            (Some("delete"), Some(i)) => {
                target.remove(i);
            }
            (Some("delete"), None) => {}
            (_, Some(i)) => {
                if let Value::Object(tm) = &mut target[i] {
                    merge_obj(child, tm, eo)?;
                }
            }
            (_, None) => {
                let mut m = Map::new();
                merge_obj(child, &mut m, eo)?;
                target.push(Value::Object(m));
            }
        }
    }
    Ok(())
}

fn merge_obj(ty: &str, t: &mut Map<String, Value>, p: &Map<String, Value>) -> Result<(), String> {
    match p.get("$patch").and_then(Value::as_str) {
        Some("replace") => {
            *t = p
                .iter()
                .filter(|(k, _)| k.as_str() != "$patch")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            return Ok(());
        }
        Some("delete") => {
            t.clear();
            return Ok(());
        }
        Some("merge") | None => {}
        Some(other) => return Err(format!("unknown patch strategy: {other}")),
    }
    for (k, v) in p {
        if is_directive(k) {
            continue;
        }
        if v.is_null() {
            t.remove(k);
            continue;
        }
        let info = lookup(ty, k);
        let child = info.map_or("", |i| i.child);
        match v {
            Value::Object(po) => {
                if directive(v) == Some("delete") {
                    t.remove(k);
                    continue;
                }
                let e = t
                    .entry(k.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !e.is_object() {
                    *e = Value::Object(Map::new());
                }
                if let Value::Object(tm) = e {
                    merge_obj(child, tm, po)?;
                }
            }
            Value::Array(pa) => match info.and_then(|i| i.list) {
                Some(List::Key(mk)) => {
                    let e = t
                        .entry(k.clone())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if !e.is_array() {
                        *e = Value::Array(Vec::new());
                    }
                    if let Value::Array(ta) = e {
                        merge_keyed(child, mk, ta, pa)?;
                    }
                }
                Some(List::Set) => {
                    let e = t
                        .entry(k.clone())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if !e.is_array() {
                        *e = Value::Array(Vec::new());
                    }
                    if let Value::Array(ta) = e {
                        for x in pa {
                            if !ta.contains(x) {
                                ta.push(x.clone());
                            }
                        }
                    }
                }
                None => {
                    t.insert(k.clone(), v.clone());
                }
            },
            _ => {
                t.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in p {
        if let Some(f) = k.strip_prefix("$deleteFromPrimitiveList/") {
            if let (Some(Value::Array(ta)), Value::Array(del)) = (t.get_mut(f), v) {
                ta.retain(|x| !del.contains(x));
            }
        } else if let Some(f) = k.strip_prefix("$setElementOrder/")
            && let (Some(Value::Array(ta)), Value::Array(order)) = (t.get_mut(f), v)
        {
            match lookup(ty, f).and_then(|i| i.list) {
                Some(List::Key(mk)) => reorder(ta, order, Some(mk)),
                Some(List::Set) => reorder(ta, order, None),
                None => {}
            }
        }
    }
    if let Some(Value::Array(keep)) = p.get("$retainKeys") {
        t.retain(|k, _| keep.iter().any(|x| x.as_str() == Some(k)));
    }
    Ok(())
}

pub fn strategic_merge_patch(kind: &str, target: &mut Value, patch: &Value) -> Result<(), String> {
    match (target, patch) {
        (Value::Object(t), Value::Object(p)) => merge_obj(root_type(kind), t, p),
        _ => Err("strategic merge patch and target must be objects".into()),
    }
}

fn walk(ty: &str, m: &Map<String, Value>, top: bool) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in m {
        if top && (k == "apiVersion" || k == "kind") {
            continue;
        }
        if ty == "ObjectMeta"
            && matches!(
                k.as_str(),
                "name"
                    | "namespace"
                    | "uid"
                    | "resourceVersion"
                    | "generation"
                    | "creationTimestamp"
                    | "selfLink"
                    | "managedFields"
            )
        {
            continue;
        }
        let info = lookup(ty, k);
        let child = info.map_or("", |i| i.child);
        let node = match v {
            Value::Object(o) if !o.is_empty() => {
                let w = walk(child, o, false);
                if w.is_empty() {
                    continue;
                }
                Value::Object(w)
            }
            Value::Array(a) => match info.and_then(|i| i.list) {
                Some(List::Key(mk)) => {
                    let mut n = Map::new();
                    for e in a {
                        let (Some(kv), Value::Object(eo)) = (e.get(mk), e) else {
                            continue;
                        };
                        let mut item = walk(child, eo, false);
                        item.insert(".".into(), json!({}));
                        n.insert(format!("k:{}", json!({ mk: kv })), Value::Object(item));
                    }
                    Value::Object(n)
                }
                Some(List::Set) => Value::Object(
                    a.iter()
                        .map(|x| (format!("v:{x}"), json!({})))
                        .collect::<Map<_, _>>(),
                ),
                None => json!({}),
            },
            _ => json!({}),
        };
        out.insert(format!("f:{k}"), node);
    }
    out
}

type Paths = BTreeSet<Vec<String>>;

fn flatten(set: &Map<String, Value>, prefix: &mut Vec<String>, out: &mut Paths) {
    for (k, v) in set {
        if k == "." {
            continue;
        }
        prefix.push(k.clone());
        let children = v.as_object().filter(|c| c.keys().any(|x| x != "."));
        if children.is_none() || k.starts_with("k:") {
            out.insert(prefix.clone());
        }
        if let Some(c) = children {
            flatten(c, prefix, out);
        }
        prefix.pop();
    }
}

fn build(paths: &Paths) -> Map<String, Value> {
    let mut root = Map::new();
    for p in paths {
        let mut cur = &mut root;
        for t in p {
            let e = cur.entry(t.clone()).or_insert_with(|| {
                if t.starts_with("k:") {
                    json!({".": {}})
                } else {
                    json!({})
                }
            });
            cur = match e.as_object_mut() {
                Some(m) => m,
                None => break,
            };
        }
    }
    root
}

fn key_matches(e: &Value, key: &Value) -> bool {
    key.as_object()
        .is_some_and(|k| k.iter().all(|(n, v)| e.get(n) == Some(v)))
}

fn step<'a>(v: &'a Value, token: &str) -> Option<&'a Value> {
    if let Some(n) = token.strip_prefix("f:") {
        v.get(n)
    } else if let Some(k) = token.strip_prefix("k:") {
        let key: Value = serde_json::from_str(k).ok()?;
        v.as_array()?.iter().find(|e| key_matches(e, &key))
    } else if let Some(x) = token.strip_prefix("v:") {
        let val: Value = serde_json::from_str(x).ok()?;
        v.as_array()?.iter().find(|e| **e == val)
    } else {
        None
    }
}

fn step_mut<'a>(v: &'a mut Value, token: &str) -> Option<&'a mut Value> {
    if let Some(n) = token.strip_prefix("f:") {
        v.get_mut(n)
    } else if let Some(k) = token.strip_prefix("k:") {
        let key: Value = serde_json::from_str(k).ok()?;
        v.as_array_mut()?.iter_mut().find(|e| key_matches(e, &key))
    } else {
        None
    }
}

fn get_path<'a>(root: &'a Value, tokens: &[String]) -> Option<&'a Value> {
    let mut cur = root;
    for t in tokens {
        cur = step(cur, t)?;
    }
    Some(cur)
}

fn remove_path(root: &mut Value, tokens: &[String]) {
    let Some((last, init)) = tokens.split_last() else {
        return;
    };
    let mut cur = root;
    for t in init {
        cur = match step_mut(cur, t) {
            Some(n) => n,
            None => return,
        };
    }
    if let Some(n) = last.strip_prefix("f:") {
        if let Value::Object(m) = cur {
            m.remove(n);
        }
    } else if let Some(k) = last.strip_prefix("k:") {
        if let (Value::Array(a), Ok(key)) = (cur, serde_json::from_str::<Value>(k)) {
            a.retain(|e| !key_matches(e, &key));
        }
    } else if let Some(x) = last.strip_prefix("v:")
        && let (Value::Array(a), Ok(val)) = (cur, serde_json::from_str::<Value>(x))
    {
        a.retain(|e| *e != val);
    }
}

fn format_path(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| {
            if let Some(n) = t.strip_prefix("f:") {
                format!(".{n}")
            } else if let Some(k) = t.strip_prefix("k:") {
                let pairs = serde_json::from_str::<Map<String, Value>>(k)
                    .map(|m| {
                        m.iter()
                            .map(|(n, v)| format!("{n}={v}"))
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                format!("[{pairs}]")
            } else if let Some(v) = t.strip_prefix("v:") {
                format!("[={v}]")
            } else {
                t.clone()
            }
        })
        .collect()
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn read_entries(obj: &Value) -> Vec<(Value, Paths)> {
    obj.pointer("/metadata/managedFields")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|e| {
                    let mut paths = Paths::new();
                    if let Some(f) = e.get("fieldsV1").and_then(Value::as_object) {
                        flatten(f, &mut Vec::new(), &mut paths);
                    }
                    (e.clone(), paths)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn apply_inner(
    kind: &str,
    manager: &str,
    live: Option<&Value>,
    applied: &Value,
    force: bool,
) -> Result<Value, String> {
    let Value::Object(am) = applied else {
        return Err("applied configuration must be an object".into());
    };
    if live.is_some_and(|l| !l.is_object()) {
        return Err("live object must be an object".into());
    }
    let ty = root_type(kind);
    let mut cm = am.clone();
    if let Some(Value::Object(meta)) = cm.get_mut("metadata") {
        meta.remove(MANAGED);
    }
    let mut new_paths = Paths::new();
    flatten(&walk(ty, &cm, true), &mut Vec::new(), &mut new_paths);
    let api = am
        .get("apiVersion")
        .and_then(Value::as_str)
        .unwrap_or("v1")
        .to_string();
    let clean = Value::Object(cm);
    let mut result = live.cloned().unwrap_or_else(|| Value::Object(Map::new()));
    let mut entries = read_entries(&result);
    let mut touched = vec![false; entries.len()];
    let ours = entries.iter().position(|(e, _)| {
        e.get("manager").and_then(Value::as_str) == Some(manager)
            && e.get("operation").and_then(Value::as_str) == Some("Apply")
    });
    let prev = ours.map(|i| entries[i].1.clone()).unwrap_or_default();

    let mut conflicts: Vec<(usize, Vec<String>)> = Vec::new();
    for (i, (_, ps)) in entries.iter().enumerate() {
        if Some(i) == ours {
            continue;
        }
        for p in ps.intersection(&new_paths) {
            if p.last().is_some_and(|t| t.starts_with("k:")) {
                continue;
            }
            if let (Some(a), Some(b)) = (get_path(&result, p), get_path(&clean, p))
                && !same(a, b)
            {
                conflicts.push((i, p.clone()));
            }
        }
    }
    if !conflicts.is_empty() && !force {
        let lines: Vec<String> = conflicts
            .iter()
            .map(|(i, p)| {
                let who = entries[*i]
                    .0
                    .get("manager")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!("conflict with \"{who}\": {}", format_path(p))
            })
            .collect();
        let n = lines.len();
        return Err(format!(
            "Apply failed with {n} conflict{}: {}",
            if n == 1 { "" } else { "s" },
            lines.join("\n")
        ));
    }
    for (i, p) in &conflicts {
        entries[*i].1.remove(p);
        touched[*i] = true;
    }

    for p in prev.difference(&new_paths) {
        let kept_by_new = new_paths.iter().any(|q| q.starts_with(p));
        let kept_by_other = entries
            .iter()
            .enumerate()
            .any(|(i, (_, ps))| Some(i) != ours && ps.iter().any(|q| q.starts_with(p)));
        if !kept_by_new && !kept_by_other {
            remove_path(&mut result, p);
        }
    }

    strategic_merge_patch(kind, &mut result, &clean)?;

    let mine = json!({
        "manager": manager,
        "operation": "Apply",
        "apiVersion": api,
        "time": now_rfc3339(),
        "fieldsType": "FieldsV1",
        "fieldsV1": Value::Object(build(&new_paths)),
    });
    let mut out = Vec::with_capacity(entries.len() + 1);
    for (i, (mut e, ps)) in entries.into_iter().enumerate() {
        if Some(i) == ours {
            out.push(mine.clone());
            continue;
        }
        if touched[i] {
            if ps.is_empty() {
                continue;
            }
            e["fieldsV1"] = Value::Object(build(&ps));
        }
        out.push(e);
    }
    if ours.is_none() {
        out.push(mine);
    }
    if let Value::Object(r) = &mut result
        && let Value::Object(meta) = r.entry("metadata").or_insert_with(|| json!({}))
    {
        meta.insert(MANAGED.into(), Value::Array(out));
    }
    Ok(result)
}

pub fn apply_patch(
    kind: &str,
    manager: &str,
    live: Option<&Value>,
    applied: &Value,
) -> Result<Value, String> {
    apply_inner(kind, manager, live, applied, false)
}

pub fn apply_patch_force(
    kind: &str,
    manager: &str,
    live: Option<&Value>,
    applied: &Value,
) -> Result<Value, String> {
    apply_inner(kind, manager, live, applied, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! mp_case {
        ($name:ident, $target:expr, $patch:expr, $expected:expr) => {
            #[test]
            fn $name() {
                let mut t: Value = $target;
                json_merge_patch(&mut t, &$patch);
                assert_eq!(t, $expected);
            }
        };
    }

    macro_rules! jp_ok {
        ($name:ident, $doc:expr, $ops:expr, $expected:expr) => {
            #[test]
            fn $name() {
                let mut d: Value = $doc;
                json_patch(&mut d, &$ops).unwrap();
                assert_eq!(d, $expected);
            }
        };
    }

    macro_rules! jp_err {
        ($name:ident, $doc:expr, $ops:expr) => {
            #[test]
            fn $name() {
                let mut d: Value = $doc;
                let before = d.clone();
                assert!(json_patch(&mut d, &$ops).is_err());
                assert_eq!(d, before);
            }
        };
    }

    mp_case!(mp_01, json!({"a":"b"}), json!({"a":"c"}), json!({"a":"c"}));
    mp_case!(
        mp_02,
        json!({"a":"b"}),
        json!({"b":"c"}),
        json!({"a":"b","b":"c"})
    );
    mp_case!(mp_03, json!({"a":"b"}), json!({"a":null}), json!({}));
    mp_case!(
        mp_04,
        json!({"a":"b","b":"c"}),
        json!({"a":null}),
        json!({"b":"c"})
    );
    mp_case!(
        mp_05,
        json!({"a":["b"]}),
        json!({"a":"c"}),
        json!({"a":"c"})
    );
    mp_case!(
        mp_06,
        json!({"a":"c"}),
        json!({"a":["b"]}),
        json!({"a":["b"]})
    );
    mp_case!(
        mp_07,
        json!({"a":{"b":"c"}}),
        json!({"a":{"b":"d","c":null}}),
        json!({"a":{"b":"d"}})
    );
    mp_case!(
        mp_08,
        json!({"a":[{"b":"c"}]}),
        json!({"a":[1]}),
        json!({"a":[1]})
    );
    mp_case!(
        mp_09,
        json!(["a", "b"]),
        json!(["c", "d"]),
        json!(["c", "d"])
    );
    mp_case!(mp_10, json!({"a":"b"}), json!(["c"]), json!(["c"]));
    mp_case!(mp_11, json!({"a":"foo"}), json!(null), json!(null));
    mp_case!(mp_12, json!({"a":"foo"}), json!("bar"), json!("bar"));
    mp_case!(
        mp_13,
        json!({"e":null}),
        json!({"a":1}),
        json!({"e":null,"a":1})
    );
    mp_case!(
        mp_14,
        json!([1, 2]),
        json!({"a":"b","c":null}),
        json!({"a":"b"})
    );
    mp_case!(
        mp_15,
        json!({}),
        json!({"a":{"bb":{"ccc":null}}}),
        json!({"a":{"bb":{}}})
    );

    jp_ok!(
        jp_a1,
        json!({"foo":"bar"}),
        json!([{"op":"add","path":"/baz","value":"qux"}]),
        json!({"baz":"qux","foo":"bar"})
    );
    jp_ok!(
        jp_a2,
        json!({"foo":["bar","baz"]}),
        json!([{"op":"add","path":"/foo/1","value":"qux"}]),
        json!({"foo":["bar","qux","baz"]})
    );
    jp_ok!(
        jp_a3,
        json!({"baz":"qux","foo":"bar"}),
        json!([{"op":"remove","path":"/baz"}]),
        json!({"foo":"bar"})
    );
    jp_ok!(
        jp_a4,
        json!({"foo":["bar","qux","baz"]}),
        json!([{"op":"remove","path":"/foo/1"}]),
        json!({"foo":["bar","baz"]})
    );
    jp_ok!(
        jp_a5,
        json!({"baz":"qux","foo":"bar"}),
        json!([{"op":"replace","path":"/baz","value":"boo"}]),
        json!({"baz":"boo","foo":"bar"})
    );
    jp_ok!(
        jp_a6,
        json!({"foo":{"bar":"baz","waldo":"fred"},"qux":{"corge":"grault"}}),
        json!([{"op":"move","from":"/foo/waldo","path":"/qux/thud"}]),
        json!({"foo":{"bar":"baz"},"qux":{"corge":"grault","thud":"fred"}})
    );
    jp_ok!(
        jp_a7,
        json!({"foo":["all","grass","cows","eat"]}),
        json!([{"op":"move","from":"/foo/1","path":"/foo/3"}]),
        json!({"foo":["all","cows","eat","grass"]})
    );
    jp_ok!(
        jp_a8,
        json!({"baz":"qux","foo":["a",2,"c"]}),
        json!([{"op":"test","path":"/baz","value":"qux"},{"op":"test","path":"/foo/1","value":2}]),
        json!({"baz":"qux","foo":["a",2,"c"]})
    );
    jp_err!(
        jp_a9,
        json!({"baz":"qux"}),
        json!([{"op":"test","path":"/baz","value":"bar"}])
    );
    jp_ok!(
        jp_a10,
        json!({"foo":"bar"}),
        json!([{"op":"add","path":"/child","value":{"grandchild":{}}}]),
        json!({"foo":"bar","child":{"grandchild":{}}})
    );
    jp_ok!(
        jp_a11,
        json!({"foo":"bar"}),
        json!([{"op":"add","path":"/baz","value":"qux","xyz":123}]),
        json!({"foo":"bar","baz":"qux"})
    );
    jp_err!(
        jp_a12,
        json!({"foo":"bar"}),
        json!([{"op":"add","path":"/baz/bat","value":"qux"}])
    );
    jp_ok!(
        jp_a14,
        json!({"/":9,"~1":10}),
        json!([{"op":"test","path":"/~01","value":10}]),
        json!({"/":9,"~1":10})
    );
    jp_err!(
        jp_a15,
        json!({"/":9,"~1":10}),
        json!([{"op":"test","path":"/~01","value":"10"}])
    );
    jp_ok!(
        jp_a16,
        json!({"foo":["bar"]}),
        json!([{"op":"add","path":"/foo/-","value":["abc","def"]}]),
        json!({"foo":["bar",["abc","def"]]})
    );
    jp_ok!(
        jp_copy,
        json!({"a":{"b":1}}),
        json!([{"op":"copy","from":"/a","path":"/c"}]),
        json!({"a":{"b":1},"c":{"b":1}})
    );
    jp_ok!(
        jp_escaped_slash,
        json!({"a/b":1}),
        json!([{"op":"replace","path":"/a~1b","value":2}]),
        json!({"a/b":2})
    );
    jp_ok!(
        jp_replace_root,
        json!({"a":1}),
        json!([{"op":"replace","path":"","value":[1]}]),
        json!([1])
    );
    jp_err!(
        jp_remove_missing,
        json!({"a":1}),
        json!([{"op":"remove","path":"/b"}])
    );
    jp_err!(
        jp_index_out_of_range,
        json!({"a":[1]}),
        json!([{"op":"add","path":"/a/3","value":0}])
    );
    jp_err!(
        jp_atomic,
        json!({"a":1}),
        json!([{"op":"add","path":"/b","value":2},{"op":"test","path":"/a","value":9}])
    );
    jp_err!(
        jp_unknown_op,
        json!({"a":1}),
        json!([{"op":"bogus","path":"/a"}])
    );
    jp_err!(
        jp_move_into_child,
        json!({"a":{"b":1}}),
        json!([{"op":"move","from":"/a","path":"/a/c"}])
    );

    fn smp(kind: &str, target: Value, patch: Value) -> Value {
        let mut t = target;
        strategic_merge_patch(kind, &mut t, &patch).unwrap();
        t
    }

    #[test]
    fn smp_containers_merge_by_name() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a","image":"x"},{"name":"b","image":"y"}]}}),
            json!({"spec":{"containers":[{"name":"a","image":"z"}]}}),
        );
        assert_eq!(
            r,
            json!({"spec":{"containers":[{"name":"a","image":"z"},{"name":"b","image":"y"}]}})
        );
    }

    #[test]
    fn smp_container_appended() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a"}]}}),
            json!({"spec":{"containers":[{"name":"c","image":"i"}]}}),
        );
        assert_eq!(
            r["spec"]["containers"],
            json!([{"name":"a"},{"name":"c","image":"i"}])
        );
    }

    #[test]
    fn smp_delete_container_directive() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a"},{"name":"b"}]}}),
            json!({"spec":{"containers":[{"name":"a","$patch":"delete"}]}}),
        );
        assert_eq!(r["spec"]["containers"], json!([{"name":"b"}]));
    }

    #[test]
    fn smp_env_merge_and_duplicate_names() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a","env":[{"name":"X","value":"1"}]}]}}),
            json!({"spec":{"containers":[{"name":"a","env":[
                {"name":"X","value":"2"},{"name":"Y","value":"a"},{"name":"Y","value":"b"}
            ]}]}}),
        );
        assert_eq!(
            r["spec"]["containers"][0]["env"],
            json!([{"name":"X","value":"2"},{"name":"Y","value":"b"}])
        );
    }

    #[test]
    fn smp_null_removes_field() {
        let r = smp(
            "Deployment",
            json!({"spec":{"replicas":3,"paused":true}}),
            json!({"spec":{"replicas":null}}),
        );
        assert_eq!(r, json!({"spec":{"paused":true}}));
    }

    #[test]
    fn smp_retain_keys() {
        let r = smp(
            "Deployment",
            json!({"spec":{"strategy":{"type":"RollingUpdate","rollingUpdate":{"maxSurge":1}}}}),
            json!({"spec":{"strategy":{"$retainKeys":["type"],"type":"Recreate"}}}),
        );
        assert_eq!(r["spec"]["strategy"], json!({"type":"Recreate"}));
    }

    #[test]
    fn smp_replace_element() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a","image":"x","args":["1"]}]}}),
            json!({"spec":{"containers":[{"name":"a","image":"q","$patch":"replace"}]}}),
        );
        assert_eq!(r["spec"]["containers"], json!([{"name":"a","image":"q"}]));
    }

    #[test]
    fn smp_replace_whole_list() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a"},{"name":"b"}]}}),
            json!({"spec":{"containers":[{"$patch":"replace"},{"name":"c"}]}}),
        );
        assert_eq!(r["spec"]["containers"], json!([{"name":"c"}]));
    }

    #[test]
    fn smp_delete_from_primitive_list() {
        let r = smp(
            "Pod",
            json!({"metadata":{"finalizers":["a","b","c"]}}),
            json!({"metadata":{"$deleteFromPrimitiveList/finalizers":["b"]}}),
        );
        assert_eq!(r["metadata"]["finalizers"], json!(["a", "c"]));
    }

    #[test]
    fn smp_finalizers_union() {
        let r = smp(
            "Pod",
            json!({"metadata":{"finalizers":["a"]}}),
            json!({"metadata":{"finalizers":["a","b"]}}),
        );
        assert_eq!(r["metadata"]["finalizers"], json!(["a", "b"]));
    }

    #[test]
    fn smp_ports_merge_key_and_order() {
        let r = smp(
            "Pod",
            json!({"spec":{"containers":[{"name":"a","ports":[
                {"containerPort":80,"name":"http"},{"containerPort":443,"name":"https"}
            ]}]}}),
            json!({"spec":{"containers":[{"name":"a",
                "$setElementOrder/ports":[{"containerPort":8080},{"containerPort":443},{"containerPort":80}],
                "ports":[{"containerPort":8080,"name":"alt"},{"containerPort":80,"protocol":"TCP"}]
            }]}}),
        );
        assert_eq!(
            r["spec"]["containers"][0]["ports"],
            json!([
                {"containerPort":8080,"name":"alt"},
                {"containerPort":443,"name":"https"},
                {"containerPort":80,"name":"http","protocol":"TCP"}
            ])
        );
    }

    #[test]
    fn smp_tolerations_replaced() {
        let r = smp(
            "Pod",
            json!({"spec":{"tolerations":[{"key":"a"},{"key":"b"}]}}),
            json!({"spec":{"tolerations":[{"key":"c"}]}}),
        );
        assert_eq!(r["spec"]["tolerations"], json!([{"key":"c"}]));
    }

    #[test]
    fn smp_service_ports_by_port() {
        let r = smp(
            "Service",
            json!({"spec":{"ports":[{"port":80,"targetPort":8080},{"port":443}]}}),
            json!({"spec":{"ports":[{"port":80,"targetPort":9090}]}}),
        );
        assert_eq!(
            r["spec"]["ports"],
            json!([{"port":80,"targetPort":9090},{"port":443}])
        );
    }

    #[test]
    fn smp_status_conditions_by_type() {
        let r = smp(
            "Pod",
            json!({"status":{"conditions":[{"type":"Ready","status":"False"},{"type":"Init","status":"True"}]}}),
            json!({"status":{"conditions":[{"type":"Ready","status":"True"}]}}),
        );
        assert_eq!(
            r["status"]["conditions"],
            json!([{"type":"Ready","status":"True"},{"type":"Init","status":"True"}])
        );
    }

    #[test]
    fn smp_deployment_template_containers() {
        let r = smp(
            "Deployment",
            json!({"spec":{"template":{"spec":{"containers":[{"name":"a","image":"x"}],
                "volumes":[{"name":"v","emptyDir":{}}]}}}}),
            json!({"spec":{"template":{"spec":{"containers":[{"name":"a","image":"y",
                "volumeMounts":[{"mountPath":"/d","name":"v"}]}],
                "volumes":[{"name":"w","emptyDir":{}}]}}}}),
        );
        let s = &r["spec"]["template"]["spec"];
        assert_eq!(s["containers"][0]["image"], json!("y"));
        assert_eq!(
            s["containers"][0]["volumeMounts"][0]["mountPath"],
            json!("/d")
        );
        assert_eq!(s["volumes"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn smp_cronjob_nested_containers() {
        let r = smp(
            "CronJob",
            json!({"spec":{"jobTemplate":{"spec":{"template":{"spec":{"containers":[{"name":"a","image":"x"}]}}}}}}),
            json!({"spec":{"jobTemplate":{"spec":{"template":{"spec":{"containers":[{"name":"b"}]}}}}}}),
        );
        assert_eq!(
            r["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn smp_missing_merge_key_errors() {
        let mut t = json!({"spec":{"containers":[{"name":"a"}]}});
        let e = strategic_merge_patch(
            "Pod",
            &mut t,
            &json!({"spec":{"containers":[{"image":"x"}]}}),
        );
        assert!(e.unwrap_err().contains("merge key"));
    }

    #[test]
    fn smp_unknown_strategy_errors() {
        let mut t = json!({"spec":{}});
        let e = strategic_merge_patch("Pod", &mut t, &json!({"spec":{"$patch":"zzz"}}));
        assert!(e.is_err());
    }

    #[test]
    fn smp_unknown_kind_replaces_lists() {
        let r = smp(
            "Widget",
            json!({"spec":{"containers":[{"name":"a"},{"name":"b"}]}}),
            json!({"spec":{"containers":[{"name":"c"}]}}),
        );
        assert_eq!(r["spec"]["containers"], json!([{"name":"c"}]));
    }

    #[test]
    fn smp_preserves_last_applied_annotation() {
        let value = r#"{"kind":"Pod"}"#;
        let r = smp(
            "Pod",
            json!({"metadata":{"annotations":{"keep":"1"}}}),
            json!({"metadata":{"annotations":{ last_applied_annotation_key(): value }}}),
        );
        assert_eq!(r["metadata"]["annotations"][LAST_APPLIED], json!(value));
        assert_eq!(r["metadata"]["annotations"]["keep"], json!("1"));
        assert_eq!(
            last_applied_annotation_key(),
            "kubectl.kubernetes.io/last-applied-configuration"
        );
    }

    #[test]
    fn smp_delete_map_field() {
        let r = smp(
            "Pod",
            json!({"metadata":{"labels":{"a":"1"},"name":"p"}}),
            json!({"metadata":{"labels":{"$patch":"delete"}}}),
        );
        assert_eq!(r, json!({"metadata":{"name":"p"}}));
    }

    #[test]
    fn smp_owner_refs_and_pull_secrets() {
        let r = smp(
            "Pod",
            json!({"metadata":{"ownerReferences":[{"uid":"1","name":"a"}]},
                "spec":{"imagePullSecrets":[{"name":"s1"}]}}),
            json!({"metadata":{"ownerReferences":[{"uid":"1","name":"b"},{"uid":"2","name":"c"}]},
                "spec":{"imagePullSecrets":[{"name":"s2"}]}}),
        );
        assert_eq!(
            r["metadata"]["ownerReferences"],
            json!([{"uid":"1","name":"b"},{"uid":"2","name":"c"}])
        );
        assert_eq!(
            r["spec"]["imagePullSecrets"],
            json!([{"name":"s1"},{"name":"s2"}])
        );
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn gen_value(r: &mut Rng, depth: u32, nulls: bool) -> Value {
        match r.next() % 6 {
            0 if nulls => Value::Null,
            1 => json!(r.next() % 10),
            2 => json!(format!("s{}", r.next() % 3)),
            3 => json!([r.next() % 3, r.next() % 3]),
            4 if depth > 0 => gen_object(r, depth - 1, nulls),
            _ => json!(true),
        }
    }

    fn gen_object(r: &mut Rng, depth: u32, nulls: bool) -> Value {
        let mut m = Map::new();
        for _ in 0..(r.next() % 4) {
            let k = ["a", "b", "c"][(r.next() % 3) as usize];
            m.insert(k.to_string(), gen_value(r, depth, nulls));
        }
        Value::Object(m)
    }

    #[test]
    fn merge_patch_is_idempotent() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..500 {
            let target = gen_object(&mut r, 3, false);
            let patch = gen_object(&mut r, 3, true);
            let mut once = target.clone();
            json_merge_patch(&mut once, &patch);
            let mut twice = once.clone();
            json_merge_patch(&mut twice, &patch);
            assert_eq!(once, twice);
        }
    }

    #[test]
    fn strategic_patch_is_idempotent() {
        let mut r = Rng(0xD1B5_4A32_D192_ED03);
        for _ in 0..500 {
            let target = gen_object(&mut r, 3, false);
            let patch = gen_object(&mut r, 3, true);
            let mut once = target.clone();
            strategic_merge_patch("Widget", &mut once, &patch).unwrap();
            let mut twice = once.clone();
            strategic_merge_patch("Widget", &mut twice, &patch).unwrap();
            assert_eq!(once, twice);
        }
    }

    #[test]
    fn strategic_patch_lists_are_idempotent() {
        let target = json!({
            "metadata":{"finalizers":["x"]},
            "spec":{"containers":[{"name":"a","image":"1","env":[{"name":"E","value":"1"}]},{"name":"z"}]}
        });
        let patches = [
            json!({"spec":{"containers":[{"name":"a","env":[{"name":"E","value":"2"},{"name":"F","value":"3"}]},{"name":"n"}]}}),
            json!({"spec":{"containers":[{"name":"z","$patch":"delete"}]}}),
            json!({"spec":{"containers":[{"$patch":"replace"},{"name":"only"}]}}),
            json!({"metadata":{"finalizers":["y"],"$deleteFromPrimitiveList/finalizers":["x"]}}),
            json!({"spec":{"containers":[{"name":"a","$patch":"replace","image":"9"}]}}),
        ];
        for p in &patches {
            let once = smp("Pod", target.clone(), p.clone());
            let twice = smp("Pod", once.clone(), p.clone());
            assert_eq!(once, twice);
        }
    }

    fn deploy(replicas: i64, extra: Value) -> Value {
        let mut d = json!({
            "apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"d","labels":{"app":"x"}},
            "spec":{"replicas":replicas}
        });
        json_merge_patch(&mut d, &extra);
        d
    }

    fn entry<'a>(o: &'a Value, manager: &str) -> Option<&'a Value> {
        o["metadata"]["managedFields"]
            .as_array()?
            .iter()
            .find(|e| e["manager"] == manager)
    }

    #[test]
    fn ssa_create_records_managed_fields() {
        let applied = json!({
            "apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"d","labels":{"a":"1"}},
            "spec":{"replicas":3,"template":{"spec":{"containers":[{"name":"x","image":"i"}]}}}
        });
        let r = apply_patch("Deployment", "m1", None, &applied).unwrap();
        let e = entry(&r, "m1").unwrap();
        assert_eq!(e["operation"], "Apply");
        assert_eq!(e["apiVersion"], "apps/v1");
        assert_eq!(e["fieldsType"], "FieldsV1");
        assert!(e["time"].as_str().unwrap().ends_with('Z'));
        assert_eq!(
            e["fieldsV1"],
            json!({
                "f:metadata":{"f:labels":{"f:a":{}}},
                "f:spec":{
                    "f:replicas":{},
                    "f:template":{"f:spec":{"f:containers":{
                        "k:{\"name\":\"x\"}":{".":{},"f:image":{},"f:name":{}}
                    }}}
                }
            })
        );
        assert_eq!(r["spec"]["replicas"], 3);
    }

    #[test]
    fn ssa_two_managers_disjoint_fields() {
        let a = apply_patch("Deployment", "A", None, &deploy(3, json!({}))).unwrap();
        let b_cfg = json!({"apiVersion":"apps/v1","kind":"Deployment",
            "spec":{"paused":true}});
        let r = apply_patch("Deployment", "B", Some(&a), &b_cfg).unwrap();
        assert_eq!(r["spec"]["replicas"], 3);
        assert_eq!(r["spec"]["paused"], true);
        assert_eq!(r["metadata"]["managedFields"].as_array().unwrap().len(), 2);
        assert!(entry(&r, "A").unwrap()["fieldsV1"]["f:spec"]["f:replicas"].is_object());
        assert!(entry(&r, "B").unwrap()["fieldsV1"]["f:spec"]["f:paused"].is_object());
    }

    #[test]
    fn ssa_conflict_message() {
        let a = apply_patch("Deployment", "A", None, &deploy(3, json!({}))).unwrap();
        let e = apply_patch("Deployment", "B", Some(&a), &deploy(5, json!({}))).unwrap_err();
        assert_eq!(
            e,
            "Apply failed with 1 conflict: conflict with \"A\": .spec.replicas"
        );
    }

    #[test]
    fn ssa_same_value_shares_ownership() {
        let a = apply_patch("Deployment", "A", None, &deploy(3, json!({}))).unwrap();
        let r = apply_patch("Deployment", "B", Some(&a), &deploy(3, json!({}))).unwrap();
        assert!(entry(&r, "A").unwrap()["fieldsV1"]["f:spec"]["f:replicas"].is_object());
        assert!(entry(&r, "B").unwrap()["fieldsV1"]["f:spec"]["f:replicas"].is_object());
    }

    #[test]
    fn ssa_force_transfers_ownership() {
        let a = apply_patch("Deployment", "A", None, &deploy(3, json!({}))).unwrap();
        let r = apply_patch_force("Deployment", "B", Some(&a), &deploy(5, json!({}))).unwrap();
        assert_eq!(r["spec"]["replicas"], 5);
        let fa = &entry(&r, "A").unwrap()["fieldsV1"];
        assert!(fa["f:spec"].is_null());
        assert!(fa["f:metadata"]["f:labels"]["f:app"].is_object() || fa["f:metadata"].is_null());
        assert!(entry(&r, "B").unwrap()["fieldsV1"]["f:spec"]["f:replicas"].is_object());
    }

    #[test]
    fn ssa_removes_own_dropped_fields() {
        let first = deploy(1, json!({"metadata":{"labels":{"b":"2"}}}));
        let a = apply_patch("Deployment", "A", None, &first).unwrap();
        assert_eq!(a["metadata"]["labels"]["b"], "2");
        let r = apply_patch("Deployment", "A", Some(&a), &deploy(1, json!({}))).unwrap();
        assert!(r["metadata"]["labels"].get("b").is_none());
        assert_eq!(r["metadata"]["labels"]["app"], "x");
    }

    #[test]
    fn ssa_keeps_fields_owned_by_others() {
        let first = deploy(1, json!({"metadata":{"labels":{"b":"2"}}}));
        let a = apply_patch("Deployment", "A", None, &first).unwrap();
        let b_cfg = json!({"apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"labels":{"b":"2"}}});
        let both = apply_patch("Deployment", "B", Some(&a), &b_cfg).unwrap();
        let r = apply_patch("Deployment", "A", Some(&both), &deploy(1, json!({}))).unwrap();
        assert_eq!(r["metadata"]["labels"]["b"], "2");
    }

    #[test]
    fn ssa_update_operation_conflicts() {
        let mut live = deploy(3, json!({}));
        live["metadata"]["managedFields"] = json!([{
            "manager":"kubectl-edit","operation":"Update","apiVersion":"apps/v1",
            "fieldsType":"FieldsV1","fieldsV1":{"f:spec":{"f:replicas":{}}}
        }]);
        let e = apply_patch("Deployment", "A", Some(&live), &deploy(4, json!({}))).unwrap_err();
        assert!(e.contains("conflict with \"kubectl-edit\": .spec.replicas"));
    }

    #[test]
    fn ssa_removes_dropped_list_item() {
        let cfg = |names: &[&str]| {
            json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},
                "spec":{"containers":names.iter().map(|n| json!({"name":n,"image":"i"})).collect::<Vec<_>>()}})
        };
        let a = apply_patch("Pod", "A", None, &cfg(&["x", "y"])).unwrap();
        assert_eq!(a["spec"]["containers"].as_array().unwrap().len(), 2);
        let r = apply_patch("Pod", "A", Some(&a), &cfg(&["x"])).unwrap();
        assert_eq!(r["spec"]["containers"], json!([{"name":"x","image":"i"}]));
    }

    #[test]
    fn ssa_leaves_unowned_live_fields() {
        let live = json!({"apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"d"},"spec":{"paused":true,"replicas":1}});
        let r = apply_patch("Deployment", "A", Some(&live), &deploy(2, json!({}))).unwrap();
        assert_eq!(r["spec"]["paused"], true);
        assert_eq!(r["spec"]["replicas"], 2);
    }

    #[test]
    fn ssa_rejects_non_object() {
        assert!(apply_patch("Pod", "A", None, &json!([1])).is_err());
    }

    #[test]
    fn rfc3339_shape() {
        let t = now_rfc3339();
        assert_eq!(t.len(), 20);
        assert!(t.starts_with("20") && t.ends_with('Z'));
    }
}
