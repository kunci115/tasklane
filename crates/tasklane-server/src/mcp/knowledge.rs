//! The team's knowledge for a person's AI tool: GBrain, read through a context gateway on this machine
//! (`contrib/gbrain-context-gateway/`, `docs/gbrain.md`), the same three reads the agents have. A person never gets a GBrain
//! credential: a gateway holds a read-only client, and what a person asks is recorded under their name here (`mcp.call`).
//!
//! This is optional and off by default: the tools exist only when the operator sets `TASKLANE_MCP_KNOWLEDGE_URL`. The address
//! is the operator's own, but a gateway speaks plain HTTP and holds the keys to the knowledge, so it must be on this machine:
//! the setting is refused at start when it is not (`loopback`), and this small client asks nothing else. That is a request
//! over a socket and nothing more: no other host is ever asked, whatever a model typed.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The most a note's request carries, in bytes: the gateway's own limit is far above this.
const MAX_BODY: usize = 8 * 1024;
/// What is read of an answer at most, and how long a call may take.
const MAX_RESPONSE: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);

/// Text as it goes in a query: letters, digits and `-_.~` as they are, every other byte as `%XX`. Cost: O(n).
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The host and port of an `http://` address that is on this machine, and `None` for anything else (another host, https, a
/// user name in front, a port that is not a number). Cost: O(|base|).
pub(crate) fn loopback(base: &str) -> Option<(String, u16)> {
    let rest = base.strip_prefix("http://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, tail) = inner.split_once(']')?;
        (
            h.to_string(),
            tail.strip_prefix(':')
                .map(str::parse::<u16>)
                .transpose()
                .ok()?
                .unwrap_or(80),
        )
    } else if let Some((h, p)) = authority.split_once(':') {
        (h.to_string(), p.parse::<u16>().ok()?)
    } else {
        (authority.to_string(), 80)
    };
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1").then_some((host, port))
}

/// The status and the text of a plain HTTP/1 answer that ends when the connection does. An answer in chunks is refused: the
/// gateway does not send one, and a decoder for what is not there is only more to get wrong. Cost: O(n).
pub(crate) fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("the answer has no end of headers")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or("the answer has no status")?;
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return Err("the answer came in chunks".into());
    }
    Ok((
        status,
        String::from_utf8_lossy(&raw[split + 4..]).to_string(),
    ))
}

/// A path and a query as this code made them: it starts with `/` and has no space, control character or line break in it.
/// Cost: O(|target|).
fn check_target(target: &str) -> Result<(), String> {
    if !target.starts_with('/') || target.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err("not a path".into());
    }
    Ok(())
}

/// `GET <target>` on the gateway. `target` is a path and a query that this code made with `encode`; anything with a space or
/// a line break in it is refused. Cost: one connection and one request, at most 64 KiB read, 15 seconds.
pub(crate) async fn get(base: &str, target: &str) -> Result<(u16, String), String> {
    exchange(base, |host, port| {
        check_target(target)?;
        Ok(format!(
            "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: text/plain\r\nUser-Agent: tasklane-mcp\r\n\r\n"
        ))
    })
    .await
}

/// `POST <target>` with a JSON body, and the one header that proves who asks (the note gateway's key). The header's name is
/// letters, digits and `-`, its value has no space and no control character, and the body is at most 8 KiB: anything else is
/// refused before a connection is made, so nothing a model wrote can start a second header or a second request. Cost: one
/// connection and one request, at most 64 KiB read, 15 seconds.
pub(crate) async fn post_json(
    base: &str,
    target: &str,
    header: Option<(&str, &str)>,
    body: &str,
) -> Result<(u16, String), String> {
    exchange(base, |host, port| {
        check_target(target)?;
        let extra = match header {
            Some((name, value)) => {
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err("not a header name".into());
                }
                if value.is_empty() || value.bytes().any(|b| b <= b' ' || b >= 0x7f) {
                    return Err("not a header value".into());
                }
                format!("{name}: {value}\r\n")
            }
            None => String::new(),
        };
        if body.len() > MAX_BODY {
            return Err("the body is too big".into());
        }
        Ok(format!(
            "POST {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: text/plain\r\nUser-Agent: tasklane-mcp\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n{body}",
            body.len()
        ))
    })
    .await
}

