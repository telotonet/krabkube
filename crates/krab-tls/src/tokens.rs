use std::fmt;
use std::fs;
use std::path::Path;

use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};

use crate::{Error, Identity, b64};

struct Entry {
    digest: Vec<u8>,
    identity: Identity,
}

pub struct StaticTokens {
    entries: Vec<Entry>,
}

impl fmt::Debug for StaticTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticTokens")
            .field("len", &self.entries.len())
            .finish()
    }
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn split_csv(line: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    if quoted {
        return None;
    }
    fields.push(cur);
    Some(fields)
}

impl StaticTokens {
    pub fn load(path: &Path) -> Result<Self, Error> {
        Self::parse(&fs::read_to_string(path)?)
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut entries = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = |what: &str| Error::Invalid(format!("token file line {}: {what}", i + 1));
            let f = split_csv(line).ok_or_else(|| bad("unbalanced quote"))?;
            if f.len() < 3 || f.len() > 4 {
                return Err(bad("expected token,user,uid[,groups]"));
            }
            let (token, user) = (f[0].trim(), f[1].trim());
            if token.is_empty() || user.is_empty() {
                return Err(bad("empty token or user"));
            }
            let groups = f
                .get(3)
                .map(|g| {
                    g.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            entries.push(Entry {
                digest: digest(&SHA256, token.as_bytes()).as_ref().to_vec(),
                identity: Identity {
                    user: user.to_string(),
                    groups,
                },
            });
        }
        Ok(StaticTokens { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn authenticate(&self, token: &str) -> Option<Identity> {
        let d = digest(&SHA256, token.as_bytes());
        let mut found = None;
        for e in &self.entries {
            if ct_eq(&e.digest, d.as_ref()) && found.is_none() {
                found = Some(&e.identity);
            }
        }
        found.cloned()
    }
}

pub fn generate() -> Result<String, Error> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| Error::Token("random source failed"))?;
    Ok(b64::encode_url(&buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "# comment\n\ntok-alpha,alice,uid1,\"dev,ops\"\ntok-beta,bob,uid2\ntok-gamma,carol,uid3,\"\"\n";

    #[test]
    fn ct_eq_requires_equal_length() {
        let long = [7u8; 256 + 4];
        assert!(!ct_eq(&long, &long[..4]));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
    }

    #[test]
    fn parses_kube_format() {
        let t = StaticTokens::parse(FILE).unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(
            t.authenticate("tok-alpha"),
            Some(Identity {
                user: "alice".into(),
                groups: vec!["dev".into(), "ops".into()]
            })
        );
        assert_eq!(
            t.authenticate("tok-beta").unwrap().groups,
            Vec::<String>::new()
        );
        assert_eq!(t.authenticate("tok-gamma").unwrap().user, "carol");
    }

    #[test]
    fn rejects_unknown_and_near_misses() {
        let t = StaticTokens::parse(FILE).unwrap();
        for bad in ["", "tok-alph", "tok-alphaa", "TOK-ALPHA", "tok-beta "] {
            assert!(t.authenticate(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn rejects_malformed() {
        assert!(StaticTokens::parse("onlytoken\n").is_err());
        assert!(StaticTokens::parse("t,u,id,\"a,b\n").is_err());
        assert!(StaticTokens::parse(",u,id\n").is_err());
    }

    #[test]
    fn loads_file_and_hides_values() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tokens.csv");
        fs::write(&p, FILE).unwrap();
        let t = StaticTokens::load(&p).unwrap();
        let dbg = format!("{t:?}");
        assert!(!dbg.contains("tok-") && !dbg.contains("alice"));
        let err = StaticTokens::parse("secret-token-value\n")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secret-token-value"));
    }

    #[test]
    fn generated_tokens_are_unique_and_authenticate() {
        let a = generate().unwrap();
        let b = generate().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        let t = StaticTokens::parse(&format!("{a},svc,u1,\"g\"\n")).unwrap();
        assert!(t.authenticate(&a).is_some());
        assert!(t.authenticate(&b).is_none());
    }
}
