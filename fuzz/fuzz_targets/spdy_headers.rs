#![no_main]

use libfuzzer_sys::fuzz_target;

fn stored(payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u16;
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(0x00);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fuzz_target!(|data: &[u8]| {
    let mut wire = Vec::new();
    for chunk in data.chunks(u16::MAX as usize) {
        wire.extend_from_slice(&stored(chunk));
    }
    wire.extend_from_slice(&stored(&[]));

    let mut dec = krab_api::fuzz_hooks::HeaderDecoder::new();
    let mut preamble = vec![0x78, 0x20];
    preamble.extend_from_slice(&krab_api::fuzz_hooks::header_dict_id().to_be_bytes());
    let _ = dec.decode(&preamble);

    let a = data.len() % (wire.len() + 1);
    let b = a + data.len().wrapping_mul(3) % (wire.len() + 1 - a);
    for chunk in [&wire[..a], &wire[a..b], &wire[b..]] {
        if let Ok(pairs) = dec.decode(chunk) {
            assert!(pairs.len() <= 1000, "header count cap");
            let total: usize = pairs.iter().map(|(n, v)| n.len() + v.len()).sum();
            assert!(total <= 128 << 10, "decoded bytes beyond the inflate limit");
        }
    }
    let _ = dec.decode(data);
});
