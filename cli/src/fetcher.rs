//! Builds the API client, credential helpers, and transfer backend.
//!
//! [`LfsFetcher`] owns a tokio runtime and a [`Transfer`], and gives the
//! sync commands blocking methods for downloads, uploads, and one-off batch
//! requests. The smudge filter, fetch, pull, push, prune, and checkout all
//! go through it. [`build_api_client`] builds the same API client for the
//! locking commands.
//!
//! Building an [`LfsFetcher`] only fails if the runtime can't be built. If
//! the endpoint can't be resolved, the error is kept and returned by the
//! first method that needs it, so smudging an object that's already in the
//! store works without an endpoint.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use git_lfs_api::{
    Auth, BatchResponse, Client as ApiClient, ObjectSpec, Operation, Ref, SharedSshResolver,
    SshAuth, SshResolver,
};
use git_lfs_creds::{
    AskpassHelper, CachingHelper, GitCredentialHelper, Helper, HelperChain, NetrcCredentialHelper,
    SshAuthClient, SshAuthError, SshProgram, SshVariant,
};
use git_lfs_filter::FetchError;
use git_lfs_git::endpoint::SshInfo;
use git_lfs_git::{Config, ConfigScope};
use git_lfs_pointer::{Oid, Pointer};
use git_lfs_store::Store;
use git_lfs_transfer::backend::{HttpTransport, SshBackend};
use git_lfs_transfer::sshtransfer::connection::{ConnectionError, Metadata as PoolMetadata};
use git_lfs_transfer::sshtransfer::pool::{Pool, PoolConfig};
use git_lfs_transfer::{CustomAdapter, HttpClients, Report, Transfer, TransferConfig};
use tokio::runtime::Runtime;

use crate::http_client::ClientError;

