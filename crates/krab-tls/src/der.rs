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

pub fn subject_cn_o(cert: &[u8]) -> Option<(String, Vec<String>)> {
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

fn tbs_after_version(cert: &[u8]) -> Option<&[u8]> {
    let (_, cert_body, _) = read(cert)?;
    let (_, tbs, _) = read(cert_body)?;
    let (tag, _, after) = read(tbs)?;
    Some(if tag == 0xA0 { after } else { tbs })
}

fn full(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    let (_, body, rest) = read(buf)?;
    let used = buf.len() - rest.len();
    let _ = body;
    Some((&buf[..used], rest))
}

pub fn spki(cert: &[u8]) -> Option<Vec<u8>> {
    let mut rest = tbs_after_version(cert)?;
    for _ in 0..5 {
        rest = read(rest)?.2;
    }
    full(rest).map(|(spki, _)| spki.to_vec())
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_time(tag: u8, v: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(v).ok()?;
    let (year, rest) = match tag {
        0x17 => {
            let yy: i64 = s.get(0..2)?.parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, s.get(2..)?)
        }
        0x18 => (s.get(0..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let n = |i: usize| -> Option<i64> { rest.get(i..i + 2)?.parse().ok() };
    let days = days_from_civil(year, n(0)?, n(2)?);
    Some(days * 86400 + n(4)? * 3600 + n(6)? * 60 + n(8)?)
}

pub fn validity(cert: &[u8]) -> Option<(i64, i64)> {
    let mut rest = tbs_after_version(cert)?;
    for _ in 0..3 {
        rest = read(rest)?.2;
    }
    let (_, val, _) = read(rest)?;
    let (t1, nb, after) = read(val)?;
    let (t2, na, _) = read(after)?;
    Some((parse_time(t1, nb)?, parse_time(t2, na)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_validity_and_spki_of_a_real_certificate() {
        let d = tempfile::tempdir().unwrap();
        let p = crate::pki::ensure(d.path(), "n1", &[]).unwrap();
        let der = crate::tls::certs(&p.ca_cert_pem).unwrap();
        let (nb, na) = validity(der[0].as_ref()).unwrap();
        assert!(na - nb > 3000 * 86400 && nb <= crate::now_unix());
        let spki = spki(der[0].as_ref()).unwrap();
        assert_eq!(spki[0], 0x30);
        assert!(spki.len() > 60 && spki.len() < 200);
    }

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        assert_eq!(parse_time(0x17, b"261130120000Z"), Some(1796040000));
        assert_eq!(parse_time(0x18, b"20261130120000Z"), Some(1796040000));
    }
}
