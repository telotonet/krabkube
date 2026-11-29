const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode(data: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..4 {
            if i < chars {
                out.push(table[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else if pad {
                out.push('=');
            }
        }
    }
    out
}

pub fn encode_std(data: &[u8]) -> String {
    encode(data, STD, true)
}

pub fn encode_url(data: &[u8]) -> String {
    encode(data, URL, false)
}

pub fn decode_url(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = URL.iter().position(|&t| t == c)? as u32;
            n |= v << (18 - 6 * i);
        }
        let bytes_out = chunk.len() - 1;
        let full = n.to_be_bytes();
        out.extend_from_slice(&full[1..1 + bytes_out]);
        if chunk.len() < 4 && (n & ((1 << (24 - 8 * bytes_out)) - 1)) != 0 {
            return None;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn std_vectors() {
        assert_eq!(encode_std(b""), "");
        assert_eq!(encode_std(b"f"), "Zg==");
        assert_eq!(encode_std(b"fo"), "Zm8=");
        assert_eq!(encode_std(b"foo"), "Zm9v");
        assert_eq!(encode_std(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn url_roundtrip() {
        for len in 0..40usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 250) as u8).collect();
            let enc = encode_url(&data);
            assert!(!enc.contains(['+', '/', '=']));
            assert_eq!(decode_url(&enc).unwrap(), data);
        }
    }

    #[test]
    fn url_rejects_garbage() {
        assert!(decode_url("a").is_none());
        assert!(decode_url("ab=c").is_none());
        assert!(decode_url("a+b/").is_none());
        assert!(decode_url("Zh").is_none());
    }
}