/// Why an [`LfsFetcher`] couldn't be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FetcherError {
    /// The runtime for transfers couldn't start.
    #[error("can't start the transfer runtime")]
    Runtime(#[source] std::io::Error),
    /// The ref to send with requests couldn't be read.
    #[error(transparent)]
    Ref(#[from] git_lfs_git::Error),
}

/// Owns the tokio runtime and the configured [`Transfer`].
///
/// Commands build one per run. The filter-process loop calls
/// [`fetch`](Self::fetch) on the same fetcher for every missing object.
pub struct LfsFetcher {
    /// Shared with the lock client for the lock check.
    runtime: Arc<Runtime>,
    transfer: Result<Transfer, SetupError>,
    /// The API client, kept for [`api_client`](Self::api_client), the lock
    /// check, and [`persist_access_mode`](Self::persist_access_mode).
    api: Result<ApiClient, SetupError>,
    /// Ref sent with every batch request.
    ///
    /// Defaults to the current branch's `branch.<name>.merge`, else the
    /// branch itself. Servers that scope objects by branch reject requests
    /// without it.
    refspec: Option<Ref>,
    /// Where `lfs.<url>.access` is read and written.
    repo: git_lfs_git::Repo,
    /// The pure-SSH pools, shared with the lock check. `None` for an HTTP
    /// endpoint.
    ssh_pools: Option<Arc<SshPools>>,
    /// Whether a standalone transfer agent moves the objects, so there's
    /// no LFS server to check locks with.
    standalone: bool,
    /// File names for objects, by OID, for the `GIT_LFS_PROGRESS` log.
    progress_names: Mutex<HashMap<Oid, String>>,
}

/// An object [`LfsFetcher::fetch`] couldn't download.
#[derive(Debug, thiserror::Error)]
#[error("download failed for {oid}")]
pub struct DownloadFailed {
    oid: Oid,
    #[source]
    source: git_lfs_transfer::TransferError,
}

impl LfsFetcher {
    /// Build a fetcher for the default remote.
    ///
    /// Only fails if the runtime can't be built. An endpoint error is
    /// returned later, by the first method that needs the endpoint.
    pub fn from_repo(repo: &git_lfs_git::Repo, store: &Store) -> Result<Self, FetcherError> {
        Self::from_repo_with_remote(repo, store, None, Operation::Download)
    }

    /// Build a fetcher for the `operation` endpoint of `remote`.
    ///
    /// push and pre-push pass the remote being pushed to and
    /// [`Upload`](Operation::Upload), so its push endpoint is used.
    pub fn from_repo_with_remote(
        repo: &git_lfs_git::Repo,
        store: &Store,
        remote: Option<&str>,
        operation: Operation,
    ) -> Result<Self, FetcherError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(Arc::new)
            .map_err(FetcherError::Runtime)?;
        let endpoint_info = git_lfs_git::endpoint::resolve_endpoint_for(repo, remote, operation);
        let endpoint_url = endpoint_info.as_ref().ok().map(|i| i.url.clone());
        // The API client takes its `http.*` settings from the endpoint URL.
        // For an SSH endpoint that's the SSH URL, so only the global
        // settings match. Transfers look them up for each action URL.
        let clients = Arc::new(crate::http_client::Clients::load(repo.config()));
        let http = endpoint_url
            .as_deref()
            .map(|u| clients.for_url(u))
            .unwrap_or_else(|| Ok(reqwest::Client::default()));
        let action_clients =
            HttpClients::per_url(move |url| clients.for_url(url).map_err(Into::into));
        let api = build_api_client_with(repo, remote, operation, http);
        let mut transfer_config = transfer_config_for(repo.config(), endpoint_url.as_deref());
        transfer_config.remote = match remote {
            Some(remote) => remote.to_owned(),
            None => default_remote(repo),
        };
        transfer_config.standalone = standalone_agent(
            repo.config(),
            endpoint_url.as_deref(),
            operation,
            &transfer_config.custom_adapters,
        );
        let standalone = transfer_config.standalone.is_some();
        transfer_config.action_auth = endpoint_url
            .as_deref()
            .and_then(|url| storage_auth(repo, url, remote, operation));

        // SSH endpoints pick a backend from `lfs.<url>.sshtransfer`.
        // `always` uses only pure SSH, `never` uses only HTTP with
        // git-lfs-authenticate, and anything else tries pure SSH and falls
        // back to HTTP, per direction, if the pool can't start (for example
        // when the server has no git-lfs-transfer). The SSH connection
        // starts on the first transfer, not here.
        let ssh_mode = endpoint_info
            .as_ref()
            .ok()
            .and_then(|info| info.ssh.as_ref().map(|ssh| (info.url.clone(), ssh.clone())))
            .map(|(url, ssh)| {
                let mode = match read_sshtransfer_for(repo.config(), &url).as_deref() {
                    Some("always") => SshMode::Always,
                    Some("never") => SshMode::Never,
                    _ => SshMode::Negotiate,
                };
                (ssh, mode)
            });
        let ssh_pools = ssh_mode
            .as_ref()
            .map(|(ssh, _)| Arc::new(SshPools::new(repo.config(), ssh.clone())));
        let transfer = match ssh_mode {
            Some((_, mode @ (SshMode::Always | SshMode::Negotiate))) => {
                let pools = ssh_pools.clone().expect("SSH endpoint has pools");
                let spawner = ssh_pool_spawner(pools, transfer_config.concurrency.max(1));
                // Without an API client there's no HTTP fallback, so a
                // pool that can't start is an error.
                let fallback = match (mode, api.clone()) {
                    (SshMode::Negotiate, Ok(api)) => {
                        Some(HttpTransport::new(api, action_clients.clone()))
                    }
                    _ => None,
                };
                Ok(Transfer::new_ssh(
                    SshBackend::new(spawner, fallback),
                    store.clone(),
                    transfer_config,
                ))
            }
            Some((_, SshMode::Never)) | None => api.clone().map(|c| {
                Transfer::new_with_http_clients(c, store.clone(), transfer_config, action_clients)
            }),
        };
        // An upload names the ref a push updates, as a lock does.
        let refspec = match operation {
            Operation::Upload => git_lfs_git::refs::push_refspec(repo, remote),
            Operation::Download => git_lfs_git::refs::current_refspec(repo),
        }?
        .map(Ref::new);
        Ok(Self {
            runtime,
            transfer,
            api,
            refspec,
            repo: repo.clone(),
            ssh_pools,
            standalone,
            progress_names: Mutex::new(HashMap::new()),
        })
    }

    /// Name the objects in the `GIT_LFS_PROGRESS` log by these paths,
    /// keyed by OID. Objects without one are named by their OID.
    pub fn set_progress_names<P: AsRef<Path>>(&self, names: &HashMap<Oid, P>) {
        let mut map = self.progress_names.lock().unwrap();
        for (oid, path) in names {
            map.insert(*oid, path.as_ref().to_string_lossy().into_owned());
        }
    }

    /// Run a transfer, writing its progress to the `GIT_LFS_PROGRESS` log
    /// as `event` lines, like upstream's meter.
    ///
    /// Ctrl-C cancels it while it runs.
    fn run_logged<F, Fut>(
        &self,
        transfer: &Transfer,
        event: &str,
        count: usize,
        run: F,
    ) -> Result<Report, FetchError>
    where
        F: FnOnce(Option<tokio::sync::mpsc::UnboundedSender<git_lfs_transfer::Event>>) -> Fut,
        Fut: std::future::Future<Output = Result<Report, git_lfs_transfer::TransferError>>,
    {
        let _running = crate::interrupt::running(transfer.cancel_handle());
        let Some(log) = git_lfs_filter::progress::ProgressLog::from_env() else {
            return Ok(self.runtime.block_on(run(None))?);
        };
        let names = self.progress_names.lock().unwrap().clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let consume = async move {
            use git_lfs_transfer::Event;
            // Each object's number, size, and the bytes last logged.
            let mut started: HashMap<Oid, (usize, u64, u64)> = HashMap::new();
            while let Some(e) = rx.recv().await {
                let name = |oid: Oid| names.get(&oid).cloned().unwrap_or_else(|| oid.to_string());
                match e {
                    Event::Started { oid, size } => {
                        let n = started.len() + 1;
                        started.insert(oid, (n, size, 0));
                    }
                    Event::Progress { oid, bytes_done } => {
                        if let Some((n, size, logged)) = started.get_mut(&oid) {
                            // A compressed body counts its compressed
                            // bytes, which can pass the size.
                            let done = bytes_done.min(*size);
                            log.line(event, *n, count, done, Some(*size), &name(oid));
                            *logged = done;
                        }
                    }
                    Event::Completed { oid } => {
                        if let Some((n, size, logged)) = started.get(&oid)
                            && logged != size
                        {
                            log.line(event, *n, count, *size, Some(*size), &name(oid));
                        }
                    }
                    // A failure, or a kind of event this log doesn't show.
                    _ => {}
                }
            }
        };
        let (report, ()) = self
            .runtime
            .block_on(async { tokio::join!(run(Some(tx)), consume) });
        Ok(report?)
    }

    /// Set `lfs.<url>.access = basic` in the local config if the API client
    /// used HTTP Basic auth.
    ///
    /// `git lfs env` shows the value. Does nothing if the endpoint didn't
    /// resolve, Basic auth wasn't used, or the value is already `basic`. A
    /// failed write is ignored.
    pub fn persist_access_mode(&self) {
        let Ok(api) = self.api.as_ref() else { return };
        if !api.used_basic_auth() {
            return;
        }
        let url = api.endpoint().as_str();
        let key = format!("lfs.{url}.access");
        if let Some(existing) = self.repo.config().get(&key)
            && existing.eq_ignore_ascii_case("basic")
        {
            return;
        }
        let _ = git_lfs_git::config::set(&self.repo, ConfigScope::Local, &key, "basic");
    }

    /// Replace the ref sent with batch and lock requests.
    ///
    /// pre-push sends the remote ref being pushed, from the hook's input,
    /// rather than the current branch.
    #[must_use]
    pub fn with_refspec(mut self, refspec: Option<String>) -> Self {
        self.refspec = refspec.map(Ref::new);
        self
    }

    /// Download the object for `pointer` into the store.
    ///
    /// The smudge filter, checkout, and the merge driver call this for
    /// objects missing from the store.
    pub fn fetch(&self, pointer: &Pointer) -> Result<(), FetchError> {
        let report = self.download_many(vec![ObjectSpec::new(pointer.oid, pointer.size)])?;
        if let Some((oid, source)) = report.failed.into_iter().next() {
            return Err(Box::new(DownloadFailed { oid, source }));
        }
        Ok(())
    }

    /// Download objects into the store.
    ///
    /// Fails if the endpoint didn't resolve or the transfer can't run.
    /// Per-object failures are in the returned [`Report`].
    pub fn download_many(&self, specs: Vec<ObjectSpec>) -> Result<Report, FetchError> {
        let transfer = self.transfer()?;
        let count = specs.len();
        self.run_logged(transfer, "download", count, |events| {
            transfer.download(specs, self.refspec.clone(), events)
        })
    }

    /// Upload objects to the endpoint.
    ///
    /// Objects the server already has come back without actions and count
    /// as uploaded without sending anything. Per-object failures are in the
    /// returned [`Report`].
    pub fn upload_many(&self, specs: Vec<ObjectSpec>) -> Result<Report, FetchError> {
        let transfer = self.transfer()?;
        let count = specs.len();
        self.run_logged(transfer, "upload", count, |events| {
            transfer.upload(specs, self.refspec.clone(), events)
        })
    }

    /// Run the lock check that push and pre-push do before uploading.
    ///
    /// The lock client follows `lfs.<url>.sshtransfer` like transfers do,
    /// so for an SSH endpoint the lock pool's master connection starts
    /// here, which `t-batch-transfer.sh` expects. The HTTP side reuses this
    /// fetcher's API client and its cached git-lfs-authenticate response,
    /// so ssh isn't run a second time (the same test counts those runs).
    pub fn preflight_verify_locks(
        &self,
        remote: Option<&str>,
        remote_label: &str,
        endpoint: &str,
    ) -> Result<crate::locks_verify::Outcome, crate::push::PushCommandError> {
        if self.standalone {
            return Ok(crate::locks_verify::Outcome::Skipped);
        }
        let api = self
            .api
            .as_ref()
            .map_err(|e| -> FetchError { Box::new(e.clone()) })
            .map_err(crate::push::PushCommandError::Fetch)?
            .clone();
        let client = crate::lock_client::build_lock_client_with_api(
            &self.repo,
            remote,
            self.runtime.clone(),
            api,
            self.ssh_pools.clone(),
        )
        .map_err(|e| crate::push::PushCommandError::Fetch(Box::new(e)))?;
        crate::locks_verify::run(
            &client,
            &self.repo,
            remote_label,
            endpoint,
            self.refspec.as_ref(),
        )
    }

    /// Return the OIDs the server already has, from one upload batch.
    ///
    /// The server says it has an object by returning it with neither
    /// actions nor an error. push uses this to tell objects missing only
    /// locally from objects missing on both sides.
    pub fn check_server_has(&self, specs: Vec<ObjectSpec>) -> Result<HashSet<Oid>, FetchError> {
        // A standalone agent has no server to ask, so nothing counts.
        if specs.is_empty() || self.standalone {
            return Ok(HashSet::new());
        }
        let resp = self.batch(Operation::Upload, specs)?;
        Ok(resp
            .objects
            .into_iter()
            .filter(|o| o.actions.is_none() && o.error.is_none())
            .flat_map(|o| o.oid)
            .collect())
    }

    /// Return the OIDs the server can serve, from one download batch.
    ///
    /// An object counts if it comes back with actions and no error. The
    /// action URLs aren't used. `prune --verify-remote` uses this before
    /// deleting objects.
    pub fn check_server_can_download(
        &self,
        specs: Vec<ObjectSpec>,
    ) -> Result<HashSet<Oid>, FetchError> {
        // A standalone agent has no server to ask, so nothing counts.
        if specs.is_empty() || self.standalone {
            return Ok(HashSet::new());
        }
        let resp = self.batch(Operation::Download, specs)?;
        Ok(resp
            .objects
            .into_iter()
            .filter(|o| o.actions.is_some() && o.error.is_none())
            .flat_map(|o| o.oid)
            .collect())
    }

    /// Send one batch request for `specs` and return the server's
    /// response, without transferring anything.
    pub fn batch(
        &self,
        op: Operation,
        specs: Vec<ObjectSpec>,
    ) -> Result<BatchResponse, FetchError> {
        let transfer = self.transfer()?;
        let _running = crate::interrupt::running(transfer.cancel_handle());
        self.runtime
            .block_on(transfer.batch(op, specs, self.refspec.clone()))
            .map_err(|e| -> FetchError { Box::new(e) })
    }

    fn transfer(&self) -> Result<&Transfer, FetchError> {
        self.transfer
            .as_ref()
            .map_err(|e| -> FetchError { Box::new(e.clone()) })
    }
}

