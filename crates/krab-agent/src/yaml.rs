use serde_json::{Map, Value};

fn scalar(s: &str) -> Value {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return Value::String(s[1..s.len() - 1].replace("\\\"", "\""));
    }
    match s {
        "" | "~" | "null" => Value::Null,
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "{}" => Value::Object(Map::new()),
        "[]" => Value::Array(Vec::new()),
        _ => Value::String(s.to_string()),
    }
}

fn split_key(line: &str) -> Option<(&str, &str)> {
    if let Some(k) = line.strip_suffix(':') {
        return Some((k, ""));
    }
    let i = line.find(": ")?;
    Some((&line[..i], line[i + 2..].trim_start()))
}

fn is_seq(line: &str) -> bool {
    line == "-" || line.starts_with("- ")
}

fn block(lines: &mut [(usize, String)], mut i: usize, indent: usize) -> (Value, usize) {
    if is_seq(&lines[i].1) {
        let mut out = Vec::new();
        while i < lines.len() && lines[i].0 == indent && is_seq(&lines[i].1) {
            let rest = lines[i].1[1..].trim_start().to_string();
            if rest.is_empty() {
                i += 1;
                if i < lines.len() && lines[i].0 > indent {
                    let ind = lines[i].0;
                    let (v, n) = block(lines, i, ind);
                    out.push(v);
                    i = n;
                } else {
                    out.push(Value::Null);
                }
            } else if split_key(&rest).is_some() && !rest.starts_with(['"', '\'']) {
                let offset = lines[i].1.len() - rest.len();
                lines[i] = (indent + offset, rest);
                let ind = lines[i].0;
                let (v, n) = block(lines, i, ind);
                out.push(v);
                i = n;
            } else {
                out.push(scalar(&rest));
                i += 1;
            }
        }
        return (Value::Array(out), i);
    }
    let mut map = Map::new();
    while i < lines.len() && lines[i].0 == indent && !is_seq(&lines[i].1) {
        let Some((k, v)) = split_key(&lines[i].1) else {
            i += 1;
            continue;
        };
        let (k, v) = (k.trim().trim_matches('"').to_string(), v.to_string());
        i += 1;
        if v.is_empty() {
            let nested = i < lines.len()
                && (lines[i].0 > indent || (lines[i].0 == indent && is_seq(&lines[i].1)));
            if nested {
                let ind = lines[i].0;
                let (val, n) = block(lines, i, ind);
                map.insert(k, val);
                i = n;
            } else {
                map.insert(k, Value::Null);
            }
        } else {
            map.insert(k, scalar(&v));
        }
    }
    (Value::Object(map), i)
}

pub fn parse(text: &str) -> Value {
    let mut lines: Vec<(usize, String)> = text
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#') && t != "---"
        })
        .map(|l| {
            let t = l.trim_start();
            (l.len() - t.len(), t.trim_end().to_string())
        })
        .collect();
    if lines.is_empty() {
        return Value::Null;
    }
    let indent = lines[0].0;
    block(&mut lines, 0, indent).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kubeconfig_shape() {
        let v = parse(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: QUJD\n    server: https://127.0.0.1:6443\n  name: default\ncontexts:\n- context:\n    cluster: default\n    user: default\n  name: default\ncurrent-context: default\nkind: Config\nusers:\n- name: default\n  user:\n    client-certificate-data: REVG\n    token: \"t o\"\n",
        );
        assert_eq!(
            v["clusters"][0]["cluster"]["server"],
            "https://127.0.0.1:6443"
        );
        assert_eq!(v["clusters"][0]["name"], "default");
        assert_eq!(v["contexts"][0]["context"]["user"], "default");
        assert_eq!(v["users"][0]["user"]["token"], "t o");
        assert_eq!(v["current-context"], "default");
    }

    #[test]
    fn seq_at_key_indent() {
        let v = parse("a:\n- x: 1\n  y: 2\n- z\nb: c\n");
        assert_eq!(v["a"][0]["y"], "2");
        assert_eq!(v["a"][1], "z");
        assert_eq!(v["b"], "c");
    }
}
