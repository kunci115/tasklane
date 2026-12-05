//! Which `Host` a request may name.
//!
//! A web page on another site can make a browser send requests to `127.0.0.1:8080` by pointing its own name at that
//! address ("DNS rebinding"). The request then carries the attacker's name in `Host`. tasklane answers only for the
//! names it is known by, so such a request is refused before it reaches anything.
//!
//! The rule: with `TASKLANE_ALLOWED_HOSTS` (a comma-separated list of names, no ports; `*` turns the check off) only
//! those names, the host of `TASKLANE_PUBLIC_URL` and the loopback names answer. Without it, a server bound to a
//! loopback address answers to the loopback names and the host of `TASKLANE_PUBLIC_URL`; a server bound to another
//! address (a container, a LAN) cannot know its own names and checks nothing. `/healthz` and `/readyz` are never
//! checked: probes address a pod or a service by whatever name it has.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header::HOST, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

pub struct HostGuard {
    /// Lower-case host names that may answer; `None` checks nothing.
    allowed: Option<Vec<String>>,
}

/// The name in a `Host` header or a URL authority, without the port, in lower case. `[::1]:8080` gives `::1`.
fn name_of(authority: &str) -> String {
    let a = authority.trim();
    let a = a.rsplit('@').next().unwrap_or(a);
    let name = if let Some(rest) = a.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        a.split(':').next().unwrap_or("")
    };
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn is_loopback(name: &str) -> bool {
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl HostGuard {
    /// `bind` is `TASKLANE_BIND` (`127.0.0.1:8080`), `public_url` is `TASKLANE_PUBLIC_URL` and `listed` is
    /// `TASKLANE_ALLOWED_HOSTS`. Cost: O(number of names).
    pub fn new(bind: &str, public_url: Option<&str>, listed: Option<&str>) -> Self {
        let public = public_url
            .and_then(|u| u.split("://").nth(1))
            .map(|rest| name_of(rest.split('/').next().unwrap_or("")))
            .filter(|n| !n.is_empty());
        let names: Vec<String> = listed
            .map(|l| {
                l.split(',')
                    .map(name_of)
                    .filter(|n| !n.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if names.iter().any(|n| n == "*") {
            return HostGuard { allowed: None };
        }
        if listed.is_none() && !is_loopback(&name_of(bind)) {
            return HostGuard { allowed: None };
        }
        let mut allowed = names;
        allowed.extend(public);
        HostGuard {
            allowed: Some(allowed),
        }
    }

    /// May a request that names `host` (the `Host` header, if it had one) be answered?
    pub fn allows(&self, host: Option<&str>) -> bool {
        let Some(allowed) = &self.allowed else {
            return true;
        };
        // no Host at all is not a browser's doing (HTTP/1.0 tools, probes)
        let Some(host) = host else {
            return true;
        };
        let name = name_of(host);
        is_loopback(&name) || allowed.iter().any(|a| *a == name)
    }
}

/// The middleware: refuse a request whose `Host` is not one of the names this server answers to.
pub async fn check(State(guard): State<Arc<HostGuard>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path == "/healthz" || path == "/readyz" {
        return next.run(req).await;
    }
    let host = req.headers().get(HOST).and_then(|h| h.to_str().ok());
    if guard.allows(host) {
        return next.run(req).await;
    }
    (
        StatusCode::MISDIRECTED_REQUEST,
        "This address is not one tasklane answers to. If it is yours, add its name to TASKLANE_ALLOWED_HOSTS \
         (or set TASKLANE_PUBLIC_URL).\n",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    fn guard(bind: &str, public: Option<&str>, listed: Option<&str>) -> HostGuard {
        HostGuard::new(bind, public, listed)
    }

    #[test]
    fn a_local_install_answers_to_its_loopback_names_and_nobody_elses() {
        let g = guard("127.0.0.1:8080", None, None);
        for ok in [
            "localhost",
            "localhost:8080",
            "127.0.0.1:8080",
            "[::1]:8080",
            "tasklane.localhost",
        ] {
            assert!(g.allows(Some(ok)), "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:8080",
            "127.0.0.1.evil.example",
            "10.0.0.5",
            "localhost.evil.example",
        ] {
            assert!(!g.allows(Some(bad)), "{bad}");
        }
        assert!(g.allows(None), "no Host header is not a browser");
    }

    #[test]
    fn the_public_address_and_listed_names_answer_too_and_case_and_a_trailing_dot_do_not_matter() {
        let g = guard(
            "127.0.0.1:8080",
            Some("https://Tasklane.Example.com/"),
            Some("tasklane.internal, other.example"),
        );
        for ok in [
            "tasklane.example.com",
            "TASKLANE.example.com:443",
            "tasklane.internal",
            "other.example.",
            "localhost",
        ] {
            assert!(g.allows(Some(ok)), "{ok}");
        }
        assert!(!g.allows(Some("evil.example")));
    }

    #[test]
    fn a_server_that_cannot_know_its_names_checks_nothing_until_it_is_told_them() {
        // a container or a LAN address: the browser may come by any name
        assert!(guard("0.0.0.0:8080", None, None).allows(Some("evil.example")));
        assert!(
            guard("0.0.0.0:8080", Some("https://t.example.com"), None).allows(Some("evil.example"))
        );
        let told = guard("0.0.0.0:8080", None, Some("t.example.com"));
        assert!(told.allows(Some("t.example.com")));
        assert!(!told.allows(Some("evil.example")));
        // and a star turns the check off even on loopback
        assert!(guard("127.0.0.1:8080", None, Some("*")).allows(Some("evil.example")));
    }

    #[tokio::test]
    async fn the_middleware_refuses_a_foreign_name_but_never_a_probe() {
        let app = Router::new()
            .route("/", get(|| async { "console" }))
            .route("/readyz", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                Arc::new(guard("127.0.0.1:8080", None, None)),
                check,
            ));
        let ask = |path: &str, host: &str| {
            Request::builder()
                .uri(path)
                .header(HOST, host)
                .body(Body::empty())
                .unwrap()
        };
        let r = app
            .clone()
            .oneshot(ask("/", "localhost:8080"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app.clone().oneshot(ask("/", "evil.example")).await.unwrap();
        assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
        let r = app
            .oneshot(ask("/readyz", "pod-7.cluster.local"))
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "a probe names the pod, not localhost"
        );
    }
}
