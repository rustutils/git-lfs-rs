use std::sync::{Arc, Mutex};

use git_lfs_creds::{Credentials, FillContext, Helper, Query};
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderValue,
};
use reqwest::{Method, RequestBuilder, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::auth::{Auth, verbose_header_line};
use crate::error::{ApiError, ResponseError};
use crate::redirect::{Authorization, send_with_redirects, send_with_redirects_authorized};
use crate::ssh::{SharedSshResolver, SshAuth};
use crate::{CURL_LOG_TARGET, Operation};

/// `Content-Type` and `Accept` value for LFS API requests.
///
/// The spec in `docs/api/batch.md` also allows a `charset=utf-8` parameter,
/// which isn't sent.
pub(crate) const LFS_MEDIA_TYPE: &str = "application/vnd.git-lfs+json";

/// Maximum number of authenticated sends per request.
///
/// A request that starts without auth gets one extra, uncounted send first.
/// Matches upstream's `defaultMaxAuthAttempts` in `lfsapi/auth.go`.
const MAX_AUTH_ATTEMPTS: u32 = 3;

/// Gives the extra headers for a request URL, as `(name, value)` pairs.
pub type HeaderSource = Arc<dyn Fn(&str) -> Vec<(String, String)> + Send + Sync>;

/// HTTP client for one LFS endpoint.
///
/// Cheap to clone. Clones share the connection pool, the current auth, and
/// the filled credentials.
///
/// # Authentication
///
/// Each request is first sent with the current [`Auth`], which starts as the
/// value passed to [`Client::new`]. Without a credential helper, a 401 is
/// not retried.
///
/// With a helper attached by [`Client::with_credential_helper`], each 401
/// rejects the credentials just sent, fills new ones, and retries. That
/// happens up to three times, plus one uncounted send when the request
/// started without auth. Running out gives
/// [`ApiError::AuthAttemptsExceeded`], and a fill that finds nothing gives
/// [`ApiError::CredentialsNotFound`]. A success approves the credentials.
/// After that, each request fills from the helper again before sending.
#[derive(Clone)]
pub struct Client {
    pub(crate) endpoint: Url,
    pub(crate) http: reqwest::Client,
    pub(crate) auth: Arc<Mutex<Auth>>,
    pub(crate) credentials: Option<Arc<dyn Helper>>,
    /// The last filled credentials and the query they were filled for.
    pub(crate) filled: Arc<Mutex<Option<(Query, Credentials)>>>,
    /// Whether credential queries include the URL path
    /// (`credential.useHttpPath`).
    pub(crate) use_http_path: bool,
    /// URL for credential queries and the credentials-not-found error.
    ///
    /// `None` means the endpoint.
    pub(crate) cred_url: Option<Url>,
    /// Resolver for SSH remotes, asked once per API call.
    pub(crate) ssh_resolver: Option<SharedSshResolver>,
    /// Extra headers for each request, looked up by URL.
    pub(crate) extra_headers: Option<HeaderSource>,
    /// Whether to leave authenticate headers out of credential fills
    /// (`credential.<url>.skipwwwauth`).
    pub(crate) skip_wwwauth: bool,
    /// Whether the endpoint is known to want Basic auth.
    pub(crate) basic_access: bool,
    /// How many times a batch request that fails to connect is sent again.
    pub(crate) batch_retries: u32,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("endpoint", &self.endpoint)
            .field("auth", &self.auth)
            .field("has_credential_helper", &self.credentials.is_some())
            .finish()
    }
}

impl Client {
    /// Build a client for an LFS endpoint.
    ///
    /// `endpoint` is the LFS server URL, such as
    /// `https://git-server.com/foo/bar.git/info/lfs`. Request paths like
    /// `objects/batch` and `locks` are joined onto it.
    pub fn new(endpoint: Url, auth: Auth) -> Self {
        Self::new_with_http_client(endpoint, auth, crate::redirect::http_client())
    }