/// Why the API client, and with it the transfer, couldn't be set up.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum SetupError {
    /// The HTTP client for the endpoint couldn't be built.
    #[error("can't set up the HTTP client")]
    Client(#[from] ClientError),
    /// The LFS endpoint couldn't be worked out.
    #[error("can't find the LFS endpoint")]
    Endpoint(#[source] Arc<git_lfs_git::endpoint::EndpointError>),
    /// The LFS endpoint isn't a URL requests can go to.
    #[error("invalid LFS endpoint {url:?}")]
    InvalidEndpoint {
        url: String,
        #[source]
        source: Arc<dyn std::error::Error + Send + Sync>,
    },
    /// The remote for locks couldn't be read from the config.
    #[error("can't find the remote to lock on")]
    LockRemote(#[source] git_lfs_git::Error),
}

impl SetupError {
    pub(crate) fn endpoint(e: git_lfs_git::endpoint::EndpointError) -> Self {
        Self::Endpoint(Arc::new(e))
    }
}

/// Build an [`ApiClient`] for the lock API of `remote`, with credential
/// helpers and, for SSH endpoints, git-lfs-authenticate.
///
/// The lock API uses the upload endpoint, as in upstream. The locking
/// commands and the lockable hooks use this. [`LfsFetcher`] builds the same
/// client.
pub fn build_api_client(
    repo: &git_lfs_git::Repo,
    remote: Option<&str>,
) -> Result<ApiClient, SetupError> {
    let endpoint = git_lfs_git::endpoint::resolve_endpoint_for(repo, remote, Operation::Upload)
        .map_err(SetupError::endpoint)?;
    let http = crate::http_client::build(repo.config(), &endpoint.url);
    build_api_client_with(repo, remote, Operation::Upload, http)
}

fn build_api_client_with(
    repo: &git_lfs_git::Repo,
    remote: Option<&str>,
    operation: Operation,
    http: Result<reqwest::Client, ClientError>,
) -> Result<ApiClient, SetupError> {
    let info = git_lfs_git::endpoint::resolve_endpoint_for(repo, remote, operation)
        .map_err(SetupError::endpoint)?;
    let http = http?;
    // An SSH endpoint gets its HTTPS form as the base URL. The href from
    // git-lfs-authenticate replaces it on each request.
    let invalid = |source: Arc<dyn std::error::Error + Send + Sync>| SetupError::InvalidEndpoint {
        url: info.url.clone(),
        source,
    };
    let endpoint = http_compatible_endpoint(&info.url).map_err(|e| invalid(Arc::new(e)))?;
    let mut url = url::Url::parse(&endpoint).map_err(|e| invalid(Arc::new(e)))?;
    // What follows is upstream's `getCredURLForAPI`. A username and
    // password in the endpoint URL become the initial auth, so the first
    // request doesn't have to get a 401 first. A username alone doesn't:
    // it's sent with the credential query, to get that user's password.
    let endpoint_with_user = url.clone();
    let mut initial_auth = take_url_basic_auth(&mut url);
    // Requests go out without the username, which would otherwise be
    // sent as Basic auth with an empty password.
    let _ = url.set_username("");
    // Credential queries use the Git remote's URL when it has the same
    // scheme, host, and port as the endpoint, else the endpoint. The
    // remote is the one named or the default one. The API client uses
    // this URL in prompts and the credentials-not-found error too.
    let mut resolved_cred_url = None;
    if matches!(initial_auth, Auth::None) {
        let mut git_url = git_remote_url(repo, remote, operation)
            .filter(|gu| crate::action_auth::same_origin(gu, &url));
        if let Some(gu) = git_url.as_mut() {
            initial_auth = take_url_basic_auth(gu);
        }
        if matches!(initial_auth, Auth::None) {
            resolved_cred_url = git_url.or_else(|| {
                (!endpoint_with_user.username().is_empty()).then_some(endpoint_with_user)
            });
        }
    }
    // `credential.<url>.*` keys are matched without the username.
    let mut cred_url_for_helper = resolved_cred_url.clone().unwrap_or_else(|| url.clone());
    let _ = cred_url_for_helper.set_username("");
    // `private` is upstream's older name for `basic`.
    let basic_access = repo
        .config()
        .url_get("lfs", url.as_str(), "access")
        .is_some_and(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "basic" || v == "private"
        });
    let use_http_path = repo.config().url_bool(
        "credential",
        cred_url_for_helper.as_str(),
        "usehttppath",
        false,
    );
    let skip_wwwauth = repo.config().url_bool(
        "credential",
        cred_url_for_helper.as_str(),
        "skipwwwauth",
        false,
    );
    let mut client = ApiClient::new_with_http_client(url.clone(), initial_auth, http)
        .with_credential_helper(default_helper_chain(repo.config(), &cred_url_for_helper))
        .with_use_http_path(use_http_path)
        .with_skip_wwwauth(skip_wwwauth)
        .with_basic_access(basic_access)
        .with_batch_retries(positive_setting(repo.config(), "lfs.transfer.maxretries").unwrap_or(8))
        .with_extra_headers(extra_header_source(repo.config()));
    if let Some(git_url) = resolved_cred_url {
        client = client.with_cred_url(git_url);
    }
    if let Some(ssh_info) = info.ssh {
        // With `sshtransfer = always`, only pure SSH may be used, so every
        // API call fails instead of running git-lfs-authenticate. Upstream
        // does this for any value other than `negotiate` and `never`. The
        // trace lines are upstream's.
        let resolver = match read_sshtransfer_for(repo.config(), &info.url).as_deref() {
            Some("always") => {
                log::trace!("git-lfs-authenticate has been disabled by request");
                Arc::new(DisabledSshResolver)
            }
            mode => {
                if mode == Some("never") {
                    log::trace!("skipping pure SSH protocol");
                }
                build_ssh_resolver(repo.config(), ssh_info)
            }
        };
        client = client.with_ssh_resolver(resolver);
    }
    Ok(client)
}

/// The URL Git uses for `remote`, or for the default remote: its push
/// URL for an upload if it has one, and `None` if it isn't a URL, as a
/// path or an scp-style address isn't.
fn git_remote_url(
    repo: &git_lfs_git::Repo,
    remote: Option<&str>,
    operation: Operation,
) -> Option<url::Url> {
    let default = default_remote(repo);
    let name = remote.unwrap_or(&default);
    let push_url = match operation {
        Operation::Upload => repo.config().get(&format!("remote.{name}.pushurl")),
        Operation::Download => None,
    };
    push_url
        .or_else(|| git_lfs_git::endpoint::remote_url(repo.config(), name))
        .and_then(|raw| url::Url::parse(raw).ok())
}

/// Credentials for storage requests that answer 401. See
/// [`crate::action_auth`].
fn storage_auth(
    repo: &git_lfs_git::Repo,
    endpoint_url: &str,
    remote: Option<&str>,
    operation: Operation,
) -> Option<Arc<dyn git_lfs_transfer::ActionAuth>> {
    let endpoint = url::Url::parse(&http_compatible_endpoint(endpoint_url).ok()?).ok()?;
    let remote_url = git_remote_url(repo, remote, operation);
    let mut helper_url = remote_url
        .clone()
        .filter(|r| crate::action_auth::same_origin(r, &endpoint))
        .unwrap_or_else(|| endpoint.clone());
    let _ = helper_url.set_username("");
    let _ = helper_url.set_password(None);
    Some(Arc::new(crate::action_auth::StorageAuth::new(
        repo,
        endpoint,
        remote_url,
        default_helper_chain(repo.config(), &helper_url),
        repo.config()
            .url_bool("credential", helper_url.as_str(), "usehttppath", false),
    )))
}

/// Read the `lfs.<url>.sshtransfer` for `endpoint`, or else
/// `lfs.sshtransfer`.
///
/// The value is trimmed and lowercased.
pub(crate) fn read_sshtransfer_for(config: &Config, endpoint: &str) -> Option<String> {
    config
        .url_get("lfs", endpoint, "sshtransfer")
        .map(|v| v.trim().to_ascii_lowercase())
}

/// SSH resolver for `sshtransfer = always`, which refuses to run
/// git-lfs-authenticate.
///
/// Every API call fails with upstream's message.
struct DisabledSshResolver;

impl SshResolver for DisabledSshResolver {
    fn resolve(&self, _op: Operation) -> Result<SshAuth, git_lfs_api::ApiError> {
        Err(git_lfs_api::ApiError::SshAuth(SshAuthError::Disabled))
    }
}

/// Turn an endpoint into an HTTP or HTTPS URL for the API client.
///
/// HTTP and HTTPS URLs are kept. An SSH URL gets the HTTPS form from
/// [`guessed_https_url`](git_lfs_git::endpoint::guessed_https_url), which
/// requests use unless `git-lfs-authenticate` gives another. Anything else
/// goes through [`derive_lfs_url`](git_lfs_git::endpoint::derive_lfs_url).
fn http_compatible_endpoint(url_str: &str) -> Result<String, git_lfs_git::endpoint::EndpointError> {
    if url_str.starts_with("http://") || url_str.starts_with("https://") {
        return Ok(url_str.to_owned());
    }
    // A clone URL has already become an HTTPS URL, so an SSH URL here was
    // configured as the LFS URL itself.
    if let Some(url) = git_lfs_git::endpoint::guessed_https_url(url_str) {
        return Ok(url);
    }
    git_lfs_git::endpoint::derive_lfs_url(url_str)
}

/// Build the [`SshResolver`] that runs git-lfs-authenticate for an SSH
/// endpoint, with the program from [`resolve_ssh_program`].
fn build_ssh_resolver(config: &Config, info: SshInfo) -> SharedSshResolver {
    let program = resolve_ssh_program(config);
    let variant = resolve_ssh_variant(config, &program);
    let mut client = SshAuthClient::new(program).with_variant(variant);
    // Seconds, for a server that enforces a lifetime without sending one.
    if let Some(ttl) = positive_setting(config, "lfs.defaulttokenttl") {
        client = client.with_default_ttl(Duration::from_secs(ttl.into()));
    }
    // Like upstream, a negative value means no retries, and anything that
    // isn't a number means the default.
    if let Some(retries) = config
        .get("lfs.ssh.retries")
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        client = client.with_retries(retries.clamp(0, u32::MAX.into()) as u32);
    }
    Arc::new(SshAuthAdapter {
        client: Arc::new(client),
        ssh: info,
    })
}

