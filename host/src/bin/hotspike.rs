//! A small, dependency-free client for a running host's status surfaces.
//!
//! ```text
//! hotspike status
//! hotspike status --url 127.0.0.1:4000 --json
//! hotspike status --watch
//! ```
//!
//! The text form asks `/__hot/status` and prints it unchanged; `--json` asks
//! `/__hot/status.json`. Keeping both means the CLI never needs a JSON parser
//! or a runtime, so it builds everywhere the host does.

use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

const USAGE: &str = "\
usage: hotspike [status] [--url HOST[:PORT]] [--json] [--watch]

  status        print the host status (the default when no command is given)
  --url         host address, default 127.0.0.1:3111; http:// is accepted
  --json        print /__hot/status.json instead of /__hot/status
  --watch       poll once a second until interrupted

The host serves these routes only when it is running with its own listener
(see hotspike/host). A connection error exits with status 1.";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Options {
    base: String,
    json: bool,
    watch: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            base: "127.0.0.1:3111".to_string(),
            json: false,
            watch: false,
        }
    }
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "status" => {}
                "--json" => options.json = true,
                "--watch" => options.watch = true,
                "--url" => {
                    let value = args
                        .next()
                        .ok_or_else(|| "--url needs a host[:port] value".to_string())?;
                    options.base = parse_base(&value)?;
                }
                "-h" | "--help" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
            }
        }
        Ok(options)
    }
}

/// Accepts `host:port`, `host`, or an `http://` prefix. A host without a port
/// gets port 80, matching a URL. Paths and schemes other than http are refused
/// rather than silently mangled.
fn parse_base(raw: &str) -> Result<String, String> {
    let trimmed = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("HTTP://"))
        .unwrap_or(raw);
    if trimmed.is_empty() {
        return Err("the host address is empty".to_string());
    }
    if trimmed.contains('/') {
        return Err(format!("{raw:?} includes a path; pass only host[:port]"));
    }
    if trimmed.starts_with("https://") {
        return Err("https is not supported by this plain-HTTP client".to_string());
    }
    if trimmed.contains(':') {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}:80"))
    }
}

fn body_of(response: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(response);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "the response had no header/body separator".to_string())?;
    let status = head.lines().next().unwrap_or("<no status line>");
    if !status.contains(" 200 ") {
        return Err(format!("the host answered {status:?}: {}", body.trim()));
    }
    Ok(body.to_string())
}

fn get(base: &str, path: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect(base)
        .map_err(|error| format!("could not connect to {base}: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let request = format!("GET {path} HTTP/1.0\r\nHost: {base}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("could not write to {base}: {error}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|error| format!("could not read from {base}: {error}"))?;
    body_of(&response)
}

fn run() -> Result<(), String> {
    let options = Options::parse(env::args().skip(1))?;
    let path = if options.json {
        "/__hot/status.json"
    } else {
        "/__hot/status"
    };
    loop {
        let body = get(&options.base, path)?;
        print!("{body}");
        if !body.ends_with('\n') {
            println!();
        }
        if !options.watch {
            return Ok(());
        }
        thread::sleep(Duration::from_secs(1));
        println!("---");
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hotspike: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_accepts_bare_and_scheme_forms() {
        assert_eq!(parse_base("127.0.0.1:8080").unwrap(), "127.0.0.1:8080");
        assert_eq!(
            parse_base("http://127.0.0.1:8080").unwrap(),
            "127.0.0.1:8080"
        );
        assert_eq!(parse_base("localhost").unwrap(), "localhost:80");
        assert!(parse_base("http://127.0.0.1:8080/status").is_err());
        assert!(parse_base("https://127.0.0.1:8080").is_err());
        assert!(parse_base("").is_err());
    }

    #[test]
    fn usage_documents_the_default_port() {
        assert!(USAGE.contains("127.0.0.1:3111"));
        assert!(!USAGE.contains("8080"));
    }

    #[test]
    fn options_default_to_text_on_the_standard_port() {
        let options = Options::parse(Vec::new()).unwrap();
        assert_eq!(options.base, "127.0.0.1:3111");
        assert!(!options.json);
        assert!(!options.watch);
    }

    #[test]
    fn options_parse_status_flags_in_any_order() {
        let options = Options::parse(
            [
                "--json",
                "status",
                "--url",
                "http://127.0.0.1:9000",
                "--watch",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .unwrap();
        assert_eq!(options.base, "127.0.0.1:9000");
        assert!(options.json && options.watch);
        assert!(Options::parse(["--url".to_string()]).is_err());
        assert!(Options::parse(["--nope".to_string()]).is_err());
    }

    #[test]
    fn bodies_are_extracted_only_from_200_responses() {
        let ok = b"HTTP/1.0 200 OK\r\ncontent-type: text/plain\r\n\r\nstate: serving\n";
        assert_eq!(body_of(ok).unwrap(), "state: serving\n");
        let missing = b"HTTP/1.0 404 Not Found\r\n\r\nno route";
        assert!(body_of(missing).unwrap_err().contains("404"));
        assert!(body_of(b"not http").is_err());
    }
}