    /// Like [`new`](Self::new), but with a caller-supplied `reqwest::Client`.
    ///
    /// Use it to share a connection pool or to set timeouts, proxies, or
    /// default headers. The client must not follow redirects itself: build
    /// it with `redirect::Policy::none()`, as [`http_client`](crate::http_client)
    /// does, so this client can follow them with upstream's rules.
    pub fn new_with_http_client(endpoint: Url, auth: Auth, http: reqwest::Client) -> Self {
        Self {
            endpoint,
            http,
            auth: Arc::new(Mutex::new(auth)),
            credentials: None,
            filled: Arc::new(Mutex::new(None)),
            use_http_path: false,
            cred_url: None,
            ssh_resolver: None,
            extra_headers: None,
            skip_wwwauth: false,
            basic_access: false,
            batch_retries: 8,
        }
    }

    /// Add headers to each request, looked up for the request's URL.
    ///
    /// The CLI passes the `http.extraHeader` settings. The headers also
    /// appear in the `GIT_CURL_VERBOSE` dump.
    #[must_use]
    pub fn with_extra_headers(mut self, source: HeaderSource) -> Self {
        self.extra_headers = Some(source);
        self
    }

    /// The extra headers for a request to `url`.
    pub(crate) fn extra_headers_for(&self, url: &str) -> Vec<(String, String)> {
        self.extra_headers
            .as_ref()
            .map(|source| source(url))
            .unwrap_or_default()
    }

    /// Attach an SSH auth resolver.
    ///
    /// Use it when the endpoint is reached over SSH. The resolver runs once
    /// per API call. A non-empty `href` replaces the endpoint for that call,
    /// and the returned headers are added to the request.
    #[must_use]
    pub fn with_ssh_resolver(mut self, resolver: SharedSshResolver) -> Self {
        self.ssh_resolver = Some(resolver);
        self
    }

    /// Set the URL for credential queries and the
    /// `Git credentials for <url> not found` error.
    ///
    /// Pass the git remote URL when it has the same scheme and host as the
    /// endpoint, so prompts name the repository. Otherwise the endpoint is
    /// used.
    #[must_use]
    pub fn with_cred_url(mut self, url: Url) -> Self {
        self.cred_url = Some(url);
        self
    }

    /// Attach a credential helper.
    ///
    /// On a 401, the client fills credentials from it and retries. See
    /// [`Client`] for the details.
    #[must_use]
    pub fn with_credential_helper(mut self, helper: Arc<dyn Helper>) -> Self {
        self.credentials = Some(helper);
        self
    }

    /// Set `credential.useHttpPath`.
    ///
    /// When `true`, credential queries include the URL path, so a helper can
    /// tell repositories apart. The default `false` sends only protocol and
    /// host, like git.
    #[must_use]
    pub fn with_use_http_path(mut self, on: bool) -> Self {
        self.use_http_path = on;
        self
    }

    /// Set `credential.<url>.skipwwwauth`.
    ///
    /// When `true`, the `LFS-Authenticate` and `WWW-Authenticate` headers of
    /// a 401 are not passed to the next fill as `wwwauth[]`.
    #[must_use]
    pub fn with_skip_wwwauth(mut self, on: bool) -> Self {
        self.skip_wwwauth = on;
        self
    }

    /// Say that the endpoint is known to want Basic auth.
    ///
    /// An earlier run records that in `lfs.<url>.access`. When `true`, the helpers are asked for credentials before the first
    /// request, which saves the round trip of a 401. If they have none,
    /// the request goes out without.
    #[must_use]
    pub fn with_basic_access(mut self, on: bool) -> Self {
        self.basic_access = on;
        self
    }

    /// Set how many times a batch request that fails to connect is sent
    /// again, as for upstream's `lfs.transfer.maxRetries`.
    ///
    /// The default is 8. Other requests aren't sent again, also as in
    /// upstream.
    #[must_use]
    pub fn with_batch_retries(mut self, retries: u32) -> Self {
        self.batch_retries = retries;
        self
    }

    /// The endpoint URL this client was built with.
    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// Whether the current auth is HTTP Basic.
    ///
    /// Callers check this after a request to decide whether to persist
    /// `lfs.<url>.access = basic`.
    pub fn used_basic_auth(&self) -> bool {
        matches!(*self.auth.lock().unwrap(), Auth::Basic { .. })
    }

    /// Join `path` onto `base`, treating `base` as a directory.
    pub(crate) fn join(base: &Url, path: &str) -> Result<Url, ApiError> {
        let mut base = base.clone();
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        Ok(base.join(path)?)
    }

