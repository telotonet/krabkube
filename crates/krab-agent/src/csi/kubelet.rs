use super::{NodeVolumes, claims::claim};
use crate::{CsiDriver, client::Client};
use krab_controllers::kubelet::{ClaimFuture, ClaimMounter, spec::VolSrc};
use krab_controllers::util::{ns, s, uid};
use krab_runtime::policy::dns_label;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) struct Claims {
    client: Arc<Client>,
    driver: String,
    volumes: NodeVolumes,
}

impl Claims {
    pub(crate) fn new(
        client: Arc<Client>,
        root: PathBuf,
        driver: CsiDriver,
    ) -> Result<Self, String> {
        if !valid_name(&driver.name) || !driver.socket.is_absolute() {
            return Err("CSI requires a valid driver name and an absolute Unix socket path".into());
        }
        let volumes = NodeVolumes::new(root, driver.name.clone(), driver.socket)
            .map_err(|e| format!("initialize CSI volumes: {e}"))?;
        Ok(Self {
            client,
            driver: driver.name,
            volumes,
        })
    }

    async fn get(&self, path: &str, kind: &str) -> Result<Value, String> {
        let (status, obj) = self
            .client
            .get(path)
            .await
            .map_err(|e| format!("{kind}: {e}"))?;
        if status != 200 {
            return Err(format!("{kind}: Kubernetes API returned HTTP {status}"));
        }
        Ok(obj)
    }
}

impl ClaimMounter for Claims {
    fn mount<'a>(&'a self, pod: &'a Value, source: &'a Value) -> ClaimFuture<'a, VolSrc> {
        Box::pin(async move {
            let namespace = ns(pod);
            let name = s(source, "/claimName");
            if !dns_label(namespace) || !valid_name(name) {
                return Err("CSI claim requires a valid namespace and claimName".into());
            }
            let pvc = self
                .get(
                    &format!("/api/v1/namespaces/{namespace}/persistentvolumeclaims/{name}"),
                    "persistentvolumeclaim",
                )
                .await?;
            let volume = s(&pvc, "/spec/volumeName");
            if !valid_name(volume) || s(&pvc, "/status/phase") != "Bound" {
                return Err(format!("persistentvolumeclaim {name:?} is not bound"));
            }
            let pv = self
                .get(
                    &format!("/api/v1/persistentvolumes/{volume}"),
                    "persistentvolume",
                )
                .await?;
            let driver = self
                .get(
                    &format!("/apis/storage.k8s.io/v1/csidrivers/{}", self.driver),
                    "csidriver",
                )
                .await?;
            let claim = claim(pod, source, &pvc, &pv, &driver, &self.driver)?;
            let path = self
                .volumes
                .publish(claim.volume_id, uid(pod), claim.fs_type, claim.readonly)
                .await
                .map_err(|e| e.to_string())?;
            Ok(if claim.readonly {
                VolSrc::ReadOnly(path)
            } else {
                VolSrc::Bind(path)
            })
        })
    }

    fn retain<'a>(&'a self, live: &'a HashSet<String>) -> ClaimFuture<'a, ()> {
        Box::pin(async move {
            self.volumes
                .retain(|pod| live.contains(pod))
                .await
                .map_err(|e| e.to_string())
        })
    }
}

fn valid_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(dns_label)
}
