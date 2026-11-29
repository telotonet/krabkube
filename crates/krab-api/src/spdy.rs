use bytes::{BufMut, Bytes, BytesMut};
use flate2::Decompress;
use flate2::FlushDecompress;
use std::collections::HashMap;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

include!("spdy_dict.rs");

const TYPE_SYN_STREAM: u16 = 1;
const TYPE_SYN_REPLY: u16 = 2;
const TYPE_RST_STREAM: u16 = 3;
const TYPE_PING: u16 = 6;
const TYPE_GOAWAY: u16 = 7;
const TYPE_HEADERS: u16 = 8;
const FLAG_FIN: u32 = 0x0100_0000;
const FLAG_UNIDIRECTIONAL: u32 = 0x0200_0000;

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn encode_block(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(pairs.len() as u32).to_be_bytes());
    for (name, value) in pairs {
        out.extend_from_slice(&(name.len() as u32).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(value.len() as u32).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    out
}

fn read_u32(b: &[u8], i: &mut usize) -> io::Result<usize> {
    if b.len() < *i + 4 {
        return Err(io::Error::other("spdy: short header block"));
    }
    let v = u32::from_be_bytes([b[*i], b[*i + 1], b[*i + 2], b[*i + 3]]) as usize;
    *i += 4;
    Ok(v)
}

fn decode_block(b: &[u8]) -> io::Result<Vec<(String, String)>> {
    let mut i = 0usize;
    let n = read_u32(b, &mut i)?;
    if n > 1000 {
        return Err(io::Error::other("spdy: too many headers"));
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let ln = read_u32(b, &mut i)?;
        if b.len() < i + ln {
            return Err(io::Error::other("spdy: truncated header name"));
        }
        let name = String::from_utf8_lossy(&b[i..i + ln]).to_lowercase();
        i += ln;
        let lv = read_u32(b, &mut i)?;
        if b.len() < i + lv {
            return Err(io::Error::other("spdy: truncated header value"));
        }
        out.push((name, String::from_utf8_lossy(&b[i..i + lv]).into_owned()));
        i += lv;
    }
    Ok(out)
}

fn stored_block(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 5);
    out.put_u8(0x00);
    out.put_u16_le(data.len() as u16);
    out.put_u16_le(!(data.len() as u16));
    out.extend_from_slice(data);
    out
}

struct HeaderEncoder {
    started: bool,
}

impl HeaderEncoder {
    fn encode(&mut self, block: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.started {
            out.extend_from_slice(&[0x78, 0x20]);
            out.extend_from_slice(&adler32(SPDY_DICT).to_be_bytes());
            self.started = true;
        }
        for chunk in block.chunks(0xffff) {
            out.extend_from_slice(&stored_block(chunk));
        }
        out.extend_from_slice(&stored_block(&[]));
        out
    }
}

struct HeaderDecoder {
    dec: Decompress,
    started: bool,
}

fn inflate(dec: &mut Decompress, input: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let mut buf = [0u8; 16 * 1024];
        let (in0, out0) = (dec.total_in(), dec.total_out());
        let status = dec.decompress(&input[pos..], &mut buf, FlushDecompress::None)?;
        let used = (dec.total_in() - in0) as usize;
        let written = (dec.total_out() - out0) as usize;
        out.extend_from_slice(&buf[..written]);
        pos += used;
        if status == flate2::Status::StreamEnd
            || (used == 0 && written == 0)
            || (pos >= input.len() && written < buf.len())
        {
            break;
        }
    }
    Ok(out)
}

impl HeaderDecoder {
    fn new() -> Self {
        Self {
            dec: Decompress::new(false),
            started: false,
        }
    }

    fn decode(&mut self, payload: &[u8]) -> io::Result<Vec<(String, String)>> {
        let mut p = payload;
        if !self.started {
            if p.len() < 6 || p[0] & 0x0f != 8 || (p[1] >> 5) & 1 != 1 {
                return Err(io::Error::other(
                    "spdy: expected zlib stream with dictionary",
                ));
            }
            let id = u32::from_be_bytes([p[2], p[3], p[4], p[5]]);
            if id != adler32(SPDY_DICT) {
                return Err(io::Error::other("spdy: wrong header dictionary"));
            }
            p = &p[6..];
            self.started = true;
            let mut priming = Vec::new();
            for chunk in SPDY_DICT.chunks(0xffff) {
                priming.extend_from_slice(&stored_block(chunk));
            }
            inflate(&mut self.dec, &priming)?;
        }
        let block = inflate(&mut self.dec, p)?;
        decode_block(&block)
    }
}