    /// Resolve SSH auth for `operation`.
    ///
    /// Returns the base URL for the call (the `href` override or the
    /// endpoint) and the headers to add. Without a resolver, returns the
    /// endpoint and no headers.
    ///
    /// The resolver may run `ssh`, so it's called on a blocking thread.
    pub(crate) async fn resolve_ssh(
        &self,
        operation: Operation,
    ) -> Result<(Url, SshAuth), ApiError> {
        let Some(resolver) = self.ssh_resolver.clone() else {
            return Ok((self.endpoint.clone(), SshAuth::default()));
        };
        let auth = tokio::task::spawn_blocking(move || resolver.resolve(operation))
            .await
            .map_err(|source| ApiError::Task {
                what: "ssh resolver",
                source,
            })??;
        let base = if auth.href.is_empty() {
            self.endpoint.clone()
        } else {
            if auth.href.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(ApiError::ControlCharacterInHref { href: auth.href });
            }
            let mut u = Url::parse(&auth.href).map_err(|source| ApiError::InvalidHref {
                href: auth.href.clone(),
                source,
            })?;
            // Collapse repeated slashes in the path. The `lfs-ssh-echo`
            // test server returns hrefs like
            // `http://host:port//repo.git/info/lfs`, because the path
            // passed to `git-lfs-authenticate` starts with a slash. Go's
            // `http.ServeMux` answers those with a 301 to the cleaned
            // path. Cleaning it first saves that round trip.
            let path = u.path().to_owned();
            let cleaned = collapse_slashes(&path);
            if cleaned != path {
                u.set_path(&cleaned);
            }
            u
        };
        Ok((base, auth))
    }

    /// Build a request with the `Accept` header and the current auth, then
    /// add `ssh.header`.
    ///
    /// An SSH `Authorization` header replaces the current auth, as in
    /// upstream. Pass `&SshAuth::default()` for non-SSH calls.
    pub(crate) fn request_with_headers(
        &self,
        method: Method,
        url: Url,
        ssh: &SshAuth,
    ) -> RequestBuilder {
        let auth = self.auth.lock().unwrap().clone();
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(LFS_MEDIA_TYPE));
        // Like Go's HTTP client, which upstream uses. A gzipped response
        // is decompressed in `body_bytes`.
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let extra = self.extra_headers_for(url.as_str());
        let mut req = self.http.request(method, url).headers(headers);
        // A header that can't be sent fails the request when it's built,
        // as in upstream.
        for (k, v) in extra {
            req = req.header(k, v);
        }
        if !ssh.has_authorization() {
            req = auth.apply(req);
        }
        for (k, v) in &ssh.header {
            req = req.header(k, v);
        }
        req
    }

    /// The credential query for this client.
    ///
    /// Built from the credential URL, without the path unless
    /// `use_http_path` is set.
    fn cred_query(&self) -> Query {
        let url = self.cred_url.as_ref().unwrap_or(&self.endpoint);
        let q = Query::from_url(url);
        if self.use_http_path {
            q
        } else {
            q.without_path()
        }
    }

    /// What a fill sends besides the query: the capabilities this client
    /// can act on, and the username in the credential URL, if any, to get
    /// that user's password.
    fn fill_context(&self, wwwauth: Vec<String>, state: Vec<String>) -> FillContext {
        let username = self
            .cred_url
            .as_ref()
            .map(|url| url.username().to_owned())
            .filter(|username| !username.is_empty());
        let mut context = FillContext::default();
        context.wwwauth = wwwauth;
        context.state = state;
        context.capabilities = vec!["authtype".to_owned(), "state".to_owned()];
        context.username = username;
        context
    }

    /// The credential URL as shown in errors, without any password.
    fn cred_url_string(&self) -> String {
        let mut url = self.cred_url.as_ref().unwrap_or(&self.endpoint).clone();
        let _ = url.set_password(None);
        url.to_string()
    }

    /// POST a JSON body and decode the JSON response, with the auth retry
    /// loop.
    ///
    /// `op` is the `git-lfs-authenticate` operation for SSH remotes. A
    /// request that fails to connect is sent again, up to `retries` times.
    pub(crate) async fn post_json<B, R>(
        &self,
        path: &str,
        body: &B,
        op: Operation,
        retries: u32,
    ) -> Result<R, ApiError>
    where
        B: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let (base, ssh) = self.resolve_ssh(op).await?;
        let url = Self::join(&base, path)?;
        let body_bytes = serde_json::to_vec(body).map_err(|e| ApiError::Encode {
            what: "body",
            source: e.into(),
        })?;
        // Upstream's GIT_CURL_VERBOSE dump includes request bodies, and
        // shell tests grep them (t-batch-transfer test 2 checks the object
        // order in an upload batch). reqwest prints nothing, so write the
        // dump ourselves.
        if log::log_enabled!(target: CURL_LOG_TARGET, log::Level::Trace) {
            use std::fmt::Write as _;
            let mut err = String::new();
            let _ = writeln!(err, "> POST {url}");
            let _ = writeln!(err, "> Content-Type: {LFS_MEDIA_TYPE}");
            let _ = writeln!(err, "> Accept-Encoding: gzip");
            // `t-extra-header.sh` greps for lines like `> X-Foo: bar`.
            for (name, value) in self.extra_headers_for(url.as_str()) {
                let _ = writeln!(err, "> {}", verbose_header_line(&name, &value));
            }
            // The retry loop prints the `Authorization` line, once per
            // attempt.
            let _ = writeln!(err);
            err.push_str(&String::from_utf8_lossy(&body_bytes));
            log::trace!(target: CURL_LOG_TARGET, "{err}");
        }
        self.send_with_auth_retry(
            Method::POST,
            ssh.has_authorization(),
            || {
                self.request_with_headers(Method::POST, url.clone(), &ssh)
                    .header(CONTENT_TYPE, LFS_MEDIA_TYPE)
                    .body(body_bytes.clone())
            },
            retries,
        )
        .await
    }

    /// GET and decode a JSON response, with the auth retry loop.
    ///
    /// `query` becomes the URL query string. `op` is the
    /// `git-lfs-authenticate` operation for SSH remotes.
    pub(crate) async fn get_json<Q, R>(
        &self,
        path: &str,
        query: &Q,
        op: Operation,
    ) -> Result<R, ApiError>
    where
        Q: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let (base, ssh) = self.resolve_ssh(op).await?;
        let url = Self::join(&base, path)?;
        // Serialize once, so retries don't run the serializer again.
        let qs = serde_urlencoded::to_string(query).map_err(|e| ApiError::Encode {
            what: "query",
            source: e.into(),
        })?;
        self.send_with_auth_retry(
            Method::GET,
            ssh.has_authorization(),
            || {
                let mut u = url.clone();
                if !qs.is_empty() {
                    u.set_query(Some(&qs));
                }
                self.request_with_headers(Method::GET, u, &ssh)
            },
            0,
        )
        .await
    }

    /// Send a request through the auth retry loop and return the raw
    /// response.
    ///
    /// For callers with their own status handling, such as the 409 from
    /// lock creation. `build` makes a fresh request for each attempt.
    ///
    /// Returns the response on success, on any status other than 401, and
    /// on a 401 when no helper is attached. Matches upstream's `DoWithAuth`
    /// in `lfsapi/auth.go`, including the
    /// `api: too many authentication attempts` trace line.
    ///
    /// With `own_auth`, the request has an `Authorization` header from
    /// `git-lfs-authenticate`. The helpers aren't asked, and a 401 is
    /// returned as is.
    pub(crate) async fn send_with_auth_retry_response<F>(
        &self,
        own_auth: bool,
        build: F,
    ) -> Result<Response, ApiError>
    where
        F: Fn() -> RequestBuilder,
    {
        self.send_with_retries(own_auth, build, 0).await
    }

    /// Like [`send_with_auth_retry_response`](Self::send_with_auth_retry_response),
    /// but a request that fails to connect is sent again, up to `retries`
    /// times.
    async fn send_with_retries<F>(
        &self,
        own_auth: bool,
        build: F,
        retries: u32,
    ) -> Result<Response, ApiError>
    where
        F: Fn() -> RequestBuilder,
    {
        if own_auth {
            return send_with_redirects(&self.http, build().build()?, retries).await;
        }
        // After a successful fill, ask the helpers again before each
        // request, as upstream's `setRequestAuth` does for an endpoint with
        // basic access. The caching helper answers without running
        // `git credential`, but netrc traces each fill, and the netrc tests
        // in `t-credentials.sh` count those traces.
        let filled_already = self.filled.lock().unwrap().is_some();
        if filled_already && let Some(helper) = self.credentials.clone() {
            let query = self.cred_query();
            let ctx = self.fill_context(Vec::new(), Vec::new());
            if let Ok(Some(c)) =
                tokio::task::spawn_blocking(move || helper.fill_with_context(&query, &ctx))
                    .await
                    .unwrap_or(Ok(None))
            {
                *self.auth.lock().unwrap() = Auth::from(&c);
                *self.filled.lock().unwrap() = Some((self.cred_query(), c));
            }
        }

        // With basic access, ask for credentials before the first request,
        // as upstream's `getCreds` does.
        let anonymous = matches!(*self.auth.lock().unwrap(), Auth::None);
        // An `Authorization` header from `http.extraHeader` is the
        // request's auth already.
        let has_auth_header = || {
            build().build().is_ok_and(|request| {
                request
                    .headers()
                    .contains_key(reqwest::header::AUTHORIZATION)
            })
        };
        if self.basic_access
            && anonymous
            && !filled_already
            && !has_auth_header()
            && let Some(helper) = self.credentials.clone()
        {
            let query = self.cred_query();
            let ctx = self.fill_context(Vec::new(), Vec::new());
            let cred_url = self.cred_url_string();
            let filled = fill_for_endpoint(helper, query.clone(), &cred_url, ctx).await;
            if let Ok(Some(creds)) = filled {
                *self.auth.lock().unwrap() = Auth::from(&creds);
                *self.filled.lock().unwrap() = Some((query, creds));
            }
        }

        // A request that starts without auth gets one extra send, as
        // upstream's `DoWithAuth` does for `NoneAccess`.
        let starts_anonymous = matches!(*self.auth.lock().unwrap(), Auth::None);
        let max = if starts_anonymous {
            MAX_AUTH_ATTEMPTS + 1
        } else {
            MAX_AUTH_ATTEMPTS
        };

        // Authenticate headers from the latest 401 that had any, passed to
        // the next fill as `wwwauth[]`.
        let mut wwwauth: Vec<String> = Vec::new();
        // `state[]` from the last fill, passed back so a multistage helper
        // can continue its handshake.
        let mut state: Vec<String> = Vec::new();

        for attempt in 0..max {
            if let Some(line) = self.auth.lock().unwrap().verbose_line() {
                log::trace!(target: CURL_LOG_TARGET, "> {line}");
            }
            // With credentials for the endpoint, a redirect to another
            // origin gets that origin's, as upstream's `getCreds` does.
            let redirect_filled = Arc::new(Mutex::new(Vec::new()));
            let authenticated = !matches!(*self.auth.lock().unwrap(), Auth::None);
            let resp = match self.credentials.clone() {
                Some(helper) if authenticated => {
                    let authorize = redirect_authorizer(
                        helper,
                        self.use_http_path,
                        self.fill_context(Vec::new(), Vec::new()),
                        redirect_filled.clone(),
                    );
                    send_with_redirects_authorized(&self.http, build().build()?, retries, authorize)
                        .await?
                }
                _ => send_with_redirects(&self.http, build().build()?, retries).await?,
            };
            let redirect_filled = std::mem::take(&mut *redirect_filled.lock().unwrap());
            let status = resp.status();

            if status.is_success() {
                self.approve_filled().await;
                self.settle_redirect_fills(redirect_filled, true).await;
                return Ok(resp);
            }
            if status.as_u16() != 401 {
                return Ok(resp);
            }
            self.settle_redirect_fills(redirect_filled, false).await;

            let Some(helper) = self.credentials.clone() else {
                return Ok(resp);
            };
            // The request's own `Authorization`, from `http.extraHeader`,
            // was refused. Like upstream, return the 401: credentials
            // from a helper would go out next to that header.
            if matches!(*self.auth.lock().unwrap(), Auth::None) && has_auth_header() {
                return Ok(resp);
            }

            // Pass on every challenge and let the helper pick a scheme it
            // supports. `LFS-Authenticate` comes before `WWW-Authenticate`,
            // as in upstream's `authenticateHeaders`.
            if !self.skip_wwwauth {
                let mut new_wwwauth: Vec<String> = Vec::new();
                for hname in ["lfs-authenticate", "www-authenticate"] {
                    for v in resp.headers().get_all(hname) {
                        if let Ok(s) = v.to_str() {
                            new_wwwauth.push(s.to_owned());
                        }
                    }
                }
                if !new_wwwauth.is_empty() {
                    wwwauth = new_wwwauth;
                }
            }
            drop(resp);

            // Multistage credentials are mid-handshake, not wrong, so
            // upstream's `DoWithAuth` doesn't reject them. Their state goes
            // to the next fill.
            let (was_multistage, prev_state) = {
                let filled = self.filled.lock().unwrap();
                filled.as_ref().map_or((false, Vec::new()), |(_, c)| {
                    (c.multistage, c.state.clone())
                })
            };
            if !prev_state.is_empty() {
                state = prev_state;
            }

            // Rejecting clears the cached entry and makes netrc skip its
            // entry, so the next fill moves on to the next helper.
            // Multistage credentials are dropped without telling the
            // helpers.
            if was_multistage {
                *self.filled.lock().unwrap() = None;
                *self.auth.lock().unwrap() = Auth::None;
            } else {
                self.reject_filled().await;
            }

            // Out of attempts.
            if attempt + 1 >= max {
                log::trace!("api: too many authentication attempts");
                return Err(ApiError::AuthAttemptsExceeded);
            }

            let query = self.cred_query();
            let cred_url_str = self.cred_url_string();
            let ctx = self.fill_context(wwwauth.clone(), state.clone());
            let creds =
                match fill_for_endpoint(helper.clone(), query.clone(), &cred_url_str, ctx).await? {
                    Some(c) => c,
                    // Upstream's not-found error lets callers tell missing
                    // credentials from a plain 401.
                    None => {
                        return Err(ApiError::CredentialsNotFound {
                            url: cred_url_str,
                            source: None,
                        });
                    }
                };
            *self.auth.lock().unwrap() = Auth::from(&creds);
            *self.filled.lock().unwrap() = Some((query, creds));
        }

        unreachable!("the loop returns or errors before exhausting max attempts")
    }

    /// Like [`send_with_auth_retry_response`], but decodes the JSON body.
    ///
    /// [`send_with_auth_retry_response`]: Self::send_with_auth_retry_response
    async fn send_with_auth_retry<F, R>(
        &self,
        method: Method,
        own_auth: bool,
        build: F,
        retries: u32,
    ) -> Result<R, ApiError>
    where
        F: Fn() -> RequestBuilder,
        R: DeserializeOwned,
    {
        let resp = self.send_with_retries(own_auth, build, retries).await?;
        decode::<R>(&method, resp).await
    }

    /// Approve the filled credentials, if any.
    async fn approve_filled(&self) {
        let snapshot = self.filled.lock().unwrap().clone();
        if let (Some(helper), Some((query, creds))) = (self.credentials.clone(), snapshot) {
            // Failing to store the credentials shouldn't fail the API call.
            let _ = tokio::task::spawn_blocking(move || helper.approve(&query, &creds)).await;
        }
    }

    /// Approve or reject the credentials filled for redirects, as the
    /// response to the redirected request says.
    async fn settle_redirect_fills(&self, filled: Vec<(Query, Credentials)>, approve: bool) {
        let Some(helper) = self.credentials.clone() else {
            return;
        };
        if filled.is_empty() {
            return;
        }
        let _ = tokio::task::spawn_blocking(move || {
            for (query, creds) in &filled {
                let _ = if approve {
                    helper.approve(query, creds)
                } else {
                    helper.reject(query, creds)
                };
            }
        })
        .await;
    }

    /// Reject the filled credentials, if any, and fall back to no auth.
    async fn reject_filled(&self) {
        let snapshot = self.filled.lock().unwrap().take();
        if let (Some(helper), Some((query, creds))) = (self.credentials.clone(), snapshot) {
            let _ = tokio::task::spawn_blocking(move || helper.reject(&query, &creds)).await;
            *self.auth.lock().unwrap() = Auth::None;
        }
    }
}

