// SPDX-License-Identifier: Apache-2.0

//! The listener's admission check: a request is served only when its
//! `Host` names this machine's loopback interface at the port the
//! socket holds, and its `Origin`, when a browser sends one, is this
//! listener itself.
//!
//! A loopback socket says where a connection came from, not what the
//! client meant to reach. A page whose host name is re-pointed at
//! `127.0.0.1` (DNS rebinding) arrives over loopback as a same-origin
//! request carrying its own name in `Host`; a page on another origin
//! arrives with that origin in `Origin`. The check wraps the whole
//! router, so every route the listener mounts sits behind the same
//! rule.

use std::net::{Ipv4Addr, Ipv6Addr};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Serve `request` when [`admit`] lets it through; answer it with the
/// refusal otherwise. `port` is the port the listening socket holds.
pub(crate) async fn guard(State(port): State<u16>, request: Request, next: Next) -> Response {
    match admit(request.headers(), port) {
        Ok(()) => next.run(request).await,
        Err(refusal) => {
            // A header that is absent, or not text, records no field.
            let text = |name| request.headers().get(name).and_then(|v| v.to_str().ok());
            tracing::warn!(
                host = text(header::HOST),
                origin = text(header::ORIGIN),
                "refused a request not addressed to this listener: {}",
                refusal.body(),
            );
            refusal.into_response()
        }
    }
}

/// Why a request is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The request carries no `Host` header, or more than one.
    HostCount,
    /// `Host` does not name loopback at the bound port.
    Host,
    /// `Origin` is present and is not this listener.
    Origin,
}

impl Refusal {
    fn status(self) -> StatusCode {
        match self {
            Refusal::HostCount => StatusCode::BAD_REQUEST,
            Refusal::Host | Refusal::Origin => StatusCode::FORBIDDEN,
        }
    }

    fn body(self) -> &'static str {
        match self {
            Refusal::HostCount => "Bad Request: expected exactly one Host header",
            Refusal::Host => "Forbidden: Host header is not allowed",
            Refusal::Origin => "Forbidden: Origin header is not allowed",
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.status(), self.body()).into_response()
    }
}

/// Judge a request's headers against the listener on `port`.
///
/// `Host` must appear exactly once and name loopback at `port`. A
/// request with no `Origin` is a client that is not a browser and
/// passes; a present `Origin` must appear once and be `http://` plus an
/// authority `Host` would accept.
fn admit(headers: &HeaderMap, port: u16) -> Result<(), Refusal> {
    let host = single(headers, &header::HOST).ok_or(Refusal::HostCount)?;
    if host.and_then(loopback_port) != Some(port) {
        return Err(Refusal::Host);
    }
    if headers.contains_key(header::ORIGIN) {
        let origin = single(headers, &header::ORIGIN).flatten();
        let authority = origin.and_then(|origin| origin.strip_prefix("http://"));
        if authority.and_then(loopback_port) != Some(port) {
            return Err(Refusal::Origin);
        }
    }
    Ok(())
}

/// The one value of `name` in `headers`: `None` when the header is
/// absent or repeated, `Some(None)` when its value is not text.
fn single<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    Some(value.to_str().ok())
}

/// The port `authority` (`host[:port]`) names, when its host is this
/// machine's loopback interface: `localhost` in any letter case, or a
/// loopback address literal, an IPv6 one in brackets. An authority
/// without a port names `80`, the `http` default. Anything else — a
/// name other than `localhost`, userinfo, a path, a malformed literal —
/// names no loopback port.
fn loopback_port(authority: &str) -> Option<u16> {
    let (loopback, port) = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (literal, port) = bracketed.split_once(']')?;
            let ip: Ipv6Addr = literal.parse().ok()?;
            (ip.to_canonical().is_loopback(), port)
        }
        None => {
            let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
            let loopback = host.eq_ignore_ascii_case("localhost")
                || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
            (loopback, port)
        }
    };
    if !loopback {
        return None;
    }
    if port.is_empty() {
        return Some(80);
    }
    let digits = port.strip_prefix(':')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(HeaderName, &[u8])]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                name.clone(),
                HeaderValue::from_bytes(value).expect("header value"),
            );
        }
        map
    }

    #[test]
    fn a_repeated_host_is_refused_even_when_both_are_loopback() {
        let map = headers(&[
            (header::HOST, b"127.0.0.1:8765"),
            (header::HOST, b"127.0.0.1:8765"),
        ]);
        assert_eq!(admit(&map, 8765), Err(Refusal::HostCount));
    }

    #[test]
    fn a_repeated_origin_is_refused_even_when_both_are_this_listener() {
        let map = headers(&[
            (header::HOST, b"127.0.0.1:8765"),
            (header::ORIGIN, b"http://127.0.0.1:8765"),
            (header::ORIGIN, b"http://127.0.0.1:8765"),
        ]);
        assert_eq!(admit(&map, 8765), Err(Refusal::Origin));
    }

    #[test]
    fn a_host_that_is_not_text_is_refused() {
        let map = headers(&[(header::HOST, b"127.0.0.1:\xff")]);
        assert_eq!(admit(&map, 8765), Err(Refusal::Host));
    }

    /// `80` is the port an authority without one names, so a listener
    /// on `80` admits the bare forms and one on any other port does not.
    #[test]
    fn an_authority_without_a_port_names_eighty() {
        assert_eq!(loopback_port("localhost"), Some(80));
        assert_eq!(loopback_port("[::1]"), Some(80));
        assert_eq!(loopback_port("localhost:"), None);
    }

    /// The IPv4-mapped form of `127.0.0.1` is loopback; the unspecified
    /// addresses, which some browsers route to this machine, are not.
    #[test]
    fn loopback_literals_are_judged_by_address() {
        assert_eq!(loopback_port("[::ffff:127.0.0.1]:8765"), Some(8765));
        assert_eq!(loopback_port("127.255.0.9:8765"), Some(8765));
        assert_eq!(loopback_port("0.0.0.0:8765"), None);
        assert_eq!(loopback_port("[::]:8765"), None);
        assert_eq!(loopback_port("[::1]:+8765"), None);
    }
}