enum Frame {
    Reply {
        id: u32,
        headers: Vec<(String, String)>,
    },
    Data {
        id: u32,
        data: Bytes,
        fin: bool,
    },
    Rst {
        id: u32,
    },
    Ping {
        id: u32,
    },
    GoAway,
}

pub struct Incoming {
    pub id: u32,
    pub headers: Vec<(String, String)>,
    pub data: mpsc::UnboundedReceiver<(Bytes, bool)>,
}

impl Incoming {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub struct Session {
    tx: mpsc::UnboundedSender<Frame>,
}

fn ctrl(buf: &mut Vec<u8>, typ: u16, flags: u32, len: usize) {
    buf.extend((0x8003_0000u32 | typ as u32).to_be_bytes());
    buf.extend((flags | len as u32).to_be_bytes());
}

fn serialize(frame: Frame, enc: &mut HeaderEncoder) -> Vec<u8> {
    let mut buf = Vec::new();
    match frame {
        Frame::Reply { id, headers } => {
            let refs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect();
            let block = enc.encode(&encode_block(&refs));
            ctrl(&mut buf, TYPE_SYN_REPLY, 0, 4 + block.len());
            buf.extend(id.to_be_bytes());
            buf.extend(block);
        }
        Frame::Data { id, data, fin } => {
            buf.extend(id.to_be_bytes());
            let flags = if fin { FLAG_FIN } else { 0 };
            buf.extend((flags | data.len() as u32).to_be_bytes());
            buf.extend(data);
        }
        Frame::Rst { id } => {
            ctrl(&mut buf, TYPE_RST_STREAM, 0, 8);
            buf.extend(id.to_be_bytes());
            buf.extend(5u32.to_be_bytes());
        }
        Frame::Ping { id } => {
            ctrl(&mut buf, TYPE_PING, 0, 4);
            buf.extend(id.to_be_bytes());
        }
        Frame::GoAway => {
            ctrl(&mut buf, TYPE_GOAWAY, 0, 8);
            buf.extend(0u32.to_be_bytes());
            buf.extend(0u32.to_be_bytes());
        }
    }
    buf
}

async fn write_task<S>(mut w: WriteHalf<S>, mut rx: mpsc::UnboundedReceiver<Frame>)
where
    S: AsyncWrite + Unpin + Send + 'static,
{
    let mut enc = HeaderEncoder { started: false };
    while let Some(frame) = rx.recv().await {
        let goaway = matches!(frame, Frame::GoAway);
        let bytes = serialize(frame, &mut enc);
        if w.write_all(&bytes).await.is_err() || w.flush().await.is_err() {
            return;
        }
        if goaway {
            return;
        }
    }
}

async fn read_task<S>(
    mut r: ReadHalf<S>,
    out: mpsc::UnboundedSender<Frame>,
    accept: mpsc::UnboundedSender<Incoming>,
    dead: mpsc::Sender<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut dec = HeaderDecoder::new();
    let mut streams: HashMap<u32, mpsc::UnboundedSender<(Bytes, bool)>> = HashMap::new();
    let mut next_id = 1u32;
    while let Ok(w0) = r.read_u32().await {
        if w0 & 0x8000_0000 == 0 {
            let id = w0 & 0x7fff_ffff;
            let Ok(w1) = r.read_u32().await else {
                break;
            };
            let len = (w1 & 0x00ff_ffff) as usize;
            let mut payload = vec![0u8; len];
            if r.read_exact(&mut payload).await.is_err() {
                break;
            }
            let fin = w1 & FLAG_FIN != 0;
            if let Some(tx) = streams.get(&id).cloned()
                && (!payload.is_empty() && tx.send((Bytes::from(payload), fin)).is_err() || fin)
            {
                streams.remove(&id);
            }
            continue;
        }
        let typ = (w0 & 0x1fff) as u16;
        let Ok(w1) = r.read_u32().await else {
            break;
        };
        let len = (w1 & 0x00ff_ffff) as usize;
        match typ {
            TYPE_SYN_STREAM => {
                if len < 10 {
                    break;
                }
                let mut fixed = [0u8; 10];
                if r.read_exact(&mut fixed).await.is_err() {
                    break;
                }
                let id = u32::from_be_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]) & 0x7fff_ffff;
                let mut payload = vec![0u8; len - 10];
                if r.read_exact(&mut payload).await.is_err() {
                    break;
                }
                let headers = match dec.decode(&payload) {
                    Ok(h) => h,
                    Err(_) => break,
                };
                let fin = w1 & FLAG_FIN != 0;
                let uni = w1 & FLAG_UNIDIRECTIONAL != 0;
                if id < next_id || streams.contains_key(&id) || accept.is_closed() {
                    break;
                }
                next_id = id + 2;
                let (tx, rx) = mpsc::unbounded_channel();
                if !uni {
                    streams.insert(id, tx.clone());
                }
                if accept
                    .send(Incoming {
                        id,
                        headers,
                        data: rx,
                    })
                    .is_err()
                {
                    break;
                }
                if fin {
                    let _ = tx.send((Bytes::new(), true));
                    streams.remove(&id);
                }
            }
            TYPE_SYN_REPLY | TYPE_HEADERS => {
                if len < 4 {
                    break;
                }
                let Ok(id) = r.read_u32().await else {
                    break;
                };
                let mut payload = vec![0u8; len - 4];
                if r.read_exact(&mut payload).await.is_err() {
                    break;
                }
                let _ = dec.decode(&payload);
                if w1 & FLAG_FIN != 0
                    && let Some(tx) = streams.remove(&(id & 0x7fff_ffff))
                {
                    let _ = tx.send((Bytes::new(), true));
                }
            }
            TYPE_RST_STREAM => {
                if len < 8 {
                    break;
                }
                let Ok(id) = r.read_u32().await else {
                    break;
                };
                let _ = r.read_u32().await;
                streams.remove(&(id & 0x7fff_ffff));
            }
            TYPE_PING => {
                let Ok(id) = r.read_u32().await else {
                    break;
                };
                let _ = out.send(Frame::Ping { id });
            }
            TYPE_GOAWAY => break,
            _ => {
                let mut payload = vec![0u8; len];
                if r.read_exact(&mut payload).await.is_err() {
                    break;
                }
            }
        }
    }
    drop(streams);
    drop(accept);
    let _ = dead.try_send(());
}