/// The callback that fills credentials for a URL a request is redirected
/// to, on another origin than the endpoint, and adds each fill to `filled`.
fn redirect_authorizer(
    helper: Arc<dyn Helper>,
    use_http_path: bool,
    ctx: FillContext,
    filled: Arc<Mutex<Vec<(Query, Credentials)>>>,
) -> impl FnMut(Url) -> Authorization + Send {
    move |url| {
        let (helper, ctx, filled) = (helper.clone(), ctx.clone(), filled.clone());
        Box::pin(async move {
            let query = Query::from_url(&url);
            let query = if use_http_path {
                query
            } else {
                query.without_path()
            };
            let fill_query = query.clone();
            let creds =
                tokio::task::spawn_blocking(move || helper.fill_with_context(&fill_query, &ctx))
                    .await
                    .ok()?
                    .ok()??;
            let mut value = HeaderValue::try_from(Auth::from(&creds).header_value()?).ok()?;
            value.set_sensitive(true);
            filled.lock().unwrap().push((query, creds));
            Some(value)
        })
    }
}

/// Collapse each run of slashes in a URL path to one slash.
fn collapse_slashes(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c != '/' || !out.ends_with('/') {
            out.push(c);
        }
    }
    out
}

/// Convert an HTTP response into either a typed body or an [`ApiError`].
///
/// `method` is the request's method, for the parse error message.
pub(crate) async fn decode<R: DeserializeOwned>(
    method: &Method,
    resp: Response,
) -> Result<R, ApiError> {
    let status = resp.status();
    if status.is_success() {
        let url = resp.url().to_string();
        let bytes = body_bytes(resp)
            .await
            .map_err(|e| ApiError::ResponseParse {
                method: method.to_string(),
                url: url.clone(),
                source: ResponseError::Read(e),
            })?;
        return serde_json::from_slice(&bytes).map_err(|e| ApiError::ResponseParse {
            method: method.to_string(),
            url,
            source: ResponseError::Json(e),
        });
    }

    Err(status_error(resp).await)
}

