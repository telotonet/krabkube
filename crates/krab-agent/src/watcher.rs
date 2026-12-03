use crate::client::Client;
use krab_controllers::util::s;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub enum Msg {
    Reset(Vec<Value>),
    Upsert(Value),
    Delete(Value),
    Stale,
}

const PAGE: usize = 500;
const MAX_ITEMS: usize = 20000;

pub fn strip(o: &mut Value) {
    if let Some(m) = o["metadata"].as_object_mut() {
        m.remove("managedFields");
    }
}

pub async fn list_all(c: &Client, path: &str) -> Result<(Vec<Value>, String), String> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut items: Vec<Value> = Vec::new();
    let mut cont = String::new();
    let mut rv = String::new();
    loop {
        let url = if cont.is_empty() {
            format!("{path}{sep}limit={PAGE}")
        } else {
            format!(
                "{path}{sep}limit={PAGE}&continue={}",
                crate::mirror::encode(&cont)
            )
        };
        let (code, list) = c.get(&url).await.map_err(|e| e.to_string())?;
        if code != 200 {
            return Err(format!("list {path}: HTTP {code}"));
        }
        if rv.is_empty() {
            rv = s(&list, "/metadata/resourceVersion").to_string();
        }
        for mut o in list["items"].as_array().cloned().unwrap_or_default() {
            strip(&mut o);
            items.push(o);
        }
        if items.len() > MAX_ITEMS {
            return Err(format!("list {path}: more than {MAX_ITEMS} objects"));
        }
        cont = s(&list, "/metadata/continue").to_string();
        if cont.is_empty() {
            return Ok((items, rv));
        }
    }
}

async fn once(c: &Client, path: &str, tx: &mpsc::Sender<Msg>) -> Result<(), String> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let (items, mut rv) = list_all(c, path).await?;
    tx.send(Msg::Reset(items))
        .await
        .map_err(|e| e.to_string())?;
    loop {
        let url = format!(
            "{path}{sep}watch=1&allowWatchBookmarks=true&timeoutSeconds=300&resourceVersion={rv}"
        );
        let mut w = c.watch(&url).await.map_err(|e| e.to_string())?;
        let opened = tokio::time::Instant::now();
        loop {
            let Some(ev) = w.next().await.map_err(|e| e.to_string())? else {
                if opened.elapsed() < Duration::from_secs(1) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                break;
            };
            let mut obj = ev["object"].clone();
            strip(&mut obj);
            let msg = match s(&ev, "/type") {
                "ADDED" | "MODIFIED" => Some(Msg::Upsert(obj.clone())),
                "DELETED" => Some(Msg::Delete(obj.clone())),
                "ERROR" => return Err(format!("watch error: {}", s(&obj, "/message"))),
                _ => None,
            };
            let new_rv = s(&obj, "/metadata/resourceVersion");
            if !new_rv.is_empty() {
                rv = new_rv.to_string();
            }
            if let Some(m) = msg {
                tx.send(m).await.map_err(|e| e.to_string())?;
            }
        }
    }
}

pub async fn run(c: Arc<Client>, path: String, tx: mpsc::Sender<Msg>) {
    let mut backoff = 1u64;
    loop {
        let started = tokio::time::Instant::now();
        if let Err(e) = once(&c, &path, &tx).await {
            if tx.send(Msg::Stale).await.is_err() {
                return;
            }
            eprintln!("krab-agent: watch {path}: {e}");
        }
        backoff = if started.elapsed() > Duration::from_secs(30) {
            1
        } else {
            (backoff * 2).min(10)
        };
        tokio::time::sleep(Duration::from_secs(backoff)).await;
    }
}
