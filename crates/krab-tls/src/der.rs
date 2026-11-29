fn read(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *buf.first()?;
    let first = *buf.get(1)?;
    let (len, hdr) = if first < 0x80 {
        (usize::from(first), 2)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for b in buf.get(2..2 + n)? {
            len = (len << 8) | usize::from(*b);
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len)?;
    Some((tag, buf.get(hdr..end)?, buf.get(end..)?))
}

pub(crate) fn subject_cn_o(cert: &[u8]) -> Option<(String, Vec<String>)> {
    let (_, cert_body, _) = read(cert)?;
    let (_, tbs, _) = read(cert_body)?;
    let mut rest = tbs;
    let (tag, _, after) = read(rest)?;
    if tag == 0xA0 {
        rest = after;
    }
    for _ in 0..4 {
        rest = read(rest)?.2;
    }
    let (_, subject, _) = read(rest)?;
    let mut cn = None;
    let mut orgs = Vec::new();
    let mut rdns = subject;
    while !rdns.is_empty() {
        let (_, set, next) = read(rdns)?;
        rdns = next;
        let mut attrs = set;
        while !attrs.is_empty() {
            let (_, atv, next) = read(attrs)?;
            attrs = next;
            let (_, oid, val) = read(atv)?;
            let (vtag, value, _) = read(val)?;
            if !matches!(vtag, 0x0c | 0x13 | 0x14 | 0x16) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(value) else {
                continue;
            };
            match oid {
                [0x55, 0x04, 0x03] if cn.is_none() => cn = Some(text.to_string()),
                [0x55, 0x04, 0x0a] => orgs.push(text.to_string()),
                _ => {}
            }
        }
    }
    Some((cn?, orgs))
}
