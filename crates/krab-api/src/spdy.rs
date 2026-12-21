use bytes::{BufMut, Bytes, BytesMut};
use flate2::Decompress;
use flate2::FlushDecompress;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::timeout;

include!("spdy_dict.rs");

const TYPE_SYN_STREAM: u16 = 1;
const TYPE_SYN_REPLY: u16 = 2;
const TYPE_RST_STREAM: u16 = 3;
const TYPE_PING: u16 = 6;
const TYPE_GOAWAY: u16 = 7;
const TYPE_HEADERS: u16 = 8;
const FLAG_FIN: u32 = 0x0100_0000;
const FLAG_UNIDIRECTIONAL: u32 = 0x0200_0000;
const MAX_CTRL: usize = 64 << 10;
const MAX_HEADER_BLOCK: usize = 64 << 10;
pub const MAX_DATA: usize = 1 << 20;
const MAX_STREAMS: usize = 64;
const DATA_CHAN: usize = 32;
const ACCEPT_CHAN: usize = 16;
const OUT_CHAN: usize = 64;
const IDLE: Duration = Duration::from_secs(4 * 3600);
const FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_BUFFER_MAX: usize = 64 << 20;

/// Bytes currently buffered for not-yet-read stream data in one session.
/// Every buffered frame holds a [`BufferGuard`] that releases its share when
/// the frame is dropped or consumed, so the session total cannot exceed
/// [`SESSION_BUFFER_MAX`] no matter how many streams the peer opens.
#[derive(Clone)]
struct SessionBuffer(Arc<AtomicUsize>);

impl SessionBuffer {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    fn reserve(&self, len: usize) -> Option<BufferGuard> {
        let shared = self.0.clone();
        let prev = shared.fetch_add(len, Ordering::Relaxed);
        if prev.saturating_add(len) > SESSION_BUFFER_MAX {
            shared.fetch_sub(len, Ordering::Relaxed);
            return None;
        }
        Some(BufferGuard { shared, len })
    }

    fn empty(&self) -> BufferGuard {
        BufferGuard {
            shared: self.0.clone(),
            len: 0,
        }
    }
}

/// Credits [`SESSION_BUFFER_MAX`] back to the session when the buffered frame
/// it travels with is consumed or dropped.
pub struct BufferGuard {
    shared: Arc<AtomicUsize>,
    len: usize,
}

