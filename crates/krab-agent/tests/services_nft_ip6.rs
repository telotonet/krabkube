#![cfg(target_os = "linux")]

use krab_agent::services::{build_node_rules, build_rules, nft_script_with_nodes, proxy_script};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::process::Command;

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

fn nft_check(initial: &str, updated: &str, cleaned: &str) {
    let out = Command::new("unshare")
        .args([
            "--net",
            "sh",
            "-eu",
            "-c",
            r#"
                nft 'add table ip krab_svc'
                nft 'add chain ip krab_svc filter-forward { type filter hook forward priority filter; policy accept; }'
                nft 'add rule ip krab_svc filter-forward counter'
                printf '%s' "$1" | nft -f -
                if nft list chain ip krab_svc filter-forward 2>/dev/null; then
                    exit 1
                fi
                nft -y list chain ip krab_svc reject-forward | grep -F 'priority -10;'
                aff=$(nft -t list sets | grep -E ' krab_svc aff-[0-9a-f]{16}$' | head -1 | awk '{print $NF}')
                test -n "$aff"
                nft "add element ip krab_svc $aff { 192.0.2.7 }"
                printf '%s' "$1" | nft -f -
                if nft list chain ip krab_svc filter-forward 2>/dev/null; then
                    exit 1
                fi
                nft -y list chain ip krab_svc reject-forward | grep -F 'priority -10;'
                nft "list set ip krab_svc $aff" | grep -F '192.0.2.7'
                chain=$(nft -t list chains | grep -E ' krab_svc a-[0-9a-f]{16}$' | head -1 | awk '{print $NF}')
                test -n "$chain"
                nft -y "list chain ip krab_svc $chain" | grep -F 'update @'
                nft 'add set ip krab_svc sticky { type ipv4_addr; flags timeout; }'
                nft 'add element ip krab_svc sticky { 192.0.2.10 timeout 1h }'
                printf '%s' "$2" | nft -f -
                nft list set ip krab_svc sticky | grep -F '192.0.2.10'
                nft "list set ip krab_svc $aff" | grep -F '192.0.2.7'
                printf '%s' "$2" | nft -f -
                nft list set ip krab_svc sticky | grep -F '192.0.2.10'
                nft "list set ip krab_svc $aff" | grep -F '192.0.2.7'
                nft -y list chain ip krab_svc reject-forward | grep -F 'priority -10;'
                for family in ip ip6; do
                    rules=$(nft list table "$family" krab_svc)
                    if printf '%s' "$rules" | grep -E '30300|30301|30302|masquerade'; then
                        exit 1
                    fi
                    [ "$(printf '%s' "$rules" | grep -c 'dnat')" -gt 0 ]
                done
                printf '%s' "$3" | nft -f -
                tables=$(nft list tables)
                if printf '%s' "$tables" | grep -Fx 'table ip6 krab_svc'; then
                    exit 1
                fi
                nft list set ip krab_svc sticky | grep -F '192.0.2.10'
            "#,
            "nft-service-proxy",
            initial,
            updated,
            cleaned,
        ])
        .output()
        .expect("run nft in a private network namespace");
    assert!(
        out.status.success(),
        "nft reconciliation failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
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
    // Local with the only ready endpoint on node-b: this node must drop, and
    // the family without any endpoint must reject.
    services.insert(
        "default/npz".to_string(),
        json!({
            "metadata": {"namespace": "default", "name": "npz"},
            "spec": {
                "clusterIP": "None",
                "type": "NodePort",
                "externalTrafficPolicy": "Local",
                "ports": [{"name": "nphttp", "protocol": "TCP", "port": 80, "nodePort": 30301}]
            }
        }),
    );
    slices.insert(
        "npz-IPv4".to_string(),
        json!({
            "metadata": {
                "namespace": "default",
                "name": "npz-IPv4",
                "labels": {"kubernetes.io/service-name": "npz"}
            },
            "addressType": "IPv4",
            "ports": [{"name": "nphttp", "protocol": "TCP", "port": 8090}],
            "endpoints": [{"addresses": ["10.42.9.11"], "conditions": {"ready": true}, "nodeName": "node-b"}]
        }),
    );
    // No ready endpoint at all: the verdict is reject.
    services.insert(
        "default/npn".to_string(),
        json!({
            "metadata": {"namespace": "default", "name": "npn"},
            "spec": {
                "clusterIP": "None",
                "type": "NodePort",
                "externalTrafficPolicy": "Cluster",
                "ports": [{"name": "nphttp", "protocol": "TCP", "port": 80, "nodePort": 30302}]
            }
        }),
    );
    slices.insert(
        "npn-IPv4".to_string(),
        json!({
            "metadata": {
                "namespace": "default",
                "name": "npn-IPv4",
                "labels": {"kubernetes.io/service-name": "npn"}
            },
            "addressType": "IPv4",
            "ports": [{"name": "nphttp", "protocol": "TCP", "port": 8090}],
            "endpoints": [{"addresses": ["10.42.9.12"], "conditions": {"ready": false}, "nodeName": "node-a"}]
        }),
    );
    // sessionAffinity: ClientIP — the affinity sets hold live stickiness and
    // must survive every reapply of a script that still serves the service.
    services.insert(
        "default/sticky".to_string(),
        json!({
            "metadata": {"namespace": "default", "name": "sticky"},
            "spec": {
                "clusterIPs": ["10.96.10.4", "fd00:10:96::4"],
                "type": "ClusterIP",
                "sessionAffinity": "ClientIP",
                "sessionAffinityConfig": {"clientIP": {"timeoutSeconds": 45}},
                "ports": [{"name": "http", "protocol": "TCP", "port": 80}]
            }
        }),
    );
    slices.insert(
        "sticky-IPv4".to_string(),
        slice(
            "sticky",
            "IPv4",
            "http",
            8080,
            &[("10.42.1.5", true), ("10.42.2.7", true)],
        ),
    );
    slices.insert(
        "sticky-IPv6".to_string(),
        slice(
            "sticky",
            "IPv6",
            "http",
            8080,
            &[("fd00:10:244:2::5", true), ("fd00:10:244:3::7", true)],
        ),
    );
    let rules = build_rules(&services, &slices);
    assert!(rules.iter().any(|r| r.ip.is_ipv6()), "built {rules:?}");
    let nodes = build_node_rules(&services, &slices, "node-a");
    assert_eq!(nodes.len(), 6, "built {nodes:?}");
    let script = proxy_script(&rules, &nodes, true);
    assert!(
        script.contains("fib daddr type local tcp dport 30300 meta mark set mark or 0x4000 dnat to 10.42.9.9:8090"),
        "missing v4 nodeport line"
    );
    assert!(
        script.contains("meta mark and 0x4000 == 0x4000 ip daddr != 224.0.0.0/4 meta mark set mark xor 0x4000 masquerade"),
        "Cluster NodePort must masquerade in a postrouting chain"
    );
    assert!(
        script.contains(
            "meta mark and 0x4000 == 0x4000 ip daddr == 224.0.0.0/4 meta mark set mark xor 0x4000"
        ),
        "marked multicast packets must lose the mark without being masqueraded"
    );
    assert!(
        script.contains("meta mark and 0x4000 == 0x4000 ip6 daddr != ff00::/8 meta mark set mark xor 0x4000 masquerade"),
        "the v6 table needs its own postrouting masquerade"
    );
    assert!(
        script.contains(
            "meta mark and 0x4000 == 0x4000 ip6 daddr == ff00::/8 meta mark set mark xor 0x4000"
        ),
        "the v6 table must clear the mark on marked multicast too"
    );
    assert!(
        script.contains("fib daddr type local tcp dport 30300 meta mark set mark or 0x4000 dnat to [fd00:10:244:9::9]:8090"),
        "missing v6 nodeport line"
    );
    assert!(script.contains("table ip6 krab_svc"));
    for line in [
        "add rule ip krab_svc reject-input ct state new ip daddr != 127.0.0.0/8 tcp dport 30301 drop",
        "add rule ip krab_svc reject-input ct state new ip daddr != 127.0.0.0/8 tcp dport 30302 reject",
        "add rule ip6 krab_svc reject-input ct state new ip6 daddr != ::1 tcp dport 30301 reject",
        "add rule ip6 krab_svc reject-input ct state new ip6 daddr != ::1 tcp dport 30302 reject",
    ] {
        assert!(script.contains(line), "missing {line} in\n{script}");
    }
    assert!(script.contains("dnat to [fd00:10:244:2::5]:9000"));
    assert!(
        script.contains("flags dynamic, timeout; timeout 45s;"),
        "the sticky service must create its affinity sets in\n{script}"
    );
    assert!(
        script.contains(" numgen random mod 2 vmap { 0 : goto a-"),
        "the sticky service must pick through a vmap of endpoint chains in\n{script}"
    );
    assert!(script.contains(
        "ct state new ip daddr { 10.96.10.1, 10.96.10.2, 10.96.10.3, 10.96.10.4 } reject"
    ));
    assert!(
        script.contains(
            "ct state new ip6 daddr { fd00:10:96::1, fd00:10:96::2, fd00:10:96::3, fd00:10:96::4 } reject"
        )
    );
    let without_nodeports = nft_script_with_nodes(&rules, &[]);
    let v4_rules: Vec<_> = rules.into_iter().filter(|r| r.ip.is_ipv4()).collect();
    let v4_script = nft_script_with_nodes(&v4_rules, &[]);
    nft_check(
        &script,
        &without_nodeports,
        &format!("destroy table ip6 krab_svc\n{v4_script}"),
    );
}