/// The [`ApiError::Status`] for a response that isn't a success, with the
/// server's error body, `LFS-Authenticate`, and `Retry-After`.
pub(crate) async fn status_error(resp: Response) -> ApiError {
    let status = resp.status();
    let lfs_authenticate = resp
        .headers()
        .get("LFS-Authenticate")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::error::parse_retry_after);
    let request_url = resp.url().to_string();
    let bytes = body_bytes(resp).await.unwrap_or_default();

    ApiError::Status {
        status: status.as_u16(),
        url: Some(request_url),
        lfs_authenticate,
        body: serde_json::from_slice(&bytes).ok(),
        retry_after,
    }
}

/// Read the body of `resp`, decompressing it if it's gzipped.
///
/// A decompressed body gets a trace line, as in upstream.
pub(crate) async fn body_bytes(resp: Response) -> std::io::Result<Vec<u8>> {
    let gzipped = resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
    let bytes = resp.bytes().await.map_err(std::io::Error::other)?;
    if !gzipped {
        return Ok(bytes.to_vec());
    }
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut out)?;
    log::trace!("http: decompressed gzipped response");
    Ok(out)
}

/// Fill credentials on a blocking thread, since a helper may run
/// `git credential`.
///
/// A helper error becomes [`ApiError::CredentialsNotFound`] for `endpoint`
/// with the error as its detail, as in upstream's `FillCreds`.
async fn fill_for_endpoint(
    helper: Arc<dyn Helper>,
    query: Query,
    endpoint: &str,
    ctx: FillContext,
) -> Result<Option<Credentials>, ApiError> {
    let endpoint_str = endpoint.to_owned();
    tokio::task::spawn_blocking(move || helper.fill_with_context(&query, &ctx))
        .await
        .map_err(|source| ApiError::Task {
            what: "credential helper",
            source,
        })?
        .map_err(|e| ApiError::CredentialsNotFound {
            url: endpoint_str,
            source: Some(e),
        })
}
