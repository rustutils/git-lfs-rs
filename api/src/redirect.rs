//! Follow HTTP redirects with upstream's rules.
//!
//! reqwest's own redirect handling keeps credentials when only the scheme
//! changes, and follows a redirect from HTTPS to HTTP. Upstream's
//! `newRequestForRetry` does neither, so clients built for Git LFS should
//! disable reqwest's redirects and send requests with [`send_with_redirects`].

use std::future::Future;
use std::pin::Pin;

use reqwest::header::{AUTHORIZATION, COOKIE, HeaderValue, LOCATION};
use reqwest::{Client, Request, Response, StatusCode, Url};

use crate::error::{ApiError, RedirectError};

/// How many redirects one request may follow, as with Go's and reqwest's
/// own clients.
///
/// Upstream means to stop after two, but its check never trips, so it
/// follows any number.
pub const MAX_REDIRECTS: usize = 10;

/// The `User-Agent` of every request, such as
/// `git-lfs-rs/1.2.3 (linux x86_64)`.
///
/// The name isn't upstream's `git-lfs`, so that a server can tell the
/// two clients apart.
pub fn user_agent() -> String {
    format!(
        "git-lfs-rs/{} ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// A `reqwest::Client` that leaves redirects to [`send_with_redirects`].
pub fn http_client() -> Client {
    // reqwest takes the process's rustls provider and has none of its
    // own. This keeps one that's already installed.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .user_agent(user_agent())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("TLS backend should initialize")
}

/// Send `request`, following redirects.
///
/// The method, headers, and body are kept, except that `Authorization` and
/// `Cookie` are dropped once a redirect leaves the original origin. A
/// redirect from HTTPS to HTTP is refused. A request whose body can't be
/// copied, such as a stream, isn't redirected: the redirect response is
/// returned.
///
/// A request that fails to connect is sent again, up to `retries` times, as
/// in upstream's `DoWithRedirect`. Each request is logged as an
/// `HTTP: <method> <url>` trace line and each response as `HTTP: <status>`,
/// like upstream.
pub async fn send_with_redirects(
    client: &Client,
    request: Request,
    retries: u32,
) -> Result<Response, ApiError> {
    send_with_redirects_authorized(client, request, retries, |_| Box::pin(async { None })).await
}

/// The `Authorization` to send to a URL on another origin, if any.
pub(crate) type Authorization = Pin<Box<dyn Future<Output = Option<HeaderValue>> + Send>>;

/// Like [`send_with_redirects`], but a redirect to another origin sends the
/// `Authorization` that `authorize` gives for its URL, if any, as
/// upstream's `doWithAuth` does for a redirected request.
pub(crate) async fn send_with_redirects_authorized(
    client: &Client,
    request: Request,
    retries: u32,
    mut authorize: impl FnMut(Url) -> Authorization + Send,
) -> Result<Response, ApiError> {
    let mut request = request;
    let mut redirects = 0;
    loop {
        let next = request.try_clone();
        trace_request(&request);
        let response = execute_with_retries(client, request, retries).await?;
        trace_response(&response);
        let Some(mut next) = next else {
            return Ok(response);
        };
        let Some(location) = redirect_target(&response) else {
            return Ok(response);
        };
        if redirects == MAX_REDIRECTS {
            return Err(RedirectError::TooMany.into());
        }
        // The request is a copy of the last one, so what's dropped here
        // stays dropped on later redirects.
        if !redirect_keeps_credentials(next.url(), &location)? {
            next.headers_mut().remove(AUTHORIZATION);
            next.headers_mut().remove(COOKIE);
            if let Some(value) = authorize(location.clone()).await {
                next.headers_mut().insert(AUTHORIZATION, value);
            }
        }
        *next.url_mut() = location;
        request = next;
        redirects += 1;
    }
}

/// Send `request`, sending it again up to `retries` times if it fails to
/// connect.
///
/// A request whose body can't be copied is sent once.
async fn execute_with_retries(
    client: &Client,
    request: Request,
    retries: u32,
) -> Result<Response, reqwest::Error> {
    let mut request = request;
    let mut left = retries;
    loop {
        let again = if left > 0 { request.try_clone() } else { None };
        match (client.execute(request).await, again) {
            (Err(_), Some(again)) => {
                request = again;
                left -= 1;
            }
            (result, _) => return result,
        }
    }
}

/// Log `HTTP: <method> <url>` as a trace line, without the query, as
/// upstream's `traceReq` does.
pub fn trace_request(request: &Request) {
    let url = request.url().as_str();
    let url = url.split_once('?').map_or(url, |(base, _)| base);
    log::trace!("HTTP: {} {url}", request.method());
}

/// Log `HTTP: <status>` as a trace line, as upstream does.
pub fn trace_response(response: &Response) {
    log::trace!("HTTP: {}", response.status().as_u16());
}

/// The URL `response` redirects to, if it's a redirect that should be
/// followed.
fn redirect_target(response: &Response) -> Option<Url> {
    let followed = [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::SEE_OTHER,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ];
    if !followed.contains(&response.status()) {
        return None;
    }
    let location = response.headers().get(LOCATION)?.to_str().ok()?;
    response.url().join(location).ok()
}

/// Check a redirect from `from` to `to`, like upstream's `newRequestForRetry`.
///
/// Fails on a redirect from HTTPS to HTTP. Otherwise returns whether
/// credentials may still be sent, which is only when the scheme, host, and
/// port stay the same.
pub fn redirect_keeps_credentials(from: &Url, to: &Url) -> Result<bool, ApiError> {
    if from.scheme() == "https" && to.scheme() == "http" {
        return Err(RedirectError::Insecure.into());
    }
    Ok(from.origin() == to.origin())
}

/// Whether a header carries credentials that mustn't follow a redirect to
/// another origin.
pub fn is_credential_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("cookie")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keeps(from: &str, to: &str) -> Result<bool, ApiError> {
        redirect_keeps_credentials(&Url::parse(from).unwrap(), &Url::parse(to).unwrap())
    }

    #[test]
    fn same_origin_keeps_credentials() {
        assert!(keeps("https://a.test/x", "https://a.test/y?z").unwrap());
    }

    #[test]
    fn another_origin_drops_credentials() {
        for (from, to) in [
            ("https://a.test/x", "https://b.test/x"),
            ("https://a.test/x", "https://a.test:8443/x"),
            // Same host and port, but a new scheme.
            ("http://a.test:8080/x", "https://a.test:8080/x"),
        ] {
            assert!(!keeps(from, to).unwrap(), "{from} to {to}");
        }
    }

    #[test]
    fn https_to_http_is_refused() {
        assert!(matches!(
            keeps("https://a.test/x", "http://a.test/x"),
            Err(ApiError::Redirect(RedirectError::Insecure))
        ));
    }
}