/// One exchange with a gateway: the request as `build` writes it for this host and port, sent over one connection, and the
/// answer. Only an address on this machine is ever connected to. Cost: one connection, at most 64 KiB read, 15 seconds.
async fn exchange(
    base: &str,
    build: impl FnOnce(&str, u16) -> Result<String, String>,
) -> Result<(u16, String), String> {
    let (host, port) =
        loopback(base).ok_or("the address of the knowledge service is not on this machine")?;
    let request = build(&host, port)?;
    let work = async {
        let mut s = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| e.to_string())?;
        s.write_all(request.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        while raw.len() < MAX_RESPONSE {
            let n = s.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        parse_response(&raw)
    };
    tokio::time::timeout(TIMEOUT, work)
        .await
        .map_err(|_| "it took too long".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_keeps_plain_letters_and_encodes_the_rest_by_bytes() {
        assert_eq!(encode("abc-1_2.3~"), "abc-1_2.3~");
        assert_eq!(encode("a b/c?d&e=é\n"), "a%20b%2Fc%3Fd%26e%3D%C3%A9%0A");
        assert_eq!(encode(""), "");
    }

    #[test]
    fn only_an_http_address_on_this_machine_is_asked() {
        assert_eq!(
            loopback("http://127.0.0.1:18095"),
            Some(("127.0.0.1".into(), 18095))
        );
        assert_eq!(
            loopback("http://127.0.0.1:18095/"),
            Some(("127.0.0.1".into(), 18095))
        );
        assert_eq!(loopback("http://localhost"), Some(("localhost".into(), 80)));
        assert_eq!(loopback("http://[::1]:7"), Some(("::1".into(), 7)));
        for bad in [
            "https://127.0.0.1:1",
            "http://192.0.2.17:18095",
            "http://127.0.0.1.evil.example:80",
            "http://evil.example@127.0.0.1:80",
            "http://127.0.0.1:notaport",
            "http://[::1",
            "ftp://127.0.0.1",
            "127.0.0.1:18095",
            "",
        ] {
            assert_eq!(loopback(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn nothing_a_model_wrote_can_start_a_second_request_and_other_hosts_are_not_asked() {
        // a refusal comes before any connection: the port is closed, so a connection would say so instead
        for target in [
            "/search?q=a\r\nX: y",
            "/search?q=a b",
            "search",
            "/page?slug=a\0b",
        ] {
            let e = get("http://127.0.0.1:1", target).await.unwrap_err();
            assert_eq!(e, "not a path", "{target:?}");
        }
        assert!(get("http://192.0.2.17:18095", "/search?q=a")
            .await
            .unwrap_err()
            .contains("not on this machine"));
        // a good one gets as far as the connection
        let e = get("http://127.0.0.1:1", "/search?q=a").await.unwrap_err();
        assert_ne!(e, "not a path");
    }

    #[tokio::test]
    async fn nothing_a_model_wrote_can_start_a_second_header_or_a_second_request_in_a_post() {
        let base = "http://127.0.0.1:1";
        // a refusal comes before any connection: the port is closed, so a connection would say so instead
        for (target, header, body) in [
            ("/note\r\nX: y", None, "{}"),
            ("/no te", None, "{}"),
            ("note", None, "{}"),
            ("/note", Some(("X-Notes-Key", "a\r\nX-Evil: 1")), "{}"),
            ("/note", Some(("X-Notes-Key", "a b")), "{}"),
            ("/note", Some(("X-Notes-Key", "")), "{}"),
            ("/note", Some(("X Notes", "k")), "{}"),
            ("/note", Some(("X-Notes-Key\r\nX-Evil", "k")), "{}"),
        ] {
            let e = post_json(base, target, header, body).await.unwrap_err();
            assert!(e.starts_with("not a "), "{target:?} {header:?}: {e}");
        }
        let big = "x".repeat(MAX_BODY + 1);
        assert_eq!(
            post_json(base, "/note", None, &big).await.unwrap_err(),
            "the body is too big"
        );
        // and an address that is not this machine is not asked, whatever the body
        assert!(post_json("http://192.0.2.17:18098", "/note", None, "{}")
            .await
            .unwrap_err()
            .contains("not on this machine"));
        // a good one gets as far as the connection
        let e = post_json(base, "/note", Some(("X-Notes-Key", "abc123")), "{}")
            .await
            .unwrap_err();
        assert!(!e.starts_with("not a "), "{e}");
    }

    #[test]
    fn an_answer_is_a_status_and_its_text_and_an_answer_in_chunks_is_refused() {
        assert_eq!(
            parse_response(
                b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nhi"
            )
            .unwrap(),
            (200, "hi".to_string())
        );
        assert_eq!(
            parse_response(b"HTTP/1.1 502 Bad Gateway\r\n\r\ncontext source unavailable").unwrap(),
            (502, "context source unavailable".to_string())
        );
        assert!(parse_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n"
        )
        .is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n").is_err());
        assert!(parse_response(b"nonsense\r\n\r\n").is_err());
    }
}
