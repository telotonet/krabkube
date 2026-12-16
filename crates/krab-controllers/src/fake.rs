use krab_runtime::{
    CONTAINER_SPEC_HASH_LABEL, ContainerInfo, ContainerResourceUpdate, ContainerSpec, LogOpts,
    Runtime, STARTUP_RESOURCES_LABEL,
};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct State {
    pub containers: BTreeMap<String, ContainerInfo>,
    pub specs: HashMap<String, ContainerSpec>,
    pub images: Vec<String>,
    pub pulls: Vec<String>,
    pub calls: Vec<String>,
    pub exec_code: HashMap<String, i64>,
    pub create_fail: Option<(io::ErrorKind, String)>,
    pub stop_timeouts: Vec<(String, u64)>,
    pub stop_gate: Option<Arc<tokio::sync::Semaphore>>,
    pub list_gate: Option<Arc<tokio::sync::Semaphore>>,
    pub networks: Vec<String>,
    pub aliases: HashMap<String, Vec<String>>,
    pub pod6: Option<String>,
    pub startup_resources_verified: bool,
    pub resize_fails: u64,
    pub next: u64,
}

#[derive(Default)]
pub struct Fake {
    pub st: Mutex<State>,
}

impl Fake {
    pub fn with_images(images: &[&str]) -> Self {
        let f = Fake::default();
        f.st.lock().unwrap().images = images.iter().map(|s| s.to_string()).collect();
        f
    }

    pub fn by_name(&self, name: &str) -> Option<ContainerInfo> {
        self.st
            .lock()
            .unwrap()
            .containers
            .values()
            .find(|c| c.name == name)
            .cloned()
    }

    pub fn running(&self) -> Vec<ContainerInfo> {
        self.st
            .lock()
            .unwrap()
            .containers
            .values()
            .filter(|c| c.state == "running")
            .cloned()
            .collect()
    }

    pub fn set_state(&self, name: &str, state: &str, code: i64) {
        let mut st = self.st.lock().unwrap();
        if let Some(c) = st.containers.values_mut().find(|c| c.name == name) {
            c.state = state.into();
            c.exit_code = code;
            c.finished_at = "2026-11-30T00:00:01Z".into();
        }
    }

    pub fn set_exec(&self, name: &str, code: i64) {
        self.st.lock().unwrap().exec_code.insert(name.into(), code);
    }

    pub fn set_create_fail(&self, kind: io::ErrorKind, msg: &str) {
        self.st.lock().unwrap().create_fail = Some((kind, msg.into()));
    }

    pub fn set_list_gate(&self, gate: Option<Arc<tokio::sync::Semaphore>>) {
        self.st.lock().unwrap().list_gate = gate;
    }

    pub fn set_ip6(&self, name: &str, ip6: &str) {
        let mut st = self.st.lock().unwrap();
        let container = st.containers.values_mut().find(|c| c.name == name).unwrap();
        container.ip6 = ip6.into();
    }

    pub fn set_ip(&self, name: &str, ip: &str) {
        let mut st = self.st.lock().unwrap();
        let container = st.containers.values_mut().find(|c| c.name == name).unwrap();
        container.ip = ip.into();
    }

    pub fn count(&self, call: &str) -> usize {
        self.st
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.starts_with(call))
            .count()
    }
}

fn nf() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "no such container")
}

fn norm(mut a: Vec<String>) -> Vec<String> {
    a.sort();
    a.dedup();
    a
}