/// The pure-SSH connection pools for one endpoint, one per operation.
///
/// The transfer queue and the lock client share them, so a push opens one
/// SSH session for both, as upstream does.
pub(crate) struct SshPools {
    program: SshProgram,
    variant: SshVariant,
    multiplex_enabled: bool,
    metadata: PoolMetadata,
    pools: Mutex<HashMap<Operation, Arc<Pool>>>,
}

impl SshPools {
    pub(crate) fn new(config: &Config, ssh: SshInfo) -> Self {
        let program = resolve_ssh_program(config);
        Self {
            variant: resolve_ssh_variant(config, &program),
            // On by default everywhere but Windows, as in upstream.
            multiplex_enabled: config.bool("lfs.ssh.automultiplex", !cfg!(target_os = "windows")),
            program,
            metadata: {
                let mut metadata = PoolMetadata::new(ssh.user_and_host, ssh.path);
                metadata.port = ssh.port;
                metadata
            },
            pools: Mutex::new(HashMap::new()),
        }
    }

    /// The pool for `operation`, with at least `size` slots.
    ///
    /// Starts the pool on first use, spawning its first connection. Later
    /// calls grow it if they need more slots. Without multiplexing it has
    /// one slot, as in upstream, since each connection would be another
    /// SSH login.
    pub(crate) fn get(
        &self,
        operation: Operation,
        size: usize,
    ) -> Result<Arc<Pool>, ConnectionError> {
        let size = if self.multiplex_enabled && self.variant.supports_multiplex() {
            size
        } else {
            1
        };
        let mut pools = self.pools.lock().unwrap();
        if let Some(pool) = pools.get(&operation) {
            pool.reserve(size);
            return Ok(pool.clone());
        }
        let mut config = PoolConfig::new(
            self.program.clone(),
            self.variant,
            self.metadata.clone(),
            operation,
        );
        config.multiplex_enabled = self.multiplex_enabled;
        let pool = Arc::new(Pool::new(config, size)?);
        pools.insert(operation, pool.clone());
        Ok(pool)
    }
}

