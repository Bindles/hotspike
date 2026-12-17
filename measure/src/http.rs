//! Minimal HTTP/1.0 client and response parser for the measurement harness.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shared::status::Status as JsonStatus;

use crate::parse::{parse_status, Status};

#[derive(Clone)]
pub(crate) struct Client {
    address: Arc<String>,
    cookie: Arc<Mutex<Option<String>>>,
}

pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) body: String,
    set_cookie: Option<String>,
}

impl Client {
    pub(crate) fn new(port: u16) -> Client {
        Client {
            address: Arc::new(format!("127.0.0.1:{port}")),
            cookie: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn get(&self, path: &str) -> Result<Response, String> {
        self.get_with(path, Duration::from_secs(30))
    }

    pub(crate) fn get_with(&self, path: &str, timeout: Duration) -> Result<Response, String> {
        self.request("GET", path, &[], timeout)
    }

    pub(crate) fn get_with_header(
        &self,
        path: &str,
        name: &str,
        value: &str,
    ) -> Result<Response, String> {
        self.request("GET", path, &[(name, value)], Duration::from_secs(30))
    }

    pub(crate) fn post(&self, path: &str) -> Result<Response, String> {
        self.request("POST", path, &[], Duration::from_secs(30))
    }

    pub(crate) fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Response, String> {
        let address = self.address.as_str();
        let socket = address
            .to_socket_addrs()
            .map_err(|error| format!("resolve {address}: {error}"))?
            .next()
            .ok_or_else(|| format!("no socket address for {address}"))?;
        let mut stream = TcpStream::connect_timeout(&socket, Duration::from_secs(5))
            .map_err(|error| format!("connect {address}: {error}"))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let cookie = self.cookie.lock().unwrap().clone();
        let mut request =
            format!("{method} {path} HTTP/1.0\r\nHost: {address}\r\nConnection: close\r\n");
        if let Some(cookie) = cookie {
            request.push_str(&format!("Cookie: {cookie}\r\n"));
        }
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("write {path}: {error}"))?;
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|error| format!("read {path}: {error}"))?;

        let response = parse_response(&raw)?;
        if let Some(cookie) = &response.set_cookie {
            if let Some(pair) = cookie.split(';').next() {
                *self.cookie.lock().unwrap() = Some(pair.trim().to_string());
            }
        }
        Ok(response)
    }

    pub(crate) fn status(&self) -> Result<Status, String> {
        let response = self.get("/__hot/status")?;
        parse_status(&response.body)
            .ok_or_else(|| format!("malformed status body: {:?}", response.body))
    }

    pub(crate) fn status_json_body(&self) -> Result<String, String> {
        let response = self.get("/__hot/status.json")?;
        if response.status != 200 {
            return Err(format!("status.json returned {}", response.status));
        }
        Ok(response.body)
    }

    pub(crate) fn status_json(&self) -> Result<JsonStatus, String> {
        let body = self.status_json_body()?;
        JsonStatus::from_json(&body).ok_or_else(|| format!("malformed status.json body: {body:?}"))
    }
}

fn parse_response(raw: &[u8]) -> Result<Response, String> {
    if raw.is_empty() {
        return Err("empty response (the connection closed before any header)".to_string());
    }
    let split = raw
        .windows(4)
        .position(|window| window == &b"\r\n\r\n"[..])
        .ok_or_else(|| {
            format!(
                "malformed response: {:?}",
                String::from_utf8_lossy(&raw[..raw.len().min(200)])
            )
        })?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed status line: {status_line:?}"))?
        .parse()
        .map_err(|_| format!("malformed status line: {status_line:?}"))?;

    let mut chunked = false;
    let mut set_cookie = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
        if name == "set-cookie" && set_cookie.is_none() {
            set_cookie = Some(value.to_string());
        }
    }

    let body = if chunked {
        dechunk(&raw[split + 4..])?
    } else {
        raw[split + 4..].to_vec()
    };
    Ok(Response {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
        set_cookie,
    })
}

fn dechunk(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut index = 0;
    loop {
        let line_end = raw[index..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .map(|offset| index + offset)
            .ok_or_else(|| "truncated chunk header".to_string())?;
        let size_text = String::from_utf8_lossy(&raw[index..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size: {size_text:?}"))?;
        index = line_end + 2;
        if size == 0 {
            return Ok(out);
        }
        if index + size > raw.len() {
            return Err("truncated chunk body".to_string());
        }
        out.extend_from_slice(&raw[index..index + size]);
        index += size + 2;
    }
}