impl Drop for BufferGuard {
    fn drop(&mut self) {
        if self.len != 0 {
            self.shared.fetch_sub(self.len, Ordering::Relaxed);
        }
    }
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Adler-32 digest of the header dictionary, the id a client echoes in its
/// zlib preamble.
pub fn header_dict_id() -> u32 {
    adler32(SPDY_DICT)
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

/// One direction of the SPDY header stream, shared by the session and the
/// `spdy_headers` fuzz target.
pub struct HeaderDecoder {
    dec: Decompress,
    started: bool,
}

impl Default for HeaderDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn inflate(dec: &mut Decompress, input: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        if out.len() > limit {
            return Err(io::Error::other("spdy: header block too large"));
        }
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
    pub fn new() -> Self {
        Self {
            dec: Decompress::new(false),
            started: false,
        }
    }

    pub fn decode(&mut self, payload: &[u8]) -> io::Result<Vec<(String, String)>> {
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
            inflate(&mut self.dec, &priming, usize::MAX)?;
        }
        let block = inflate(&mut self.dec, p, MAX_HEADER_BLOCK)?;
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
    pub data: mpsc::Receiver<(Bytes, bool, BufferGuard)>,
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
    tx: mpsc::Sender<Frame>,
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

async fn write_task<S>(mut w: WriteHalf<S>, mut rx: mpsc::Receiver<Frame>)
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
    out: mpsc::Sender<Frame>,
    accept: mpsc::Sender<Incoming>,
    dead: mpsc::Sender<()>,
    buffer: SessionBuffer,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut dec = HeaderDecoder::new();
    let mut streams: HashMap<u32, mpsc::Sender<(Bytes, bool, BufferGuard)>> = HashMap::new();
    let mut next_id = 1u32;
    loop {
        let mut head = [0u8; 8];
        if !matches!(timeout(IDLE, r.read_exact(&mut head)).await, Ok(Ok(_))) {
            break;
        }
        let w0 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let w1 = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        let len = (w1 & 0x00ff_ffff) as usize;
        let ctrl = w0 & 0x8000_0000 != 0;
        if len > if ctrl { MAX_CTRL } else { MAX_DATA } {
            break;
        }
        let mut payload = vec![0u8; len];
        if !matches!(
            timeout(FRAME_TIMEOUT, r.read_exact(&mut payload)).await,
            Ok(Ok(_))
        ) {
            break;
        }
        let fin = w1 & FLAG_FIN != 0;
        let word = |i: usize| {
            u32::from_be_bytes([payload[i], payload[i + 1], payload[i + 2], payload[i + 3]])
        };
        if !ctrl {
            let id = w0 & 0x7fff_ffff;
            if let Some(tx) = streams.get(&id).cloned() {
                if !payload.is_empty() {
                    let Some(guard) = buffer.reserve(payload.len()) else {
                        if timeout(FRAME_TIMEOUT, out.send(Frame::Rst { id }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        streams.remove(&id);
                        continue;
                    };
                    let gone = !matches!(
                        timeout(FRAME_TIMEOUT, tx.send((Bytes::from(payload), fin, guard))).await,
                        Ok(Ok(()))
                    );
                    if gone || fin {
                        streams.remove(&id);
                    }
                } else if fin {
                    streams.remove(&id);
                }
            }
            continue;
        }
        match (w0 & 0x1fff) as u16 {
            TYPE_SYN_STREAM => {
                if len < 10 {
                    break;
                }
                let id = word(0) & 0x7fff_ffff;
                let Ok(headers) = dec.decode(&payload[10..]) else {
                    break;
                };
                let uni = w1 & FLAG_UNIDIRECTIONAL != 0;
                if id < next_id || streams.contains_key(&id) || accept.is_closed() {
                    break;
                }
                next_id = id + 2;
                if streams.len() >= MAX_STREAMS {
                    let _ = out.send(Frame::Rst { id }).await;
                    continue;
                }
                let (tx, rx) = mpsc::channel(DATA_CHAN);
                match accept.try_send(Incoming {
                    id,
                    headers,
                    data: rx,
                }) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        let _ = out.send(Frame::Rst { id }).await;
                        continue;
                    }
                    Err(TrySendError::Closed(_)) => break,
                }
                if fin {
                    let _ = tx.try_send((Bytes::new(), true, buffer.empty()));
                } else if !uni {
                    streams.insert(id, tx);
                }
            }
            TYPE_SYN_REPLY | TYPE_HEADERS => {
                if len < 4 || dec.decode(&payload[4..]).is_err() {
                    break;
                }
                if fin && let Some(tx) = streams.remove(&(word(0) & 0x7fff_ffff)) {
                    let _ = tx.try_send((Bytes::new(), true, buffer.empty()));
                }
            }
            TYPE_RST_STREAM => {
                if len != 8 {
                    break;
                }
                streams.remove(&(word(0) & 0x7fff_ffff));
            }
            TYPE_PING => {
                if len != 4 || out.send(Frame::Ping { id: word(0) }).await.is_err() {
                    break;
                }
            }
            TYPE_GOAWAY => break,
            _ => {}
        }
    }
    drop(streams);
    drop(accept);
    let _ = dead.try_send(());
}

impl Session {
    pub fn new<S>(stream: S) -> (Session, mpsc::Receiver<Incoming>, mpsc::Receiver<()>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (r, w) = tokio::io::split(stream);
        let (tx, rx) = mpsc::channel(OUT_CHAN);
        let (acc_tx, acc_rx) = mpsc::channel(ACCEPT_CHAN);
        let (dead_tx, dead_rx) = mpsc::channel(1);
        tokio::spawn(write_task(w, rx));
        tokio::spawn(read_task(
            r,
            tx.clone(),
            acc_tx,
            dead_tx,
            SessionBuffer::new(),
        ));
        (Session { tx }, acc_rx, dead_rx)
    }

    pub async fn reply(&self, id: u32, headers: Vec<(String, String)>) {
        let _ = self.tx.send(Frame::Reply { id, headers }).await;
    }

    pub async fn data(&self, id: u32, data: impl Into<Bytes>) {
        let mut rest: Bytes = data.into();
        loop {
            let chunk = rest.split_to(rest.len().min(MAX_DATA));
            if self
                .tx
                .send(Frame::Data {
                    id,
                    data: chunk,
                    fin: false,
                })
                .await
                .is_err()
                || rest.is_empty()
            {
                return;
            }
        }
    }

    pub async fn fin(&self, id: u32) {
        let _ = self
            .tx
            .send(Frame::Data {
                id,
                data: Bytes::new(),
                fin: true,
            })
            .await;
    }

    pub async fn rst(&self, id: u32) {
        let _ = self.tx.send(Frame::Rst { id }).await;
    }

    pub async fn close(&self) {
        let _ = self.tx.send(Frame::GoAway).await;
    }
}

pub struct DataReader {
    rx: mpsc::Receiver<(Bytes, bool, BufferGuard)>,
    buf: BytesMut,
    eof: bool,
}

impl DataReader {
    pub fn new(rx: mpsc::Receiver<(Bytes, bool, BufferGuard)>) -> Self {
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
            Some((b, fin, _guard)) => {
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

    #[test]
    fn rejects_header_zlib_bomb() {
        use flate2::{Compress, Compression, FlushCompress};
        let zeros = vec![0u8; 4 << 20];
        let mut c = Compress::new(Compression::best(), false);
        let mut out = Vec::with_capacity(MAX_CTRL);
        c.compress_vec(&zeros, &mut out, FlushCompress::Sync)
            .unwrap();
        assert_eq!(c.total_in() as usize, zeros.len());
        let mut wire = vec![0x78, 0x20];
        wire.extend_from_slice(&adler32(SPDY_DICT).to_be_bytes());
        wire.extend_from_slice(&out);
        assert!(wire.len() < MAX_CTRL);
        let mut dec = HeaderDecoder::new();
        assert!(dec.decode(&wire).is_err());
    }

    #[tokio::test]
    async fn oversized_frames_close_session() {
        for (w0, len) in [
            (0x8003_0001u32, 1u32 << 20),
            (1u32, (1 << 20) + 1),
            (0x8003_0006, 8),
        ] {
            let (a, b) = duplex(1024);
            let (_sess, _accept, mut dead) = Session::new(b);
            let (_r, mut w) = tokio::io::split(a);
            let mut f = Vec::new();
            f.extend(w0.to_be_bytes());
            f.extend(len.to_be_bytes());
            f.extend([0u8; 8]);
            w.write_all(&f).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), dead.recv())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn unaccepted_streams_are_reset() {
        let (a, b) = duplex(1 << 20);
        let (_sess, _accept, _dead) = Session::new(b);
        let (mut cr, mut cw) = tokio::io::split(a);
        let mut enc = HeaderEncoder { started: false };
        for i in 0..(ACCEPT_CHAN as u32 + 4) {
            let hdr = enc.encode(&encode_block(&[("streamtype", "data")]));
            let mut f = Vec::new();
            ctrl(&mut f, TYPE_SYN_STREAM, 0, 10 + hdr.len());
            f.extend((1 + 2 * i).to_be_bytes());
            f.extend(0u32.to_be_bytes());
            f.extend([0u8; 2]);
            f.extend(hdr);
            cw.write_all(&f).await.unwrap();
        }
        let w0 = tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_u32())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w0 & 0x1fff, TYPE_RST_STREAM as u32);
    }

    async fn syn_stream<CW>(cw: &mut CW, enc: &mut HeaderEncoder, id: u32)
    where
        CW: AsyncWriteExt + Unpin,
    {
        let hdr = enc.encode(&encode_block(&[("streamtype", "data")]));
        let mut f = Vec::new();
        ctrl(&mut f, TYPE_SYN_STREAM, 0, 10 + hdr.len());
        f.extend(id.to_be_bytes());
        f.extend(0u32.to_be_bytes());
        f.extend([0u8; 2]);
        f.extend(hdr);
        cw.write_all(&f).await.unwrap();
    }

    async fn data_frame<CW>(cw: &mut CW, id: u32, payload: &[u8])
    where
        CW: AsyncWriteExt + Unpin,
    {
        let mut f = Vec::with_capacity(8 + payload.len());
        f.extend(id.to_be_bytes());
        f.extend((payload.len() as u32).to_be_bytes());
        f.extend_from_slice(payload);
        cw.write_all(&f).await.unwrap();
    }

    async fn read_frame_id<CR>(cr: &mut CR, budget: Duration) -> u32
    where
        CR: AsyncReadExt + Unpin,
    {
        let w0 = timeout(budget, cr.read_u32()).await.unwrap().unwrap();
        assert_eq!(w0 & 0x8000_0000, 0x8000_0000);
        assert_eq!(w0 & 0x1fff, TYPE_RST_STREAM as u32);
        let w1 = cr.read_u32().await.unwrap();
        let mut p = vec![0u8; (w1 & 0x00ff_ffff) as usize];
        cr.read_exact(&mut p).await.unwrap();
        u32::from_be_bytes([p[0], p[1], p[2], p[3]])
    }

    #[tokio::test]
    async fn session_watermark_resets_overflowing_streams() {
        let (a, b) = duplex(1 << 20);
        let (_sess, _accept, mut dead) = Session::new(b);
        let (mut cr, mut cw) = tokio::io::split(a);
        let mut enc = HeaderEncoder { started: false };
        for id in [1, 3, 5] {
            syn_stream(&mut cw, &mut enc, id).await;
        }
        let block = vec![7u8; MAX_DATA];
        for id in [1, 3] {
            for _ in 0..DATA_CHAN {
                data_frame(&mut cw, id, &block).await;
            }
        }
        data_frame(&mut cw, 5, &block).await;
        assert_eq!(read_frame_id(&mut cr, Duration::from_secs(10)).await, 5);
        assert!(
            timeout(Duration::from_millis(300), dead.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn consumed_data_releases_session_buffer() {
        let (a, b) = duplex(1 << 20);
        let (_sess, mut accept, mut dead) = Session::new(b);
        let (mut cr, mut cw) = tokio::io::split(a);
        let mut enc = HeaderEncoder { started: false };
        for id in [1, 3, 5] {
            syn_stream(&mut cw, &mut enc, id).await;
        }
        let block = vec![9u8; MAX_DATA];
        for id in [1, 3] {
            for _ in 0..DATA_CHAN {
                data_frame(&mut cw, id, &block).await;
            }
        }
        let inc = accept.recv().await.expect("stream accepted");
        assert_eq!(inc.id, 1);
        let mut dr = DataReader::new(inc.data);
        for _ in 0..DATA_CHAN {
            dr.fill().await.unwrap();
            assert_eq!(dr.take(usize::MAX).len(), MAX_DATA);
        }
        let _held = accept.recv().await.expect("stream accepted");
        data_frame(&mut cw, 5, &block).await;
        let inc = accept.recv().await.expect("stream accepted");
        assert_eq!(inc.id, 5);
        let mut dr = DataReader::new(inc.data);
        dr.fill().await.unwrap();
        assert_eq!(&dr.take(usize::MAX)[..], &block[..]);
        assert!(
            timeout(Duration::from_millis(300), cr.read_u32())
                .await
                .is_err()
        );
        assert!(
            timeout(Duration::from_millis(100), dead.recv())
                .await
                .is_err()
        );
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

        sess.reply(1, vec![(":status".into(), "200".into())]).await;
        sess.data(1, "world").await;
        sess.fin(1).await;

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
