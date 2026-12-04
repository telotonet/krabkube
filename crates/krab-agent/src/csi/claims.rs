use krab_controllers::util::{ns, s, uid};
use serde_json::Value;

pub(super) struct Claim<'a> {
    pub volume_id: &'a str,
    pub fs_type: Option<&'a str>,
    pub readonly: bool,
}

pub(super) fn claim<'a>(
    pod: &Value,
    source: &Value,
    pvc: &Value,
    pv: &'a Value,
    driver: &Value,
    configured_driver: &str,
) -> Result<Claim<'a>, String> {
    let claim_name = s(source, "/claimName");
    let volume_name = s(pvc, "/spec/volumeName");
    if claim_name.is_empty()
        || volume_name.is_empty()
        || uid(pvc).is_empty()
        || s(pvc, "/metadata/name") != claim_name
        || ns(pvc) != ns(pod)
        || s(pvc, "/status/phase") != "Bound"
        || !pvc["metadata"]["deletionTimestamp"].is_null()
    {
        return Err(format!("persistentvolumeclaim {claim_name:?} is not bound"));
    }
    if s(pv, "/metadata/name") != volume_name
        || s(pv, "/status/phase") != "Bound"
        || s(pv, "/spec/claimRef/name") != claim_name
        || s(pv, "/spec/claimRef/namespace") != ns(pod)
        || s(pv, "/spec/claimRef/uid") != uid(pvc)
        || !pv["metadata"]["deletionTimestamp"].is_null()
    {
        return Err(format!(
            "persistentvolume {volume_name:?} does not match the bound claim"
        ));
    }
    for (kind, obj) in [("PVC", pvc), ("PV", pv)] {
        let spec = &obj["spec"];
        if !matches!(spec["volumeMode"].as_str(), None | Some("Filesystem")) {
            return Err(format!("{kind} volumeMode must be Filesystem"));
        }
        let rwo = spec["accessModes"]
            .as_array()
            .is_some_and(|modes| modes.len() == 1 && modes[0] == "ReadWriteOnce");
        if !rwo {
            return Err(format!("{kind} must use ReadWriteOnce"));
        }
    }

    let csi = &pv["spec"]["csi"];
    if s(csi, "/driver") != configured_driver {
        return Err(format!(
            "persistentvolume {volume_name:?} does not use CSI driver {configured_driver:?}"
        ));
    }
    let volume_id = s(csi, "/volumeHandle");
    super::check_limited(volume_id, super::CSI_STRING_LIMIT, "volumeHandle")
        .map_err(|e| e.to_string())?;
    if csi.as_object().is_some_and(|fields| {
        fields
            .iter()
            .any(|(name, value)| name.ends_with("SecretRef") && !value.is_null())
    }) {
        return Err("CSI secret references are unsupported".into());
    }
    let attributes = &csi["volumeAttributes"];
    if !attributes.is_null() && !attributes.as_object().is_some_and(|map| map.is_empty()) {
        return Err("CSI volumeAttributes are unsupported".into());
    }
    let mount_options = &pv["spec"]["mountOptions"];
    if !mount_options.is_null() && !mount_options.as_array().is_some_and(|v| v.is_empty()) {
        return Err("CSI mountOptions are unsupported".into());
    }
    if s(driver, "/metadata/name") != configured_driver
        || !driver["metadata"]["deletionTimestamp"].is_null()
        || driver["spec"]["attachRequired"].as_bool() != Some(false)
    {
        return Err("CSI driver must explicitly disable attachment".into());
    }
    let driver_spec = &driver["spec"];
    let lifecycle = &driver_spec["volumeLifecycleModes"];
    if !lifecycle.is_null()
        && !lifecycle
            .as_array()
            .is_some_and(|modes| modes.iter().any(|mode| mode == "Persistent"))
    {
        return Err("CSI driver does not support persistent volumes".into());
    }
    for option in ["podInfoOnMount", "requiresRepublish", "seLinuxMount"] {
        if driver_spec[option].as_bool() == Some(true) {
            return Err(format!("CSI driver option {option} is unsupported"));
        }
    }
    let tokens = &driver_spec["tokenRequests"];
    if !tokens.is_null() && !tokens.as_array().is_some_and(|v| v.is_empty()) {
        return Err("CSI driver tokenRequests are unsupported".into());
    }
    if !pod["spec"]["securityContext"]["fsGroup"].is_null()
        && driver_spec["fsGroupPolicy"] != "None"
    {
        return Err("CSI fsGroup is unsupported unless the driver has fsGroupPolicy None".into());
    }

    Ok(Claim {
        volume_id,
        fs_type: csi["fsType"].as_str().filter(|s| !s.is_empty()),
        readonly: source["readOnly"].as_bool() == Some(true)
            || csi["readOnly"].as_bool() == Some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DRIVER: &str = "hostpath.csi.k8s.io";

    fn bound() -> (Value, Value, Value, Value, Value) {
        let pod = json!({"metadata":{"namespace":"default","uid":"pod"}});
        let source = json!({"claimName":"data"});
        let pvc = json!({
            "metadata":{"namespace":"default","name":"data","uid":"pvc"},
            "spec":{"volumeName":"pv","accessModes":["ReadWriteOnce"]},
            "status":{"phase":"Bound"}
        });
        let pv = json!({
            "metadata":{"name":"pv"},
            "spec":{"accessModes":["ReadWriteOnce"],
                "claimRef":{"name":"data","namespace":"default","uid":"pvc"},
                "csi":{"driver":DRIVER,"volumeHandle":"volume","fsType":"ext4"}},
            "status":{"phase":"Bound"}
        });
        let driver = json!({"metadata":{"name":DRIVER},"spec":{"attachRequired":false}});
        (pod, source, pvc, pv, driver)
    }

    #[test]
    fn resolves_bound_filesystem_claim_with_effective_readonly() {
        let (pod, mut source, pvc, mut pv, driver) = bound();
        let resolved = claim(&pod, &source, &pvc, &pv, &driver, DRIVER).unwrap();
        assert_eq!(resolved.volume_id, "volume");
        assert_eq!(resolved.fs_type, Some("ext4"));
        assert!(!resolved.readonly);
        source["readOnly"] = true.into();
        assert!(
            claim(&pod, &source, &pvc, &pv, &driver, DRIVER)
                .unwrap()
                .readonly
        );
        source["readOnly"] = false.into();
        pv["spec"]["csi"]["readOnly"] = true.into();
        assert!(
            claim(&pod, &source, &pvc, &pv, &driver, DRIVER)
                .unwrap()
                .readonly
        );
    }

    #[test]
    fn rejects_rebound_or_unsupported_volume() {
        let (pod, source, pvc, pv, driver) = bound();
        for (field, value) in [
            ("/spec/claimRef/uid", json!("old-claim")),
            ("/spec/claimRef/namespace", json!("other")),
            ("/spec/csi/driver", json!("other.example")),
            ("/spec/csi/volumeHandle", json!("")),
        ] {
            let mut changed = pv.clone();
            *changed.pointer_mut(field).unwrap() = value;
            assert!(claim(&pod, &source, &pvc, &changed, &driver, DRIVER).is_err());
        }
        let mut block = pv.clone();
        block["spec"]["volumeMode"] = json!("Block");
        assert!(claim(&pod, &source, &pvc, &block, &driver, DRIVER).is_err());
        let mut secrets = pv.clone();
        secrets["spec"]["csi"]["nodePublishSecretRef"] = json!({"name":"credential"});
        assert!(claim(&pod, &source, &pvc, &secrets, &driver, DRIVER).is_err());
        let mut attach = driver;
        attach["spec"]["attachRequired"] = Value::Null;
        assert!(claim(&pod, &source, &pvc, &pv, &attach, DRIVER).is_err());
    }
}
