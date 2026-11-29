use bytes::Bytes;
use krab_store::{MemStore, SyncMode};
use std::io::Write;

fn main() {
    let mut a = std::env::args().skip(1);
    let path = a.next().expect("path");
    let mode = match a.next().as_deref() {
        Some("eventual") => SyncMode::Eventual,
        _ => SyncMode::Immediate,
    };
    let s = MemStore::open_with(&path, 1 << 20, 16, mode).unwrap();
    let mut n = s.rev() - 1;
    let out = std::io::stdout();
    loop {
        let rev = s.put(&format!("k{n}"), |r| {
            Bytes::from(format!("{r}:{}", "x".repeat(200)))
        });
        writeln!(out.lock(), "{rev}").unwrap();
        n += 1;
    }
}