impl Session {
    pub fn new<S>(
        stream: S,
    ) -> (
        Session,
        mpsc::UnboundedReceiver<Incoming>,
        mpsc::Receiver<()>,
    )
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (r, w) = tokio::io::split(stream);
        let (tx, rx) = mpsc::unbounded_channel();
        let (acc_tx, acc_rx) = mpsc::unbounded_channel();
        let (dead_tx, dead_rx) = mpsc::channel(1);
        tokio::spawn(write_task(w, rx));
        tokio::spawn(read_task(r, tx.clone(), acc_tx, dead_tx));
        (Session { tx }, acc_rx, dead_rx)
    }

    pub fn reply(&self, id: u32, headers: Vec<(String, String)>) {
        let _ = self.tx.send(Frame::Reply { id, headers });
    }

    pub fn data(&self, id: u32, data: impl Into<Bytes>) {
        let _ = self.tx.send(Frame::Data {
            id,
            data: data.into(),
            fin: false,
        });
    }

    pub fn fin(&self, id: u32) {
        let _ = self.tx.send(Frame::Data {
            id,
            data: Bytes::new(),
            fin: true,
        });
    }

    pub fn rst(&self, id: u32) {
        let _ = self.tx.send(Frame::Rst { id });
    }

    pub fn close(&self) {
        let _ = self.tx.send(Frame::GoAway);
    }
}

pub struct DataReader {
    rx: mpsc::UnboundedReceiver<(Bytes, bool)>,
    buf: BytesMut,
    eof: bool,
}

impl DataReader {
    pub fn new(rx: mpsc::UnboundedReceiver<(Bytes, bool)>) -> Self {
        Self {
            rx,
            buf: BytesMut::new(),
            eof: false,
        }
    }

    pub fn is_eof(&self) -> bool {
        self.eof && self.buf.is_empty()
    }

