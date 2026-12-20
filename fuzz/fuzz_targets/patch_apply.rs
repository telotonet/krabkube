#![no_main]

use libfuzzer_sys::fuzz_target;
use serde_json::Value;

const KINDS: [&str; 4] = ["", "Pod", "Deployment", "Service"];

fuzz_target!(|data: &[u8]| {
    let mut docs = serde_json::Deserializer::from_slice(data).into_iter::<Value>();
    let (Some(Ok(target)), Some(Ok(patch))) = (docs.next(), docs.next()) else {
        return;
    };
    let kind = KINDS[data.len() % KINDS.len()];

    let mut merged = target.clone();
    krab_api::patch::json_merge_patch(&mut merged, &patch);

    let mut doc = target.clone();
    if krab_api::patch::json_patch(&mut doc, &patch).is_err() {
        assert_eq!(
            doc, target,
            "json_patch must leave the document unchanged on error"
        );
    }

    let mut strategic = target.clone();
    let _ = krab_api::patch::strategic_merge_patch(kind, &mut strategic, &patch);

    let _ = krab_api::patch::apply_patch(kind, "fuzz", Some(&target), &patch);
    let _ = krab_api::patch::apply_patch_force(kind, "fuzz", Some(&target), &patch);
});
