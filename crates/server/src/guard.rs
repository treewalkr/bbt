//! Whose requests bbt answers. It listens on this computer only, but so does the browser,
//! and a web page open in it can send requests here. Two ways are closed:
//!
//! - A site can move its own name to this computer's address (DNS rebinding). To the
//!   browser bbt is then that site, whose page may read every answer. But the request
//!   still carries the site's name, and bbt only answers to its own.
//! - Any page can send a plain request without seeing the answer, and that alone would
//!   start a sync. The browser says when a request comes from another site's page.
//!
//! Programs on this computer, like bbt's helper, are not browsers and say nothing about
//! where they come from. They are let through: they could reach the disks without bbt.

use crate::api::{ApiError, AppState};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::IpAddr;
use std::sync::Arc;

/// The name in `mac.example:24781`, `[::1]:24781` or a whole address, as it is compared.
fn name(text: &str) -> String {
    let text = text.trim();
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    let text = text.split('/').next().unwrap_or_default();
    let host = match text.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        // More than one colon and no brackets: an IPv6 address by itself.
        None if text.matches(':').count() > 1 => text,
        None => text.split(':').next().unwrap_or_default(),
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// `BBT_HOSTS`: other names bbt is opened by, like `mac.example, bbt.home`.
pub fn names(list: &str) -> Vec<String> {
    list.split(',')
        .map(name)
        .filter(|n| !n.is_empty())
        .collect()
}

/// A number is no site's name: nobody can move it to another computer.
fn is_ours(host: &str, names: &[String]) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok() || names.iter().any(|n| n == host)
}

/// Sent by another site's page, as far as the browser says.
fn from_elsewhere(headers: &HeaderMap) -> bool {
    let text = |name| headers.get(name).map(|v| v.to_str().unwrap_or_default());
    match text("sec-fetch-site") {
        Some(site) => site != "same-origin" && site != "none",
        // Not said by older browsers, nor to an address like http://mac.example.
        None => text("origin").is_some_and(|origin| {
            let sent_from = origin.split_once("://").map(|(_, rest)| rest);
            sent_from != text("host")
        }),
    }
}

/// Why a request is not answered, or `None`.
fn refusal(headers: &HeaderMap, uri: &Uri, names: &[String]) -> Option<String> {
    let hosts = headers.get_all(header::HOST).iter();
    let asked = hosts
        .map(|v| v.to_str().unwrap_or("?"))
        .chain(uri.authority().map(|a| a.as_str()));
    for host in asked.map(name) {
        if !is_ours(&host, names) {
            return Some(format!(
                "bbt doesn't answer to the name {host:?}. If that is how you open it, add it to \
                 BBT_HOSTS in .env and start bbt again."
            ));
        }
    }
    // A link to bbt on another site still opens it.
    let page = !uri.path().starts_with("/api/") && uri.path() != "/img";
    (!page && from_elsewhere(headers))
        .then(|| "bbt doesn't take requests from other sites' pages.".into())
}

pub async fn check(State(s): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let names = s.config.as_ref().map_or(&[][..], |c| &c.hosts);
    match refusal(request.headers(), request.uri(), names) {
        None => next.run(request).await,
        Some(why) if request.uri().path().starts_with("/api/") => {
            ApiError(StatusCode::FORBIDDEN, why).into_response()
        }
        Some(why) => (StatusCode::FORBIDDEN, why).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(uri: &str, headers: &[(&'static str, &str)], names: &[String]) -> bool {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.append(*k, v.parse().unwrap());
        }
        refusal(&map, &uri.parse().unwrap(), names).is_some()
    }

    #[test]
    fn answers_to_its_own_names_only() {
        let named = names("https://Mac.Example:443/, bbt.home,, ");
        assert_eq!(named, ["mac.example", "bbt.home"]);
        for host in [
            "localhost:24781",
            "LOCALHOST",
            "localhost.:24781",
            "127.0.0.1:24781",
            "[::1]:24781",
            "192.168.1.20:24781",
            "mac.example",
            "bbt.home:24781",
        ] {
            assert!(!refused("/", &[("host", host)], &named), "{host}");
        }
        for host in [
            "bad.example:24781",
            "localhost.bad.example",
            "127.0.0.1.bad.example:24781",
            "bad.example:127",
            "xmac.example",
            "",
        ] {
            for uri in ["/", "/api/agent", "/img?u=x", "/app.js"] {
                assert!(refused(uri, &[("host", host)], &named), "{host} {uri}");
            }
        }
        // Named only where it was set, and no second name is slipped in beside a good one.
        assert!(refused("/", &[("host", "mac.example")], &[]));
        let two = [("host", "localhost"), ("host", "bad.example")];
        assert!(refused("/", &two, &[]));
        assert!(refused(
            "http://bad.example/",
            &[("host", "localhost")],
            &[]
        ));
        // Not a browser: one always says whom it is asking.
        assert!(!refused("/api/agent/next", &[], &[]));
    }

    #[test]
    fn other_sites_pages_can_open_bbt_but_ask_nothing_of_it() {
        let ask = |uri: &str, more: &[(&'static str, &str)]| {
            let mut all = vec![("host", "127.0.0.1:24781")];
            all.extend_from_slice(more);
            refused(uri, &all, &[])
        };
        for site in ["cross-site", "same-site"] {
            assert!(ask("/api/sync", &[("sec-fetch-site", site)]));
            assert!(ask("/api/torrents/1/download", &[("sec-fetch-site", site)]));
            assert!(ask("/img?u=x", &[("sec-fetch-site", site)]));
            assert!(!ask("/", &[("sec-fetch-site", site)]));
        }
        for site in ["same-origin", "none"] {
            assert!(!ask("/api/sync", &[("sec-fetch-site", site)]));
        }
        // bbt's own page says "same-origin" whatever stands between it and bbt.
        let own = [("sec-fetch-site", "same-origin"), ("origin", "https://mac")];
        assert!(!ask("/api/sync", &own));
        // A browser that only says the origin.
        assert!(!ask("/api/sync", &[("origin", "http://127.0.0.1:24781")]));
        for origin in [
            "https://bad.example",
            "http://127.0.0.1:3000",
            "http://127.0.0.1",
            "null",
        ] {
            assert!(ask("/api/sync", &[("origin", origin)]), "{origin}");
        }
        // bbt's helper and curl say neither.
        assert!(!ask("/api/agent/next", &[]));
    }
}
