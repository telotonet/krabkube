#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|buf: &[u8]| {
    if let Ok(query) = krab_dns::parse_query(buf) {
        assert!(query.name.len() <= 253);
        assert!(query.name.is_ascii());
        assert!(query
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '*' | '.')));
        assert!(!query.name.ends_with('.'));
        assert!(!query.name.contains(".."));
        if !query.name.is_empty() {
            assert!(query
                .name
                .split('.')
                .all(|label| !label.is_empty() && label.len() <= 63));
        }
    }
});