/// Build the closure that starts a transfer's pure-SSH pool.
///
/// [`SshBackend`] calls it at most once per direction, on first use.
fn ssh_pool_spawner(
    pools: Arc<SshPools>,
    pool_size: usize,
) -> git_lfs_transfer::backend::PoolSpawner {
    Arc::new(move |operation| pools.get(operation, pool_size))
}

/// How an SSH endpoint transfers, from `lfs.<url>.sshtransfer`.
///
/// `always` uses only pure SSH and `never` only HTTP. Any other value,
/// including none, is `Negotiate`: pure SSH with HTTP as the fallback.
enum SshMode {
    Always,
    Negotiate,
    Never,
}

/// Pick the SSH program like upstream: `GIT_SSH_COMMAND`, then `GIT_SSH`,
/// then `core.sshCommand`, then `ssh`.
///
/// A command made only of whitespace counts as unset.
fn resolve_ssh_program(config: &Config) -> SshProgram {
    let env = |name: &str| std::env::var(name).ok();
    if let Some(command) = env("GIT_SSH_COMMAND").filter(|c| !c.trim().is_empty()) {
        return SshProgram::Shell(command);
    }
    if let Some(program) = env("GIT_SSH").filter(|p| !p.is_empty()) {
        return SshProgram::Exe(program);
    }
    if let Some(command) = config.get("core.sshCommand")
        && !command.trim().is_empty()
    {
        return SshProgram::Shell(command.to_owned());
    }
    SshProgram::default()
}

