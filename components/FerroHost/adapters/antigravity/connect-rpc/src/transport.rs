//! HTTP framing for the native Antigravity language-server loopback endpoint.

use std::io::{self, BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const AGY_RPC_DEADLINE_FACTOR: u32 = 4;

/// Time and size budgets for a loopback request.
pub struct Limits {
    /// Timeout for a connection and a single read or write.
    pub timeout: Duration,
    /// Overall deadline used while reading the response.
    pub overall_timeout: Duration,
    /// Maximum number of response body bytes to return.
    pub max_body_bytes: usize,
}

impl Limits {
    /// Use a response deadline four times the single-operation timeout.
    pub fn new(timeout: Duration, max_body_bytes: usize) -> Self {
        Self {
            timeout,
            overall_timeout: timeout.saturating_mul(AGY_RPC_DEADLINE_FACTOR),
            max_body_bytes,
        }
    }
}

/// Longest accepted response status, header or chunk-size line.
const MAX_AGY_HEADER_LINE_BYTES: u64 = 8 * 1024;
/// Longest accepted response header section, status line included.
const MAX_AGY_HEADER_SECTION_BYTES: usize = 64 * 1024;

/// A [`TcpStream`] reader that fails with `TimedOut` once `deadline` has passed and never
/// waits on one read for longer than the time left. `timeout` caps a single read.
struct DeadlineReader {
    inner: TcpStream,
    deadline: Instant,
    timeout: Duration,
    expired: std::cell::Cell<bool>,
}

impl Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            self.expired.set(true);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "antigravity response deadline exceeded",
            ));
        }
        self.inner.set_read_timeout(Some(self.timeout.min(left)))?;
        let result = self.inner.read(buf);
        if result.is_err() && Instant::now() >= self.deadline {
            self.expired.set(true);
        }
        result
    }
}

/// Read one line of at most [`MAX_AGY_HEADER_LINE_BYTES`] into `line`. A longer line is an error.
fn read_bounded_agy_line<R: BufRead>(reader: &mut R, line: &mut String) -> std::io::Result<usize> {
    let read = (&mut *reader)
        .take(MAX_AGY_HEADER_LINE_BYTES)
        .read_line(line)?;
    if read as u64 >= MAX_AGY_HEADER_LINE_BYTES && !line.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "antigravity response line is too long",
        ));
    }
    Ok(read)
}

fn read_agy_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        match read_bounded_agy_line(reader, &mut size_line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if chunk_len == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        let remaining = max_bytes.saturating_sub(out.len());
        let to_read = chunk_len.min(remaining);
        if to_read == 0 {
            break;
        }
        let start = out.len();
        out.resize(start + to_read, 0);
        if reader.read_exact(&mut out[start..]).is_err() {
            out.truncate(start);
            break;
        }
        if chunk_len > to_read {
            break;
        }
        let mut crlf = [0u8; 2];
        if reader.read_exact(&mut crlf).is_err() {
            break;
        }
    }
    out
}

/// POST a JSON body to `127.0.0.1:port`, returning the status code, status line, and body.
/// `check_target` runs before the connection is opened so the caller can enforce its policy.
pub fn post_loopback(
    port: u16,
    csrf: &str,
    procedure: &str,
    body: &str,
    limits: Limits,
    check_target: impl FnOnce(&SocketAddr) -> io::Result<()>,
) -> Result<(u16, String, String), String> {
    let Limits {
        timeout,
        overall_timeout: overall,
        max_body_bytes,
    } = limits;
    let deadline = Instant::now() + overall;
    let host = format!("127.0.0.1:{port}");
    // `procedure` and `csrf` are written into the request line and a header: a CR, LF or space
    // would end that field and let the caller add headers or a second request.
    for (what, value) in [("procedure", procedure), ("csrf token", csrf)] {
        if value.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(format!(
                "antigravity revert {what} is not a single header-safe token"
            ));
        }
    }
    let request = format!(
        "POST {procedure} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         x-codeium-csrf-token: {csrf}\r\n\
         \r\n\
         {body}",
        body.len()
    );
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    check_target(&target).map_err(|e| e.to_string())?;
    let mut stream = TcpStream::connect_timeout(&target, timeout)
        .map_err(|err| format!("antigravity revert connect to {host} failed: {err}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| format!("antigravity revert read timeout failed: {err}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| format!("antigravity revert write timeout failed: {err}"))?;
    stream
        .write_all(request.as_bytes())
        .map_err(|err| format!("antigravity revert write to {host} failed: {err}"))?;
    let mut reader = std::io::BufReader::new(DeadlineReader {
        inner: stream,
        deadline,
        timeout,
        expired: std::cell::Cell::new(false),
    });
    let mut status = String::new();
    read_bounded_agy_line(&mut reader, &mut status)
        .map_err(|err| format!("antigravity revert read from {host} failed: {err}"))?;
    // A server that closes without answering is not an HTTP "status 0".
    if status
        .split_whitespace()
        .nth(1)
        .and_then(|raw| raw.parse::<u16>().ok())
        .is_none()
    {
        return Err(format!(
            "antigravity revert read from {host} returned no valid HTTP status line"
        ));
    }
    let mut header_bytes = status.len();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        match read_bounded_agy_line(&mut reader, &mut line) {
            Ok(0) => break,
            Ok(read) => {
                header_bytes += read;
                if header_bytes > MAX_AGY_HEADER_SECTION_BYTES {
                    return Err(format!(
                        "antigravity revert response headers from {host} are too long"
                    ));
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.trim();
                    let value = value.trim();
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.parse::<usize>().ok();
                    } else if name.eq_ignore_ascii_case("transfer-encoding")
                        && value.to_ascii_lowercase().contains("chunked")
                    {
                        is_chunked = true;
                    }
                }
            }
            Err(err) if reader.get_ref().expired.get() => {
                return Err(format!("antigravity revert read from {host} failed: {err}"));
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                return Err(format!("antigravity revert read from {host} failed: {err}"));
            }
            Err(_) => break,
        }
    }
    let resp_bytes = if is_chunked {
        read_agy_chunked_body(&mut reader, max_body_bytes)
    } else {
        let max_body = content_length.unwrap_or(max_body_bytes).min(max_body_bytes);
        let mut buf = Vec::new();
        if max_body > 0 {
            let _ = (&mut reader).take(max_body as u64).read_to_end(&mut buf);
        }
        buf
    };
    if reader.get_ref().expired.get() {
        return Err(format!(
            "antigravity revert read from {host} exceeded its {overall:?} deadline"
        ));
    }
    let resp_body = String::from_utf8_lossy(&resp_bytes).into_owned();
    let code = status
        .split_whitespace()
        .nth(1)
        .and_then(|raw| raw.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((code, status.trim().to_string(), resp_body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn posts_the_native_request_to_the_checked_target() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let timeout = Duration::from_secs(2);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(timeout)).unwrap();
            let expected = format!(
                "POST /sample HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
                 Content-Length: 4\r\nConnection: close\r\nx-codeium-csrf-token: fixture\r\n\r\n\"é\""
            );
            let mut request = vec![0; expected.len()];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, expected.as_bytes());
            stream
                .write_all(b"HTTP/1.1 429 Too Many Requests \r\nContent-Length: 4\r\n\r\nwait")
                .unwrap();
        });
        let response = post_loopback(
            address.port(),
            "fixture",
            "/sample",
            "\"é\"",
            Limits::new(timeout, 2),
            |target| {
                assert_eq!(*target, address);
                Ok(())
            },
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(
            response,
            (429, "HTTP/1.1 429 Too Many Requests".into(), "wa".into())
        );
    }
}
