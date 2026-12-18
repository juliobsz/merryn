//! Reads one HTTP/1.x response: head, then a body delimited by
//! `Content-Length`, chunked transfer coding or connection close.

use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::net::SendError;

/// Largest response head accepted.
const MAX_HEAD: usize = 256 * 1024;
const MAX_HEADERS: usize = 256;

pub(super) struct ReadResponse {
    /// Head bytes as received, through the blank line.
    pub(super) head: Vec<u8>,
    pub(super) version: String,
    pub(super) status: u16,
    pub(super) reason: String,
    pub(super) headers: Vec<(String, Vec<u8>)>,
    /// Body after transfer decoding (at most the limit).
    pub(super) body: Vec<u8>,
    /// Whether the response can carry a body at all.
    pub(super) has_body: bool,
    /// The body exceeded the limit and was cut.
    pub(super) truncated: bool,
}

/// Buffered reader over the response stream.
struct Reader<'a, R> {
    stream: &'a mut R,
    buf: Vec<u8>,
    eof: bool,
}

impl<R: AsyncRead + Unpin> Reader<'_, R> {
    async fn fill(&mut self) -> Result<usize, SendError> {
        let mut chunk = [0u8; 16 * 1024];
        let n = self
            .stream
            .read(&mut chunk)
            .await
            .map_err(|err| SendError::Io(err.to_string()))?;
        if n == 0 {
            self.eof = true;
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n)
    }

    /// Takes bytes through the next CRLF (or bare LF).
    async fn line(&mut self) -> Result<Vec<u8>, SendError> {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                return Ok(self.buf.drain(..=i).collect());
            }
            if self.buf.len() > MAX_HEAD {
                return Err(SendError::Protocol("line too long".to_string()));
            }
            if self.fill().await? == 0 {
                return Err(SendError::Protocol(
                    "connection closed in the middle of a line".to_string(),
                ));
            }
        }
    }

    /// Takes exactly `n` bytes (fewer only at EOF).
    async fn take(&mut self, n: usize) -> Result<Vec<u8>, SendError> {
        while self.buf.len() < n && !self.eof {
            self.fill().await?;
        }
        let n = n.min(self.buf.len());
        Ok(self.buf.drain(..n).collect())
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
}

pub(super) async fn read_response<R: AsyncRead + Unpin>(
    stream: &mut R,
    head_only: bool,
    max_body: usize,
) -> Result<ReadResponse, SendError> {
    let mut reader = Reader {
        stream,
        buf: Vec::new(),
        eof: false,
    };
    loop {
        let head_end = loop {
            if let Some(end) = find_head_end(&reader.buf) {
                break end;
            }
            if reader.buf.len() > MAX_HEAD {
                return Err(SendError::Protocol("response head too large".to_string()));
            }
            if reader.fill().await? == 0 {
                return Err(if reader.buf.is_empty() {
                    SendError::Io("connection closed before a response".to_string())
                } else {
                    SendError::Protocol("connection closed inside the response head".to_string())
                });
            }
        };
        let head: Vec<u8> = reader.buf.drain(..head_end).collect();
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut parsed = httparse::Response::new(&mut headers);
        parsed
            .parse(&head)
            .map_err(|err| SendError::Protocol(format!("malformed response head: {err}")))?;
        let status = parsed.code.unwrap_or(0);
        // Skip interim responses (100 Continue, 103 Early Hints).
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        let version = format!("HTTP/1.{}", parsed.version.unwrap_or(1));
        let reason = parsed.reason.unwrap_or("").to_string();
        let headers: Vec<(String, Vec<u8>)> = parsed
            .headers
            .iter()
            .map(|h| (h.name.to_string(), h.value.to_vec()))
            .collect();
        let value = |name: &str| {
            headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| String::from_utf8_lossy(v).trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
        };
        let has_body = !(head_only || status == 101 || status == 204 || status == 304);
        let mut body = Vec::new();
        let mut truncated = false;
        if has_body {
            let chunked = value("transfer-encoding")
                .iter()
                .any(|v| v.split(',').any(|t| t.trim() == "chunked"));
            let length = value("content-length")
                .first()
                .and_then(|v| v.parse::<usize>().ok());
            if chunked {
                loop {
                    let line = reader.line().await?;
                    let text = String::from_utf8_lossy(&line);
                    let size_text = text.trim().split(';').next().unwrap_or("").trim();
                    let size = usize::from_str_radix(size_text, 16).map_err(|_| {
                        SendError::Protocol(format!("bad chunk size {size_text:?}"))
                    })?;
                    if size == 0 {
                        // Trailers until the blank line.
                        loop {
                            let trailer = reader.line().await?;
                            if trailer == b"\r\n" || trailer == b"\n" {
                                break;
                            }
                        }
                        break;
                    }
                    let data = reader.take(size).await?;
                    if data.len() < size {
                        return Err(SendError::Protocol(
                            "connection closed inside a chunk".to_string(),
                        ));
                    }
                    let room = max_body.saturating_sub(body.len());
                    body.extend_from_slice(&data[..data.len().min(room)]);
                    if data.len() > room {
                        truncated = true;
                        break;
                    }
                    let _ = reader.line().await?;
                }
            } else if let Some(length) = length {
                let want = length.min(max_body);
                body = reader.take(want).await?;
                if body.len() < want {
                    return Err(SendError::Protocol(format!(
                        "connection closed after {} of {length} body bytes",
                        body.len()
                    )));
                }
                truncated = length > max_body;
            } else {
                // Close-delimited.
                loop {
                    let room = max_body.saturating_sub(body.len());
                    let take = reader.buf.len().min(room);
                    body.extend(reader.buf.drain(..take));
                    if !reader.buf.is_empty() {
                        truncated = true;
                        break;
                    }
                    if reader.eof || reader.fill().await? == 0 {
                        break;
                    }
                }
            }
        }
        return Ok(ReadResponse {
            head,
            version,
            status,
            reason,
            headers,
            body,
            has_body,
            truncated,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(bytes: &[u8], head_only: bool, max: usize) -> Result<ReadResponse, SendError> {
        let mut cursor = std::io::Cursor::new(bytes.to_vec());
        read_response(&mut cursor, head_only, max).await
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(fut)
    }

    #[test]
    fn content_length_chunked_close_delimited_and_interim() {
        block_on(async {
            let r = read(
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcEXTRA",
                false,
                100,
            )
            .await
            .unwrap();
            assert_eq!((r.status, r.body.as_slice()), (200, &b"abc"[..]));
            let r = read(
                b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n3;x=1\r\nabc\r\n2\r\nde\r\n0\r\nT: 1\r\n\r\n",
                false,
                100,
            )
            .await
            .unwrap();
            assert_eq!(r.status, 201);
            assert_eq!(r.reason, "Created");
            assert_eq!(r.body, b"abcde");
            assert!(r.head.starts_with(b"HTTP/1.1 201"));
            let r = read(b"HTTP/1.0 200 OK\r\n\r\nuntil close", false, 5)
                .await
                .unwrap();
            assert_eq!(r.body, b"until");
            assert!(r.truncated);
            let r = read(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n", true, 100)
                .await
                .unwrap();
            assert!(!r.has_body && r.body.is_empty());
            assert!(
                read(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nab",
                    false,
                    100
                )
                .await
                .is_err()
            );
            assert!(read(b"", false, 100).await.is_err());
        });
    }
}
