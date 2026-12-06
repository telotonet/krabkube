#![cfg(target_os = "linux")]

use krab_agent::services::{build_node_rules, build_rules, nft_script_with_nodes};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

fn service(name: &str, v4: &str, v6: &str, pname: &str, port: u16) -> Value {
    json!({
        "metadata": {"namespace": "default", "name": name},
        "spec": {
            "clusterIPs": [v4, v6],
            "type": "ClusterIP",
            "ports": [{"name": pname, "protocol": "TCP", "port": port}]
        }
    })
}

fn slice(
    svc: &str,
    addr_type: &str,
    pname: &str,
    target_port: u16,
    addrs: &[(&str, bool)],
) -> Value {
    json!({
        "metadata": {
            "namespace": "default",
            "name": format!("{svc}-{addr_type}"),
            "labels": {"kubernetes.io/service-name": svc}
        },
        "addressType": addr_type,
        "ports": [{"name": pname, "protocol": "TCP", "port": target_port}],
        "endpoints": addrs
            .iter()
            .map(|(a, ready)| {
                json!({"addresses": [a], "conditions": {"ready": ready}})
            })
            .collect::<Vec<_>>()
    })
}

fn nft_check(script: &str) {
    // `nft -c` only validates userspace parsing; the hook restrictions that
    // matter here (masquerade is accepted only in a postrouting chain, dnat
    // only in prerouting/output) are enforced by the kernel. The script must
    // therefore be committed for real, in a private net namespace so the
    // host's netfilter is never touched.
    let mut child = Command::new("unshare")
        .args(["--net", "nft", "-f", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn unshare nft");
    child
        .stdin
        .as_mut()
        .expect("nft stdin")
        .write_all(script.as_bytes())
        .expect("write script");
    let out = child.wait_with_output().expect("wait nft");
    assert!(
        out.status.success(),
        "the kernel rejected the script:\n{script}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn dual_stack_service_script_passes_nft_check() {
    let uid = String::from_utf8(Command::new("id").arg("-u").output().expect("id -u").stdout)
        .expect("uid");
    if uid.trim() != "0" {
        eprintln!("skip: nft validation requires root and the nftables binary");
        return;
    }
    let mut services = BTreeMap::new();
    services.insert(
        "default/dual".to_string(),
        service("dual", "10.96.10.1", "fd00:10:96::1", "http", 80),
    );
    services.insert(
        "default/single".to_string(),
        service("single", "10.96.10.2", "fd00:10:96::2", "grpc", 50051),
    );
    services.insert(
        "default/empty".to_string(),
        service("empty", "10.96.10.3", "fd00:10:96::3", "grpc", 50051),
    );
    let mut slices = BTreeMap::new();
    slices.insert(
        "dual-IPv4".to_string(),
        slice(
            "dual",
            "IPv4",
            "http",
            8080,
            &[
                ("10.42.1.5", true),
                ("10.42.2.7", true),
                ("10.42.3.9", false),
            ],
        ),
    );
    slices.insert(
        "dual-IPv6".to_string(),
        slice(
            "dual",
            "IPv6",
            "http",
            8080,
            &[
                ("fd00:10:244:2::5", true),
                ("fd00:10:244:3::7", true),
                ("fd00:10:244:4::9", false),
            ],
        ),
    );
    slices.insert(
        "single-IPv4".to_string(),
        slice("single", "IPv4", "grpc", 9000, &[("10.42.1.5", true)]),
    );
    slices.insert(
        "single-IPv6".to_string(),
        slice(
            "single",
            "IPv6",
            "grpc",
            9000,
            &[("fd00:10:244:2::5", true)],
        ),
    );
    slices.insert(
        "empty-IPv4".to_string(),
        slice("empty", "IPv4", "grpc", 9000, &[("10.42.1.6", false)]),
    );
    slices.insert(
        "empty-IPv6".to_string(),
        slice(
            "empty",
            "IPv6",
            "grpc",
            9000,
            &[("fd00:10:244:2::6", false)],
        ),
    );
    services.insert(
        "default/np".to_string(),
        json!({
            "metadata": {"namespace": "default", "name": "np"},
            "spec": {
                "clusterIP": "None",
                "type": "NodePort",
                "externalTrafficPolicy": "Cluster",
                "ports": [{"name": "nphttp", "protocol": "TCP", "port": 80, "nodePort": 30300}]
            }
        }),
    );
    let mut np_slice = |addr_type: &str, addrs: &[&str]| {
        slices.insert(
            format!("np-{addr_type}"),
            json!({
                "metadata": {
                    "namespace": "default",
                    "name": format!("np-{addr_type}"),
                    "labels": {"kubernetes.io/service-name": "np"}
                },
                "addressType": addr_type,
                "ports": [{"name": "nphttp", "protocol": "TCP", "port": 8090}],
                "endpoints": addrs
                    .iter()
                    .map(|a| json!({"addresses": [a], "conditions": {"ready": true}, "nodeName": "node-b"}))
                    .collect::<Vec<_>>()
            }),
        );
    };
    np_slice("IPv4", &["10.42.9.9"]);
    np_slice("IPv6", &["fd00:10:244:9::9"]);
    let rules = build_rules(&services, &slices);
    assert!(rules.iter().any(|r| r.ip.is_ipv6()), "built {rules:?}");
    let nodes = build_node_rules(&services, &slices, "node-a");
    assert_eq!(nodes.len(), 2, "built {nodes:?}");
    let script = nft_script_with_nodes(&rules, &nodes);
    assert!(
        script.contains("fib daddr type local tcp dport 30300 meta mark set mark or 0x4000 dnat to 10.42.9.9:8090"),
        "missing v4 nodeport line"
    );
    assert!(
        script.contains("meta mark and 0x4000 == 0x4000 ip daddr != 224.0.0.0/4 masquerade"),
        "Cluster NodePort must masquerade in a postrouting chain"
    );
    assert!(
        script.contains("meta mark and 0x4000 == 0x4000 ip6 daddr != ff00::/8 masquerade"),
        "the v6 table needs its own postrouting masquerade"
    );
    assert!(
        script.contains("fib daddr type local tcp dport 30300 meta mark set mark or 0x4000 dnat to [fd00:10:244:9::9]:8090"),
        "missing v6 nodeport line"
    );
    assert!(script.contains("table ip6 krab_svc"));
    assert!(script.contains("dnat to [fd00:10:244:2::5]:9000"));
    assert!(script.contains("ct state new ip daddr { 10.96.10.1, 10.96.10.2, 10.96.10.3 } reject"));
    assert!(
        script.contains(
            "ct state new ip6 daddr { fd00:10:96::1, fd00:10:96::2, fd00:10:96::3 } reject"
        )
    );
    nft_check(&script);
    nft_check(&format!("destroy table ip6 krab_svc\n{script}"));
}
