// Open connections from cluster nodes to pods on this node, the way a
// kubelet node always can. The forward chain defaults to deny, so the
// addresses of the cluster's Node objects are published into it here.

use crate::client::Client;
use crate::watcher::{self, Msg};
use krab_controllers::util::name;
use krab_runtime::Runtime;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Internal IPs the forward chain can accept: IPv4 only, IPv6 and malformed
/// addresses are reported once so an IPv6-only node is visible in the log
/// instead of silently missing from node-to-pod flows.
pub fn internal_ips(
    nodes: &BTreeMap<String, Value>,
    reported: &mut BTreeSet<String>,
) -> BTreeSet<Ipv4Addr> {
    let mut out = BTreeSet::new();
    let previously_reported = std::mem::take(reported);
    for (n, node) in nodes {
        for a in node["status"]["addresses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["type"] == "InternalIP")
        {
            let Some(text) = a["address"].as_str() else {
                continue;
            };
            match text.parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => {
                    out.insert(ip);
                }
                Ok(IpAddr::V6(_)) | Err(_) => {
                    let key = format!("{n} {text}");
                    let is_new = !previously_reported.contains(&key);
                    if reported.insert(key) && is_new {
                        eprintln!(
                            "krab-agent: node sources: node {n} reports InternalIP {text:?}, \
                             only IPv4 addresses cross the forward chain"
                        );
                    }
                }
            }
        }
    }
    out
}

fn replace(nodes: &mut BTreeMap<String, Value>, items: Vec<Value>) {
    *nodes = items
        .into_iter()
        .map(|n| (name(&n).to_string(), n))
        .collect();
}

pub async fn run<R: Runtime>(c: Arc<Client>, rt: Arc<R>) -> Result<(), String> {
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(watcher::run(c.clone(), "/api/v1/nodes".into(), tx));
    let mut nodes: BTreeMap<String, Value> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reported: BTreeSet<String> = BTreeSet::new();
    loop {
        tokio::select! {
            m = rx.recv() => {
                match m {
                    Some(Msg::Reset(items)) => replace(&mut nodes, items),
                    Some(Msg::Upsert(n)) => { nodes.insert(name(&n).to_string(), n); }
                    Some(Msg::Delete(n)) => { nodes.remove(name(&n)); }
                    Some(Msg::Stale) => {}
                    None => return Ok(()),
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                while let Ok(m) = rx.try_recv() {
                    match m {
                        Msg::Reset(items) => replace(&mut nodes, items),
                        Msg::Upsert(n) => { nodes.insert(name(&n).to_string(), n); }
                        Msg::Delete(n) => { nodes.remove(name(&n)); }
                        Msg::Stale => {}
                    }
                }
            }
            _ = tick.tick() => {}
        }
        let addrs: Vec<Ipv4Addr> = internal_ips(&nodes, &mut reported).into_iter().collect();
        if let Err(e) = rt.set_node_sources(addrs).await {
            eprintln!("krab-agent: node sources: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn internal_v4_addresses_are_collected() {
        let mut nodes: BTreeMap<String, Value> = [
            (
                "cp".to_string(),
                json!({"metadata": {"name": "cp"}, "status": {"addresses": [
                    {"type": "InternalIP", "address": "172.32.89.2"},
                    {"type": "Hostname", "address": "cp"}
                ]}}),
            ),
            (
                "worker".to_string(),
                json!({"metadata": {"name": "worker"}, "status": {"addresses": [
                    {"type": "InternalIP", "address": "172.32.89.5"},
                    {"type": "InternalIP", "address": "fd00::5"},
                    {"type": "ExternalIP", "address": "203.0.113.5"}
                ]}}),
            ),
            (
                "broken".to_string(),
                json!({"metadata": {"name": "broken"}, "status": {"addresses": [
                    {"type": "InternalIP", "address": "not-an-ip"}
                ]}}),
            ),
            ("blank".to_string(), json!({"metadata": {"name": "blank"}})),
        ]
        .into_iter()
        .collect();
        let mut reported = BTreeSet::new();
        assert_eq!(
            internal_ips(&nodes, &mut reported),
            ["172.32.89.2", "172.32.89.5"]
                .into_iter()
                .map(|a| a.parse().unwrap())
                .collect()
        );
        assert_eq!(
            reported,
            ["worker fd00::5".to_string(), "broken not-an-ip".to_string()].into()
        );
        nodes.remove("broken");
        nodes.get_mut("worker").unwrap()["status"]["addresses"][1]["address"] = json!("fd00::6");
        assert_eq!(
            internal_ips(&nodes, &mut reported),
            ["172.32.89.2", "172.32.89.5"]
                .into_iter()
                .map(|a| a.parse().unwrap())
                .collect()
        );
        assert_eq!(reported, ["worker fd00::6".to_string()].into());

        nodes.clear();
        assert!(internal_ips(&nodes, &mut reported).is_empty());
        assert!(reported.is_empty());
    }
}
