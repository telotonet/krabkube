use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_PARTIAL: usize = 16 * 1024;

pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

pub fn format_ts(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (y, mo, da) = civil(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{mo:02}-{da:02}T{:02}:{:02}:{:02}.{:09}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_nanos()
    )
}

pub fn now_ts() -> String {
    format_ts(SystemTime::now())
}

pub struct LogWriter {
    path: PathBuf,
    file: File,
    size: u64,
    max: u64,
    pending: [Vec<u8>; 2],
}

impl LogWriter {
    pub fn open(path: &Path, max: u64) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            size,
            max: max.max(4096),
            pending: [Vec::new(), Vec::new()],
        })
    }

    fn emit(&mut self, stream: usize, tag: char, line: &[u8]) -> io::Result<()> {
        let name = if stream == 0 { "stdout" } else { "stderr" };
        let mut rec = format!("{} {name} {tag} ", now_ts()).into_bytes();
        rec.extend_from_slice(line);
        rec.push(b'\n');
        if self.size > 0 && self.size + rec.len() as u64 > self.max {
            self.rotate()?;
        }
        self.file.write_all(&rec)?;
        self.size += rec.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        let old = rotated(&self.path);
        fs::rename(&self.path, &old)?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.size = 0;
        Ok(())
    }

    pub fn write(&mut self, stream: usize, data: &[u8]) -> io::Result<()> {
        let s = stream.min(1);
        let mut buf = std::mem::take(&mut self.pending[s]);
        buf.extend_from_slice(data);
        let mut start = 0;
        while let Some(i) = buf[start..].iter().position(|b| *b == b'\n') {
            let end = start + i;
            let line = if end > start && buf[end - 1] == b'\r' {
                &buf[start..end - 1]
            } else {
                &buf[start..end]
            };
            self.emit(s, 'F', line)?;
            start = end + 1;
        }
        let mut rest = buf.split_off(start);
        while rest.len() >= MAX_PARTIAL {
            let tail = rest.split_off(MAX_PARTIAL);
            self.emit(s, 'P', &rest)?;
            rest = tail;
        }
        self.pending[s] = rest;
        Ok(())
    }

    pub fn flush_partial(&mut self) -> io::Result<()> {
        for s in 0..2 {
            let rest = std::mem::take(&mut self.pending[s]);
            if !rest.is_empty() {
                self.emit(s, 'P', &rest)?;
            }
        }
        Ok(())
    }
}

pub fn rotated(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".1");
    PathBuf::from(s)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Record<'a> {
    pub ts: &'a str,
    pub partial: bool,
    pub msg: &'a [u8],
}

pub fn parse(line: &[u8]) -> Option<Record<'_>> {
    let mut it = line.splitn(4, |b| *b == b' ');
    let ts = std::str::from_utf8(it.next()?).ok()?;
    let _stream = it.next()?;
    let tag = it.next()?;
    let msg = it.next().unwrap_or_default();
    Some(Record {
        ts,
        partial: tag == b"P",
        msg,
    })
}

pub struct Render {
    pub timestamps: bool,
    pub since: Option<String>,
    at_line_start: bool,
}

impl Render {
    pub fn new(timestamps: bool, since: Option<String>) -> Self {
        Self {
            timestamps,
            since,
            at_line_start: true,
        }
    }

    pub fn accept(&self, r: &Record) -> bool {
        self.since.as_deref().is_none_or(|s| r.ts >= s)
    }

    pub fn render(&mut self, r: &Record, out: &mut Vec<u8>) {
        if self.timestamps && self.at_line_start {
            out.extend_from_slice(r.ts.as_bytes());
            out.push(b' ');
        }
        out.extend_from_slice(r.msg);
        if r.partial {
            self.at_line_start = false;
        } else {
            out.push(b'\n');
            self.at_line_start = true;
        }
    }
}