impl Runtime for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
        let gate = self.st.lock().unwrap().list_gate.clone();
        if let Some(permits) = gate {
            let _ = permits.acquire().await;
        }
        Ok(self
            .st
            .lock()
            .unwrap()
            .containers
            .values()
            .cloned()
            .collect())
    }

    async fn inspect(&self, info: &mut ContainerInfo) -> io::Result<()> {
        let st = self.st.lock().unwrap();
        let c = st
            .containers
            .get(&info.id)
            .or_else(|| st.containers.values().find(|c| c.name == info.id))
            .ok_or_else(nf)?;
        *info = c.clone();
        Ok(())
    }

    fn startup_resources_verified(&self, _: &ContainerInfo) -> bool {
        self.st.lock().unwrap().startup_resources_verified
    }

    fn update_container_resources(
        &self,
        info: &mut ContainerInfo,
        update: ContainerResourceUpdate,
    ) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        if !st.startup_resources_verified {
            st.resize_fails += 1;
            return Err(io::Error::other(format!(
                "cgroup readback failed on attempt {}",
                st.resize_fails
            )));
        }
        let container = st.containers.get_mut(&info.id).ok_or_else(nf)?;
        container
            .labels
            .insert(STARTUP_RESOURCES_LABEL.into(), update.resources);
        container
            .labels
            .insert(CONTAINER_SPEC_HASH_LABEL.into(), update.spec_hash);
        info.labels = container.labels.clone();
        st.calls.push(format!(
            "update_container_resources {} quota {:?} memory {:?}",
            update.shares, update.cpu_quota, update.memory_limit
        ));
        Ok(())
    }

    fn realign_cpu_shares(&self, info: &mut ContainerInfo, shares: u64) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.calls.push(format!("realign_cpu_shares {shares}"));
        st.containers.get_mut(&info.id).ok_or_else(nf)?;
        st.startup_resources_verified = true;
        Ok(())
    }

    async fn logs(
        &self,
        _info: &ContainerInfo,
        _opts: &LogOpts,
    ) -> io::Result<mpsc::Receiver<bytes::Bytes>> {
        Err(nf())
    }

    async fn pull_image(
        &self,
        image: &str,
        _credentials: Option<krab_runtime::native::registry::Credentials>,
    ) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.pulls.push(image.into());
        if image.contains("missing") {
            return Err(io::Error::other("manifest unknown"));
        }
        st.images.push(image.into());
        Ok(())
    }

    async fn create_container(&self, spec: &ContainerSpec) -> io::Result<String> {
        let mut st = self.st.lock().unwrap();
        if !st.images.contains(&spec.image) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "No such image"));
        }
        if let Some((kind, msg)) = &st.create_fail {
            return Err(io::Error::new(*kind, msg.clone()));
        }
        if st.containers.values().any(|c| c.name == spec.name) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "conflict"));
        }
        st.next += 1;
        let id = format!("c{:04}", st.next);
        st.calls.push(format!("create {}", spec.name));
        let info = ContainerInfo {
            id: id.clone(),
            name: spec.name.clone(),
            image: spec.image.clone(),
            image_id: "sha256:abc".into(),
            state: "created".into(),
            labels: spec.labels.clone(),
            aliases: Some(norm(spec.aliases.clone())),
            ..Default::default()
        };
        st.containers.insert(id.clone(), info);
        st.specs.insert(id.clone(), spec.clone());
        Ok(id)
    }

    async fn start(&self, id: &str) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.calls.push(format!("start {id}"));
        let ip = format!("127.0.0.{}", 1);
        let pod6 = st.pod6.clone();
        let c = st.containers.get_mut(id).ok_or_else(nf)?;
        c.state = "running".into();
        c.ip = ip;
        c.ip6 = pod6.unwrap_or_default();
        c.started_at = "2026-11-30T00:00:00Z".into();
        Ok(())
    }

    async fn stop(&self, id: &str, t: u64) -> io::Result<()> {
        {
            let mut st = self.st.lock().unwrap();
            st.calls.push(format!("stop {id}"));
            st.stop_timeouts.push((id.to_string(), t));
        }
        let gate = self.st.lock().unwrap().stop_gate.clone();
        if let Some(permits) = gate {
            let _ = permits.acquire().await;
        }
        let mut st = self.st.lock().unwrap();
        let c = st.containers.get_mut(id).ok_or_else(nf)?;
        c.state = "exited".into();
        c.exit_code = 137;
        Ok(())
    }

    async fn remove(&self, id: &str, _force: bool) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.calls.push(format!("remove {id}"));
        st.containers.remove(id).map(|_| ()).ok_or_else(nf)
    }

    async fn ensure_network(&self, name: &str) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        if !st.networks.iter().any(|n| n == name) {
            st.networks.push(name.into());
        }
        Ok(())
    }

    async fn remove_network(&self, name: &str) -> io::Result<()> {
        self.st.lock().unwrap().networks.retain(|n| n != name);
        Ok(())
    }

    async fn connect_network(&self, c: &str, _n: &str, aliases: &[String]) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.calls.push(format!("connect {c}"));
        st.aliases.insert(c.into(), aliases.to_vec());
        if let Some(info) = st.containers.get_mut(c) {
            info.aliases = Some(norm(aliases.to_vec()));
        }
        Ok(())
    }

    async fn disconnect_network(&self, c: &str, _n: &str) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.calls.push(format!("disconnect {c}"));
        st.aliases.remove(c);
        if let Some(info) = st.containers.get_mut(c) {
            info.aliases = None;
        }
        Ok(())
    }

    async fn remove_volume(&self, _name: &str) -> io::Result<()> {
        Ok(())
    }

    async fn exec_run(&self, id: &str, cmd: &[String]) -> io::Result<(i64, Vec<u8>)> {
        let code = {
            let st = self.st.lock().unwrap();
            let name = st
                .containers
                .get(id)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            st.exec_code.get(&name).copied().unwrap_or(0)
        };
        if cmd.first().map(String::as_str) == Some("sleep")
            && let Some(secs) = cmd.get(1).and_then(|x| x.parse::<u64>().ok())
        {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
        }
        Ok((code, cmd.join(" ").into_bytes()))
    }
}
