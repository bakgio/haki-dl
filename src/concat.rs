//! Seekable FFmpeg input spanning a fixed set of files.
use crate::{Error, Result};
use std::io::{self, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

pub(crate) struct Input {
    pub url: String,
    task: JoinHandle<()>,
}
impl Drop for Input {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Files {
    route: String,
    sources: Vec<(PathBuf, u64, u64)>,
    len: u64,
}

impl Input {
    pub async fn serve(paths: &[PathBuf]) -> Result<Self> {
        let mut sources = Vec::with_capacity(paths.len());
        let mut len = 0u64;
        for path in paths {
            let meta = tokio::fs::metadata(path).await?;
            if !meta.is_file() {
                return Err(Error::mux("expected a regular media file"));
            }
            let end = len
                .checked_add(meta.len())
                .ok_or_else(|| Error::mux("concatenated input too large"))?;
            sources.push((path.clone(), len, end));
            len = end;
        }
        if len == 0 {
            return Err(Error::mux("empty concatenation input"));
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| Error::mux("could not initialize local media input"))?;
        let nonce = u128::from_le_bytes(random);
        let route = format!("/{nonce:032x}/input");
        let url = format!("http://{}{route}", listener.local_addr()?);
        let files = Arc::new(Files {
            route,
            sources,
            len,
        });
        let task = tokio::spawn(async move {
            let mut active = JoinSet::new();
            loop {
                tokio::select! {
                    _=active.join_next(), if !active.is_empty()=>{},
                    next=listener.accept(), if active.len()<8=>{
                        let Ok((socket,_))=next else {break};
                        let parts=files.clone();
                        active.spawn(async move{let _=parts.send(socket).await;});
                    }
                }
            }
        });
        Ok(Self { url, task })
    }
}

fn range(header: &str, len: u64) -> Option<(u64, u64)> {
    let (a, b) = header.strip_prefix("bytes=")?.split_once('-')?;
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n > 0).then(|| (len.saturating_sub(n), len));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        len
    } else {
        b.parse::<u64>().ok()?.saturating_add(1).min(len)
    };
    (start < end).then_some((start, end))
}

impl Files {
    async fn send(&self, mut socket: TcpStream) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        let mut n = 0;
        while n < buf.len() && !buf[..n].windows(4).any(|s| s == b"\r\n\r\n") {
            let bytes = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                socket.read(&mut buf[n..]),
            )
            .await??;
            if bytes == 0 {
                return Ok(());
            }
            n += bytes;
        }
        let Ok(headers) = std::str::from_utf8(&buf[..n]) else {
            return Ok(());
        };
        let mut lines = headers.lines();
        let mut first = lines.next().unwrap_or_default().split_whitespace();
        let method = first.next();
        if !matches!(method, Some("GET" | "HEAD")) || first.next() != Some(self.route.as_str()) {
            return socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
        }
        let header = lines
            .filter_map(|s| s.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("range"));
        let (start, end, status) = if let Some((_, value)) = header {
            let Some((a, b)) = range(value.trim(), self.len) else {
                return socket.write_all(format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",self.len).as_bytes()).await;
            };
            (
                a,
                b,
                format!(
                    "206 Partial Content\r\nContent-Range: bytes {a}-{}/{}",
                    b - 1,
                    self.len
                ),
            )
        } else {
            (0, self.len, "200 OK".into())
        };
        socket.write_all(format!("HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",end-start).as_bytes()).await?;
        if method == Some("HEAD") {
            return Ok(());
        }
        let from = self.sources.partition_point(|(_, _, b)| *b <= start);
        for (path, a, b) in &self.sources[from..] {
            if *a >= end {
                break;
            }
            let mut file = tokio::fs::File::open(path).await?;
            let offset = start.saturating_sub(*a);
            if offset > 0 {
                file.seek(SeekFrom::Start(offset)).await?;
            }
            let size = end.min(*b) - start.max(*a);
            let copied = tokio::io::copy(&mut file.take(size), &mut socket).await?;
            if copied != size {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        socket.shutdown().await
    }
}