/// Pick the SSH variant like upstream: `GIT_SSH_VARIANT`, then
/// `ssh.variant`, then a guess from the program's name.
///
/// `auto` also means to guess.
fn resolve_ssh_variant(config: &Config, program: &SshProgram) -> SshVariant {
    let configured = std::env::var("GIT_SSH_VARIANT")
        .ok()
        .or_else(|| config.get("ssh.variant").map(str::to_owned));
    configured
        .as_deref()
        .and_then(SshVariant::from_config)
        .unwrap_or_else(|| program.detect_variant())
}

/// Adapts [`SshAuthClient`] to the API client's [`SshResolver`] trait for
/// one SSH endpoint.
struct SshAuthAdapter {
    client: Arc<SshAuthClient>,
    ssh: SshInfo,
}

impl SshResolver for SshAuthAdapter {
    fn resolve(&self, op: Operation) -> Result<SshAuth, git_lfs_api::ApiError> {
        match self.client.resolve(
            &self.ssh.user_and_host,
            self.ssh.port.as_deref(),
            &self.ssh.path,
            op,
        ) {
            Ok(resolved) => Ok(resolved),
            // The server discovery spec says to use the guessed endpoint,
            // which an empty href keeps.
            Err(SshAuthError::Unavailable { .. }) => {
                log::trace!(
                    "ssh: {} does not provide git-lfs-authenticate, falling back to guessed LFS endpoint",
                    self.ssh.user_and_host
                );
                Ok(SshAuth::default())
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// If `url` has a password, remove its user info and return it as
/// [`Auth::Basic`], with upstream's warning. Otherwise return
/// [`Auth::None`] and leave any username in place.
fn take_url_basic_auth(url: &mut url::Url) -> Auth {
    let Some(pass) = url.password().map(str::to_owned) else {
        return Auth::None;
    };
    let user = url.username().to_owned();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    eprintln!("warning: current Git remote contains credentials");
    Auth::Basic {
        username: user,
        password: pass,
    }
}

/// A setting that must be a positive number. As in upstream, any other
/// value counts as unset, so the default applies.
fn positive_setting(config: &Config, key: &str) -> Option<u32> {
    let raw = config.get(key)?;
    raw.trim().parse::<u32>().ok().filter(|n| *n > 0)
}

/// `lfs.transfer.<url>.httpDownloadEncoding`, looked up for each download
/// URL.
///
/// `None` when no such setting exists.
fn download_encoding_source(config: &Config) -> Option<git_lfs_transfer::UrlSetting> {
    let set = config
        .entries()
        .any(|(key, _)| key.starts_with("lfs.transfer.") && key.ends_with(".httpdownloadencoding"));
    if !set {
        return None;
    }
    let config = config.clone();
    Some(Arc::new(move |url: &str| {
        config
            .url_get("lfs.transfer", url, "httpdownloadencoding")
            .map(str::to_owned)
    }))
}

/// The name of the built-in standalone adapter for `file://` URLs.
const STANDALONE_FILE: &str = "lfs-standalone-file";

/// The standalone transfer agent for `endpoint_url`, if any.
///
/// It's `lfs.<url>.standaloneTransferAgent`, or `lfs-standalone-file` for
/// a `file://` URL. As in upstream, an agent that isn't a custom adapter
/// for `operation` is ignored, with a trace line.
fn standalone_agent(
    config: &Config,
    endpoint_url: Option<&str>,
    operation: Operation,
    customs: &[CustomAdapter],
) -> Option<CustomAdapter> {
    let name = match endpoint_url {
        Some(url) => config
            .url_get("lfs", url, "standalonetransferagent")
            .or_else(|| url.starts_with("file://").then_some(STANDALONE_FILE)),
        None => config.get("lfs.standalonetransferagent"),
    }
    .filter(|n| !n.is_empty())?;
    let upload = operation == Operation::Upload;
    let builtin = (name == STANDALONE_FILE).then(standalone_file_adapter);
    let agent = customs
        .iter()
        .find(|a| a.name == name)
        .cloned()
        .or(builtin)
        .filter(|a| a.handles(upload));
    if agent.is_none() {
        log::trace!(
            "standalone agent {name:?} is not a registered custom transfer adapter; ignoring"
        );
    }
    agent
}

/// The built-in `lfs-standalone-file` adapter, which runs
/// `git lfs standalone-file` to copy objects to and from a local
/// repository.
fn standalone_file_adapter() -> CustomAdapter {
    // This binary, so the adapter matches the running version. Upstream
    // runs `git-lfs` from `PATH`.
    let path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "git-lfs".to_owned());
    let mut adapter = CustomAdapter::new(STANDALONE_FILE, path);
    adapter.args = "standalone-file".to_owned();
    adapter.concurrent = false;
    adapter
}

/// Names of the built-in adapters, which a custom adapter can't replace.
const STANDARD_ADAPTERS: &[&str] = &["basic", "ssh"];

/// The custom transfer adapters with a `lfs.customtransfer.<name>.path`.
///
/// They come from Git's config only. `.lfsconfig` can't set them, since
/// they run commands. One named like a built-in adapter is dropped with
/// upstream's warning, once for each direction it handles.
fn custom_adapters(config: &Config) -> Vec<CustomAdapter> {
    // `tus` is built in only when it's enabled, as in upstream.
    let tus = config.bool("lfs.tustransfers", false);
    let (adapters, conflicts): (Vec<_>, Vec<_>) = configured_adapters(config)
        .into_iter()
        .partition(|a| !STANDARD_ADAPTERS.contains(&a.name.as_str()) && !(tus && a.name == "tus"));
    for a in conflicts {
        for (dir, handled) in [("download", a.download), ("upload", a.upload)] {
            if handled {
                eprintln!(
                    "warning: custom {dir} transfer adapter {:?} ignored due to conflict with standard adapter",
                    a.name
                );
            }
        }
    }
    adapters
}

/// Every adapter in `lfs.customtransfer.<name>.*`, including ones named
/// like a built-in adapter.
pub(crate) fn configured_adapters(config: &Config) -> Vec<CustomAdapter> {
    let mut adapters: Vec<CustomAdapter> = Vec::new();
    for (key, path) in config.entries() {
        // `customtransfer` is part of the subsection, so Git keeps its
        // case, and any case matches, as in upstream. The name can't
        // contain a dot.
        let Some((section, name)) = key
            .strip_prefix("lfs.")
            .and_then(|k| k.strip_suffix(".path"))
            .and_then(|k| k.split_once('.'))
            .filter(|(s, n)| {
                s.eq_ignore_ascii_case("customtransfer") && !n.is_empty() && !n.contains('.')
            })
        else {
            continue;
        };
        let get = |prop: &str| config.get(&format!("lfs.{section}.{name}.{prop}"));
        let direction = get("direction")
            .map(|d| d.to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "both".to_owned());
        let mut adapter = CustomAdapter::new(name, path);
        adapter.args = get("args").unwrap_or_default().to_owned();
        adapter.concurrent = config.bool(&format!("lfs.{section}.{name}.concurrent"), true);
        adapter.download = matches!(direction.as_str(), "download" | "both");
        adapter.upload = matches!(direction.as_str(), "upload" | "both");
        // A later setting for the same name wins.
        adapters.retain(|a| a.name != adapter.name);
        adapters.push(adapter);
    }
    adapters
}

/// The `http.extraHeader` settings, looked up for each request's URL.
fn extra_header_source(config: &Config) -> git_lfs_api::HeaderSource {
    let headers = git_lfs_git::ExtraHeaders::from_config(config);
    Arc::new(move |url: &str| headers.for_url(url))
}

/// Build the [`TransferConfig`] from git config.
///
/// With `lfs.transfer.enablehrefrewrite`, action URLs are rewritten by
/// `url.<base>.insteadOf`, and uploads first by `pushInsteadOf`. The rules
/// are loaded once here, not per URL. Also reads `lfs.transfer.batchSize`,
/// `lfs.concurrenttransfers`, `lfs.transfer.maxverifies`, and
/// `lfs.<endpoint_url>.contenttype`.
fn transfer_config_for(config: &Config, endpoint_url: Option<&str>) -> TransferConfig {
    let mut transfer = TransferConfig::default();
    transfer.extra_headers = Some(extra_header_source(config));
    transfer.download_encoding = download_encoding_source(config);
    transfer.custom_adapters = custom_adapters(config);
    transfer.basic_transfers_only = config.bool("lfs.basictransfersonly", false);
    transfer.tus = config.bool("lfs.tustransfers", false);
    if href_rewrite_enabled(config) {
        let aliases = config.aliases().clone();
        let push_aliases = config.push_aliases().clone();
        if !aliases.is_empty() {
            let download_aliases = aliases.clone();
            transfer.url_rewriter = Some(Arc::new(move |url: &str| {
                git_lfs_git::aliases::apply(&download_aliases, url)
            }));
        }
        if !push_aliases.is_empty() {
            // Upload and verify URLs try pushInsteadOf first, then
            // insteadOf.
            let upload_push = push_aliases;
            let upload_fallback = aliases;
            transfer.upload_url_rewriter = Some(Arc::new(move |url: &str| {
                let rewritten = git_lfs_git::aliases::apply(&upload_push, url);
                if rewritten != url {
                    rewritten
                } else {
                    git_lfs_git::aliases::apply(&upload_fallback, url)
                }
            }));
        }
    }
    if let Some(n) = positive_setting(config, "lfs.transfer.batchSize") {
        transfer.batch_size = n as usize;
    }
    // Without this setting the default of 8 applies. Upstream scales its
    // default with the CPU count.
    if let Some(n) = positive_setting(config, "lfs.concurrenttransfers") {
        transfer.concurrency = n as usize;
    }
    // Values below the default of 3 are ignored, like upstream's
    // `max(defaultMaxVerifyAttempts, mv)` in `tq/verify.go`.
    if let Some(raw) = config.get("lfs.transfer.maxverifies")
        && let Ok(n) = raw.trim().parse::<u32>()
        && n >= 3
    {
        transfer.max_verifies = n;
    }
    if let Some(n) = positive_setting(config, "lfs.transfer.maxretries") {
        transfer.max_attempts = n.saturating_add(1);
    }
    if let Some(n) = positive_setting(config, "lfs.transfer.maxretrydelay") {
        transfer.backoff_max = Duration::from_secs(n.into());
    }
    if let Some(n) = positive_setting(config, "lfs.transfer.maxretrytime") {
        transfer.max_retry_time = Duration::from_secs(n.into());
    }
    // Defaults to true. Without an endpoint only `lfs.contenttype` is read.
    transfer.detect_content_type = match endpoint_url {
        Some(u) => config.url_bool("lfs", u, "contenttype", true),
        None => config.bool("lfs.contenttype", true),
    };
    transfer
}

/// Read `lfs.transfer.enablehrefrewrite`, default false.
fn href_rewrite_enabled(config: &Config) -> bool {
    config.bool("lfs.transfer.enablehrefrewrite", false)
}

/// Build the credential helper chain: netrc, the in-process cache, askpass,
/// then `git credential`, except with the `gitoxide-only` backend.
///
/// This is upstream's order. netrc is only added if the user's netrc file
/// exists. It comes before the cache, so its trace line prints on every
/// request. Askpass is only added if a program is configured and no
/// `credential.helper` matches `cred_url`. `credential.protectProtocol`
/// (default true) is passed on to `git credential`.
pub(crate) fn default_helper_chain(config: &Config, cred_url: &url::Url) -> Arc<dyn Helper> {
    let protect_protocol =
        config.url_bool("credential", cred_url.as_str(), "protectprotocol", true);
    let mut helpers: Vec<Box<dyn Helper>> = Vec::new();
    if let Some(netrc) = NetrcCredentialHelper::from_default_location() {
        helpers.push(Box::new(netrc));
    }
    helpers.push(Box::new(CachingHelper::new()));
    if let Some(askpass) = resolve_askpass_program(config)
        && !has_credential_helper(config, cred_url)
    {
        helpers.push(Box::new(AskpassHelper::new(askpass)));
    }
    if git_lfs_git::GitBackend::of(config) == git_lfs_git::GitBackend::GitoxideOnly {
        log::trace!("gitoxide-only: not asking `git credential`");
    } else {
        helpers.push(Box::new(
            GitCredentialHelper::new().with_protect_protocol(protect_protocol),
        ));
    }
    Arc::new(HelperChain::new(helpers))
}

/// Pick the askpass program: `GIT_ASKPASS`, then `core.askpass`, then
/// `SSH_ASKPASS`, as upstream does.
///
/// The first non-empty value wins.
fn resolve_askpass_program(config: &Config) -> Option<String> {
    if let Some(v) = std::env::var_os("GIT_ASKPASS")
        && !v.is_empty()
    {
        return Some(v.to_string_lossy().into_owned());
    }
    if let Some(v) = config.get("core.askpass")
        && !v.trim().is_empty()
    {
        return Some(v.trim().to_owned());
    }
    if let Some(v) = std::env::var_os("SSH_ASKPASS")
        && !v.is_empty()
    {
        return Some(v.to_string_lossy().into_owned());
    }
    None
}

/// Whether a non-empty `credential.<url>.helper` or `credential.helper`
/// is set for `cred_url`.
fn has_credential_helper(config: &Config, cred_url: &url::Url) -> bool {
    config
        .url_get("credential", cred_url.as_str(), "helper")
        .is_some_and(|v| !v.trim().is_empty())
}

/// The remote to use when none is named, or `origin` if the config can't
/// be read.
fn default_remote(repo: &git_lfs_git::Repo) -> String {
    git_lfs_git::endpoint::default_remote(repo).unwrap_or_else(|_| "origin".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(settings: &[(&str, &str)]) -> Config {
        let entries = settings
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()));
        Config::from_entries(entries, [])
    }

    #[test]
    fn retry_settings_are_read() {
        let settings = config_with(&[
            ("lfs.transfer.maxRetries", "3"),
            ("lfs.transfer.maxRetryDelay", "2"),
            ("lfs.transfer.maxRetryTime", "5"),
        ]);
        let config = transfer_config_for(&settings, None);
        assert_eq!(config.max_attempts, 4);
        assert_eq!(config.backoff_max, Duration::from_secs(2));
        assert_eq!(config.max_retry_time, Duration::from_secs(5));
    }

    #[test]
    fn retry_settings_below_one_keep_the_defaults() {
        let settings = config_with(&[
            ("lfs.transfer.maxRetries", "0"),
            ("lfs.transfer.maxRetryDelay", "-1"),
            ("lfs.transfer.maxRetryTime", "0"),
        ]);
        let config = transfer_config_for(&settings, None);
        let default = TransferConfig::default();
        assert_eq!(config.max_attempts, default.max_attempts);
        assert_eq!(config.backoff_max, default.backoff_max);
        assert_eq!(config.max_retry_time, default.max_retry_time);
    }
}