pub fn since_ts(secs: u64) -> String {
    format_ts(
        SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(secs))
            .unwrap_or(UNIX_EPOCH),
    )
}

pub fn tail_lines(data: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &data[data.len()..];
    }
    let mut seen = 0;
    let mut pos = data.strip_suffix(b"\n").unwrap_or(data).len();
    let last = pos;
    loop {
        let start = data[..pos]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        let partial = matches!(parse(&data[start..pos]), Some(Record { partial: true, .. }));
        if !partial || pos == last {
            seen += 1;
            if seen == n + 1 {
                return &data[pos + 1..];
            }
        }
        if start == 0 {
            return data;
        }
        pos = start - 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("krab-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn timestamps_format() {
        assert_eq!(format_ts(UNIX_EPOCH), "1970-01-01T00:00:00.000000000Z");
        let t = UNIX_EPOCH + std::time::Duration::new(1_764_504_000, 5);
        assert_eq!(format_ts(t), "2025-11-30T12:00:00.000000005Z");
        assert_eq!(civil(-1), (1969, 12, 31));
    }

    #[test]
    fn writes_cri_lines_and_partials() {
        let d = tmp("w");
        let p = d.join("c.log");
        let mut w = LogWriter::open(&p, 1 << 20).unwrap();
        w.write(0, b"hello\nwor").unwrap();
        w.write(1, b"err\r\n").unwrap();
        w.write(0, b"ld\n").unwrap();
        w.write(0, b"tail").unwrap();
        w.flush_partial().unwrap();
        let data = fs::read(&p).unwrap();
        let lines: Vec<Record> = data
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| parse(l).unwrap())
            .collect();
        let msgs: Vec<(&[u8], bool)> = lines.iter().map(|r| (r.msg, r.partial)).collect();
        assert_eq!(
            msgs,
            vec![
                (&b"hello"[..], false),
                (&b"err"[..], false),
                (&b"world"[..], false),
                (&b"tail"[..], true)
            ]
        );
        let mut r = Render::new(true, None);
        let mut out = Vec::new();
        for l in &lines {
            r.render(l, &mut out);
        }
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert!(text.lines().all(|l| l.ends_with('Z') || l.contains("Z ")));
        let mut r = Render::new(false, None);
        let mut out = Vec::new();
        for l in &lines {
            r.render(l, &mut out);
        }
        assert_eq!(out, b"hello\nerr\nworld\ntail");
        let tl = tail_lines(&data, 2);
        assert_eq!(
            tl.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count(),
            2
        );
        assert!(
            parse(tl.split(|b| *b == b'\n').next().unwrap())
                .unwrap()
                .msg
                == b"world"
        );
        assert_eq!(tail_lines(&data, 100), &data[..]);
        assert!(tail_lines(&data, 0).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rotates_by_size() {
        let d = tmp("rot");
        let p = d.join("c.log");
        let mut w = LogWriter::open(&p, 4096).unwrap();
        let line = vec![b'x'; 100];
        for _ in 0..100 {
            let mut l = line.clone();
            l.push(b'\n');
            w.write(0, &l).unwrap();
        }
        let cur = fs::metadata(&p).unwrap().len();
        let old = fs::metadata(rotated(&p)).unwrap().len();
        assert!(cur <= 4096 && old <= 4096, "{cur} {old}");
        assert!(old > 3000);
        assert!(!d.join("c.log.2").exists());
        let mut w = LogWriter::open(&p, 4096).unwrap();
        w.write(0, &vec![b'y'; MAX_PARTIAL + 10]).unwrap();
        w.flush_partial().unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn since_filter() {
        let r = Render::new(false, Some("2026-01-01T00:00:00.000000000Z".into()));
        let old = parse(b"2025-12-31T23:59:59.000000000Z stdout F a").unwrap();
        let new = parse(b"2026-01-01T00:00:01.000000000Z stdout F b").unwrap();
        assert!(!r.accept(&old));
        assert!(r.accept(&new));
    }
}