    pub async fn fill(&mut self) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        match self.rx.recv().await {
            Some((b, fin)) => {
                self.buf.put_slice(&b);
                if fin {
                    self.eof = true;
                    self.rx.close();
                }
                Ok(())
            }
            None => {
                self.eof = true;
                Ok(())
            }
        }
    }

    pub fn has_data(&self) -> bool {
        !self.buf.is_empty()
    }

    pub fn take(&mut self, max: usize) -> Bytes {
        if self.buf.len() <= max {
            self.buf.split().freeze()
        } else {
            self.buf.split_to(max).freeze()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[test]
    fn header_codec_roundtrip() {
        let mut enc = HeaderEncoder { started: false };
        let mut dec = HeaderDecoder::new();
        for pairs in [
            vec![("streamtype", "stdout"), ("port", "80")],
            vec![(":status", "200")],
            vec![("x", "y".repeat(70_000).as_str())],
            vec![],
        ] {
            let raw_block = encode_block(&pairs);
            let wire = enc.encode(&raw_block);
            let got = dec.decode(&wire).unwrap();
            let want: Vec<(String, String)> = pairs
                .iter()
                .map(|(n, v)| (n.to_lowercase().to_string(), v.to_string()))
                .collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn dict_digest_matches_go() {
        assert_eq!(adler32(SPDY_DICT), 0xe3c6_a7c2);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn rejects_foreign_zlib() {
        let mut dec = HeaderDecoder::new();
        assert!(dec.decode(&[0x78, 0x9c, 0x00, 0x00, 0x00, 0x00]).is_err());
    }

    #[tokio::test]
    async fn frame_roundtrip_over_duplex() {
        let (a, b) = duplex(64 * 1024);
        let (sess, mut accept, _dead) = Session::new(b);
        let (mut cr, mut cw) = tokio::io::split(a);

        let mut enc = HeaderEncoder { started: false };
        let mut dec = HeaderDecoder::new();

        let hdr = enc.encode(&encode_block(&[("streamtype", "stdout")]));
        let mut f = Vec::new();
        ctrl(&mut f, TYPE_SYN_STREAM, 0, 10 + hdr.len());
        f.extend(1u32.to_be_bytes());
        f.extend(0u32.to_be_bytes());
        f.extend([0u8; 2]);
        f.extend(hdr);
        cw.write_all(&f).await.unwrap();
        let mut d = Vec::new();
        d.extend(1u32.to_be_bytes());
        d.extend(5u32.to_be_bytes());
        d.extend(b"hello");
        cw.write_all(&d).await.unwrap();

        let inc = accept.recv().await.expect("stream accepted");
        assert_eq!(inc.id, 1);
        assert_eq!(inc.header("streamtype"), Some("stdout"));
        let mut dr = DataReader::new(inc.data);
        dr.fill().await.unwrap();
        assert_eq!(&dr.take(100)[..], b"hello");

        sess.reply(1, vec![(":status".into(), "200".into())]);
        sess.data(1, "world");
        sess.fin(1);

        let w0 = cr.read_u32().await.unwrap();
        assert_eq!(w0 & 0x8000_0000, 0x8000_0000);
        assert_eq!(w0 & 0x1fff, TYPE_SYN_REPLY as u32);
        let w1 = cr.read_u32().await.unwrap();
        let len = (w1 & 0x00ff_ffff) as usize;
        let mut payload = vec![0u8; len];
        cr.read_exact(&mut payload).await.unwrap();
        let id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        assert_eq!(id, 1);
        let hs = dec.decode(&payload[4..]).unwrap();
        assert_eq!(hs[0].0, ":status");

        let sid = cr.read_u32().await.unwrap();
        assert_eq!(sid, 1);
        let dw = cr.read_u32().await.unwrap();
        assert_eq!(dw & FLAG_FIN, 0);
        let mut p = vec![0u8; (dw & 0x00ff_ffff) as usize];
        cr.read_exact(&mut p).await.unwrap();
        assert_eq!(&p[..], b"world");

        let sid = cr.read_u32().await.unwrap();
        let fw = cr.read_u32().await.unwrap();
        assert_eq!(sid, 1);
        assert_ne!(fw & FLAG_FIN, 0);
    }
}
