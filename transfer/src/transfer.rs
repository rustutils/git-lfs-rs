//! The transfer queue: batch request, then concurrent object transfers.

use git_lfs_pointer::Oid;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use git_lfs_api::{
    BatchRequest, BatchResponse, Client as ApiClient, ObjectResult, ObjectSpec, Operation, Ref,
};
use git_lfs_store::Store;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::backend::{Backend, HttpTransport, SshBackend, Transport};
use crate::basic;
use crate::config::TransferConfig;
use crate::custom::Workers;
use crate::error::{Report, TransferError};
use crate::event::Event;
use crate::http_clients::HttpClients;
use crate::sshtransfer::adapter as ssh;
use crate::tus;

/// Concurrent transfer queue for one LFS endpoint and one local store.
///
/// Clones share the queue's [`CancelHandle`].
#[derive(Clone)]
pub struct Transfer {
    backend: Backend,
    store: Arc<Store>,
    config: TransferConfig,
    cancel: CancellationToken,
}

/// Cancels the transfers of a [`Transfer`], from another task.
///
/// Get one with [`Transfer::cancel_handle`].
#[derive(Debug, Clone)]
pub struct CancelHandle(CancellationToken);

impl CancelHandle {
    /// Cancel the queue's transfers, those running and any started later.
    ///
    /// Each stops starting batch requests and objects, and the objects in
    /// flight stop. A custom adapter gets `terminate`, so it can clean up.
    /// A download keeps what it got in the store's partial file, and a
    /// later download of the object resumes from there. The transfer then
    /// returns [`TransferError::Cancelled`], as a
    /// [`Partial`](TransferError::Partial) that lists the objects that
    /// were done.
    pub fn cancel(&self) {
        self.0.cancel();
    }

    /// Whether [`cancel`](Self::cancel) was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Run `fut` unless `cancel` is cancelled first, which makes it
/// [`TransferError::Cancelled`].
pub(crate) async fn until_cancelled<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = Result<T, TransferError>>,
) -> Result<T, TransferError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TransferError::Cancelled),
        result = fut => result,
    }
}

impl Transfer {
    /// Build an HTTP transfer queue with a new `reqwest::Client` for the
    /// action URLs.
    pub fn new(api: ApiClient, store: Store, config: TransferConfig) -> Self {
        Self::new_with_http_client(api, store, config, git_lfs_api::http_client())
    }

    /// Build an HTTP transfer queue that uses `http` for the action URLs.
    ///
    /// Use this to share a client's TLS settings and connection pool. The
    /// client must not follow redirects itself, as with
    /// [`git_lfs_api::http_client`].
    pub fn new_with_http_client(
        api: ApiClient,
        store: Store,
        config: TransferConfig,
        http: reqwest::Client,
    ) -> Self {
        Self::new_with_http_clients(api, store, config, HttpClients::single(http))
    }

    /// Build an HTTP transfer queue that picks a client for each action
    /// URL, so each host can have its own TLS settings.
    pub fn new_with_http_clients(
        api: ApiClient,
        store: Store,
        config: TransferConfig,
        http: HttpClients,
    ) -> Self {
        Self {
            backend: Backend::Http(HttpTransport::new(api, http)),
            store: Arc::new(store),
            config,
            cancel: CancellationToken::new(),
        }
    }

    /// Build a pure-SSH transfer queue. See [`SshBackend::new`].
    pub fn new_ssh(backend: SshBackend, store: Store, config: TransferConfig) -> Self {
        Self {
            backend: Backend::Ssh(Arc::new(backend)),
            store: Arc::new(store),
            config,
            cancel: CancellationToken::new(),
        }
    }

    /// A handle that cancels this queue's transfers, from another task.
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle(self.cancel.clone())
    }

    /// Download the given objects into the local store.
    ///
    /// Each object is hashed before it's committed. One that doesn't match
    /// its OID is listed in [`Report::failed`].
    pub async fn download(
        &self,
        objects: Vec<ObjectSpec>,
        r#ref: Option<Ref>,
        events: Option<UnboundedSender<Event>>,
    ) -> Result<Report, TransferError> {
        self.run(Operation::Download, objects, r#ref, events).await
    }

    /// Upload the given objects from the local store.
    ///
    /// Objects the server already has are listed in [`Report::succeeded`]
    /// without being sent.
    pub async fn upload(
        &self,
        objects: Vec<ObjectSpec>,
        r#ref: Option<Ref>,
        events: Option<UnboundedSender<Event>>,
    ) -> Result<Report, TransferError> {
        self.run(Operation::Upload, objects, r#ref, events).await
    }

    /// Send only the batch request and return the server's response.
    ///
    /// Uses the same backend as [`download`](Self::download) and
    /// [`upload`](Self::upload), so callers can see what the server wants
    /// without transferring anything. HTTP batch requests are retried.
    /// Neither the request nor the response is split or rewritten
    /// according to the config.
    pub async fn batch(
        &self,
        op: Operation,
        objects: Vec<ObjectSpec>,
        r#ref: Option<Ref>,
    ) -> Result<BatchResponse, TransferError> {
        let mut req = BatchRequest::new(op, objects);
        if let Some(r) = r#ref {
            req = req.with_ref(r);
        }
        match &self.backend {
            Backend::Http(http) => self.batch_with_retry(&http.api, &req).await,
            Backend::Ssh(ssh_backend) => match ssh_backend.dispatch_async(op).await {
                Transport::Pool(pool) => ssh::batch(pool, &req).await,
                Transport::Http(http) => self.batch_with_retry(&http.api, &req).await,
                Transport::NoFallback(e) => Err(TransferError::Ssh(e)),
            },
        }
    }

    async fn run(
        &self,
        op: Operation,
        objects: Vec<ObjectSpec>,
        r#ref: Option<Ref>,
        events: Option<UnboundedSender<Event>>,
    ) -> Result<Report, TransferError> {
        if objects.is_empty() {
            return Ok(Report::default());
        }
        // One session for every batch, so a custom adapter's processes
        // are started once and not again for each batch.
        let mut session = Session::new(self.config.concurrency.max(1));
        let batch_size = self.config.batch_size.max(1);
        let mut report = Report::default();
        let mut error = None;
        for chunk in objects.chunks(batch_size) {
            if self.cancel.is_cancelled() {
                error = Some(TransferError::Cancelled);
                break;
            }
            let chunk = chunk.to_vec();
            match self
                .run_rounds(op, chunk, r#ref.clone(), events.clone(), &mut session)
                .await
            {
                Ok(chunk_report) => report.extend(chunk_report),
                Err(TransferError::Partial {
                    error: e,
                    report: done,
                }) => {
                    report.extend(done);
                    error = Some(*e);
                    break;
                }
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
        if let Some(workers) = session.workers {
            workers.shutdown().await;
        }
        basic::close_zstd_slots(&session.zstd_slots);
        match error {
            Some(e) => Err(TransferError::partial(e, report)),
            None => Ok(report),
        }
    }

    /// Transfer `objects`, retrying failures in rounds.
    ///
    /// As in upstream, each round sends a new batch request with the
    /// objects whose retry delay has passed, so a retry gets fresh actions
    /// instead of reusing an expired one.
    async fn run_rounds(
        &self,
        op: Operation,
        objects: Vec<ObjectSpec>,
        r#ref: Option<Ref>,
        events: Option<UnboundedSender<Event>>,
        session: &mut Session,
    ) -> Result<Report, TransferError> {
        let mut report = Report::default();
        let mut retries: HashMap<Oid, RetryState> = HashMap::new();
        let mut waiting: Vec<(Instant, ObjectSpec)> = Vec::new();
        let mut next = objects;
        loop {
            let results = match self
                .run_batch(op, next, r#ref.clone(), events.clone(), session)
                .await
            {
                Ok((results, unknown)) => {
                    report.unknown.extend(unknown);
                    results
                }
                Err(e) => return Err(TransferError::partial(e, report)),
            };
            // Once cancelled, nothing is retried, and the objects that
            // were stopped are neither done nor failed.
            let cancelled = self.cancel.is_cancelled();
            for (spec, result) in results {
                match result {
                    Ok(()) => {
                        if let Some(s) = &events {
                            let _ = s.send(Event::Completed { oid: spec.oid });
                        }
                        report.succeeded.push(spec.oid);
                    }
                    Err(TransferError::Cancelled) if cancelled => {}
                    Err(err) => {
                        let retry = if cancelled {
                            None
                        } else {
                            self.retry_delay(&spec, &err, &mut retries)
                        };
                        match retry {
                            Some(delay) => waiting.push((Instant::now() + delay, spec)),
                            None => {
                                if let Some(s) = &events {
                                    let _ = s.send(Event::Failed {
                                        oid: spec.oid,
                                        error: err.to_string(),
                                    });
                                }
                                report.failed.push((spec.oid, err));
                            }
                        }
                    }
                }
            }
            if cancelled {
                return Err(TransferError::partial(TransferError::Cancelled, report));
            }
            let Some(earliest) = waiting.iter().map(|(at, _)| *at).min() else {
                return Ok(report);
            };
            let wait = async {
                tokio::time::sleep_until(earliest.into()).await;
                Ok(())
            };
            if let Err(e) = until_cancelled(&self.cancel, wait).await {
                return Err(TransferError::partial(e, report));
            }
            let now = Instant::now();
            let (ready, later) = waiting.into_iter().partition(|(at, _)| *at <= now);
            waiting = later;
            next = ready.into_iter().map(|(_, spec)| spec).collect();
        }
    }

    /// Decide whether a failed object is retried, and after how long.
    ///
    /// Waits for the error's `Retry-After` delay when it has one, and
    /// otherwise for the object's exponential backoff. Returns `None` when
    /// the error isn't retryable, the object has used up `max_attempts`,
    /// or a `Retry-After` delay is longer than `max_retry_time`.
    fn retry_delay(
        &self,
        spec: &ObjectSpec,
        err: &TransferError,
        retries: &mut HashMap<Oid, RetryState>,
    ) -> Option<Duration> {
        let config = &self.config;
        let state = retries.entry(spec.oid).or_insert(RetryState {
            attempts: 0,
            backoff: config.initial_backoff,
        });
        state.attempts += 1;
        if !err.is_retryable() || state.attempts >= config.max_attempts {
            return None;
        }
        let server_delay = err.retry_after();
        if let Some(wait) = server_delay
            && wait > config.max_retry_time
        {
            trace_retry_refused(spec.oid, wait, config.max_retry_time);
            return None;
        }
        let delay = server_delay.unwrap_or_else(|| jittered(state.backoff, state.attempts));
        // A Retry-After delay doesn't advance the backoff.
        if server_delay.is_none() {
            state.backoff = (state.backoff * 2).min(config.backoff_max);
        }
        emit_retry_trace(spec.oid, spec.size, state.attempts, delay, err);
        Some(delay)
    }

    /// Send one batch request for `objects` and make one attempt at each
    /// object in the response.
    ///
    /// Returns each requested object's outcome, and the OIDs in the
    /// response that weren't requested. Emits `Started` the first time an
    /// object starts. The caller emits `Completed` or `Failed`.
    async fn run_batch(
        &self,
        op: Operation,
        objects: Vec<ObjectSpec>,
        r#ref: Option<Ref>,
        events: Option<UnboundedSender<Event>>,
        session: &mut Session,
    ) -> Result<(Vec<(ObjectSpec, Result<(), TransferError>)>, Vec<String>), TransferError> {
        // Some servers, including the upstream test server, omit `size`
        // from the response. Fill it back in from the request.
        let req_sizes: HashMap<Oid, u64> = objects.iter().map(|o| (o.oid, o.size)).collect();

        // Largest objects first, so they start early and small ones fill
        // in around them. Upstream sends the batch in the same order, and
        // its tests check it.
        let mut objects = objects;
        objects.sort_by_key(|o| std::cmp::Reverse(o.size));

        let mut req = BatchRequest::new(op, objects)
            .with_transfers(self.config.transfer_names(op == Operation::Upload));
        if let Some(r) = r#ref {
            req = req.with_ref(r);
        }
        // The adapter name, for upstream's `tq: starting transfer adapter`
        // trace.
        let mut adapter = "basic";
        // A pure SSH pool may have fewer connections than there are
        // workers, and each transfer holds one.
        let mut concurrency = self.config.concurrency.max(1);
        let standalone = self
            .config
            .standalone
            .as_ref()
            .filter(|a| a.handles(op == Operation::Upload));
        let resp: BatchResponse = match &self.backend {
            // A standalone adapter needs nothing from the server.
            _ if standalone.is_some() => BatchResponse::new(
                req.objects
                    .iter()
                    .map(|o| ObjectResult::new(o.oid, o.size))
                    .collect(),
            ),
            Backend::Http(http) => {
                until_cancelled(&self.cancel, self.batch_with_retry(&http.api, &req)).await?
            }
            // SSH batch requests aren't retried: a failure there means
            // the SSH session itself is broken.
            Backend::Ssh(ssh_backend) => match ssh_backend.dispatch_async(op).await {
                Transport::Pool(pool) => {
                    adapter = "ssh";
                    concurrency = concurrency.min(pool.capacity());
                    until_cancelled(&self.cancel, ssh::batch(pool, &req)).await?
                }
                Transport::Http(http) => {
                    until_cancelled(&self.cancel, self.batch_with_retry(&http.api, &req)).await?
                }
                Transport::NoFallback(e) => {
                    return Err(TransferError::Ssh(e));
                }
            },
        };

        // An absent or empty `hash_algo` means sha256, the only one
        // supported.
        if let Some(h) = resp.hash_algo.as_deref()
            && !h.is_empty()
            && !h.eq_ignore_ascii_case("sha256")
        {
            return Err(TransferError::UnsupportedHashAlgo(h.to_owned()));
        }

        // The server picks a custom adapter by name. Any other choice,
        // or none, means `basic`, as in upstream.
        let custom = match adapter {
            _ if standalone.is_some() => standalone,
            "basic" => resp
                .transfer
                .as_deref()
                .and_then(|t| self.config.custom_adapter(t, op == Operation::Upload)),
            _ => None,
        };
        if let Some(c) = custom {
            adapter = &c.name;
        }
        // The server may pick tus for uploads, when it's enabled.
        let tus = adapter == "basic"
            && custom.is_none()
            && op == Operation::Upload
            && self.config.tus
            && !self.config.basic_transfers_only
            && resp.transfer.as_deref() == Some("tus");
        if tus {
            adapter = "tus";
        }

        let limit = Arc::new(Semaphore::new(concurrency));
        let free_slots = Arc::new(std::sync::Mutex::new(
            session
                .zstd_slots
                .iter()
                .cloned()
                .collect::<std::collections::VecDeque<_>>(),
        ));
        let mut join: JoinSet<(Oid, Result<(), TransferError>)> = JoinSet::new();

        let mut results = Vec::new();
        let mut unknown = Vec::new();
        // An object the server leaves out has neither succeeded nor
        // failed, so a caller that only looks at failures would take it
        // for done. Count it as failed.
        let answered: HashSet<Oid> = resp
            .objects
            .iter()
            .filter_map(|o| o.oid.as_ref().ok().copied())
            .collect();
        for (&oid, &size) in &req_sizes {
            if !answered.contains(&oid) {
                let spec = ObjectSpec::new(oid, size);
                results.push((spec, Err(TransferError::NotInResponse)));
            }
        }
        let mut seen: HashSet<String> = HashSet::new();
        for mut obj in resp.objects {
            // An object listed twice is transferred once. Two transfers at
            // once would write the same partial file.
            if !seen.insert(obj.oid_text().into_owned()) {
                continue;
            }
            // Only act on objects this batch asked for, as upstream does.
            // An upload of any other OID would send whatever the store has
            // under it.
            let requested = obj
                .oid
                .as_ref()
                .ok()
                .and_then(|oid| req_sizes.get_key_value(oid));
            let Some((&oid, &size)) = requested else {
                unknown.push(obj.oid_text().into_owned());
                continue;
            };
            if obj.size == 0 {
                obj.size = size;
            }
            if let Some(actions) = obj.actions.as_mut() {
                if let Some(rewriter) = &self.config.url_rewriter
                    && let Some(d) = actions.download.as_mut()
                {
                    d.href = rewriter(&d.href);
                }
                let up_rewriter = self
                    .config
                    .upload_url_rewriter
                    .as_ref()
                    .or(self.config.url_rewriter.as_ref());
                if let Some(rewriter) = up_rewriter {
                    if let Some(u) = actions.upload.as_mut() {
                        u.href = rewriter(&u.href);
                    }
                    if let Some(v) = actions.verify.as_mut() {
                        v.href = rewriter(&v.href);
                    }
                }
            }
            // Like upstream, start the adapter only once an object needs
            // transferring.
            if (obj.actions.is_some() || standalone.is_some()) && !session.adapter_started {
                session.adapter_started = true;
                log::trace!("tq: starting transfer adapter {adapter:?}");
                session.workers = custom.map(|c| {
                    Arc::new(Workers::new(
                        c.clone(),
                        op == Operation::Upload,
                        self.config.remote.clone(),
                        self.config.concurrency,
                        self.cancel.clone(),
                    ))
                });
            }
            // The adapter started in the first round keeps running for
            // the retries.
            let custom_workers = custom.and(session.workers.clone());
            let announce = session.started.insert(oid);
            let permit_src = limit.clone();
            let free_slots = free_slots.clone();
            let backend = self.backend.clone();
            let store = self.store.clone();
            let config = self.config.clone();
            let events = events.clone();
            let cancel = self.cancel.clone();
            join.spawn(async move {
                let _permit = permit_src.acquire_owned().await.expect("semaphore live");
                // There's a slot for each permit.
                let slot = free_slots.lock().unwrap().pop_front();
                let round = Round {
                    op,
                    backend: &backend,
                    custom: custom_workers.as_deref(),
                    tus,
                    store: &store,
                    config: &config,
                    events: events.as_ref(),
                    cancel: &cancel,
                };
                let result = round.process(oid, obj, slot.as_ref(), announce).await;
                if let Some(slot) = slot {
                    free_slots.lock().unwrap().push_back(slot);
                }
                (oid, result)
            });
        }

        while let Some(joined) = join.join_next().await {
            let (oid, result) = joined.map_err(TransferError::Task)?;
            let size = req_sizes.get(&oid).copied().unwrap_or(0);
            results.push((ObjectSpec::new(oid, size), result));
        }
        Ok((results, unknown))
    }

    /// Send a batch request, retrying like an object transfer.
    ///
    /// Traces `tq: sending batch of size N` on every attempt, and on each
    /// retry one `tq: enqueue retry` line per object, as upstream does.
    async fn batch_with_retry(
        &self,
        api: &ApiClient,
        req: &BatchRequest,
    ) -> Result<BatchResponse, TransferError> {
        let mut backoff = self.config.initial_backoff;
        let mut retry_count: u32 = 0;
        let mut last_err: Option<git_lfs_api::ApiError> = None;
        // Zero attempts would send nothing, so it means one.
        let max_attempts = self.config.max_attempts.max(1);
        for attempt in 0..max_attempts {
            log::trace!("tq: sending batch of size {}", req.objects.len());
            match api.batch(req).await {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    let retry = e.is_retryable() && attempt + 1 < max_attempts;
                    if matches!(e, git_lfs_api::ApiError::ControlCharacterInHref { .. }) {
                        return Err(TransferError::BatchRequest(Box::new(e)));
                    }
                    if !retry {
                        return Err(TransferError::BatchResponse(Box::new(e)));
                    }
                    let server_delay = e.retry_after();
                    if let Some(wait) = server_delay
                        && wait > self.config.max_retry_time
                    {
                        for obj in &req.objects {
                            trace_retry_refused(obj.oid, wait, self.config.max_retry_time);
                        }
                        return Err(TransferError::BatchResponse(Box::new(e)));
                    }
                    retry_count += 1;
                    let delay = server_delay.unwrap_or_else(|| jittered(backoff, retry_count));
                    if log::log_enabled!(log::Level::Trace) {
                        let secs = delay.as_secs_f64();
                        for obj in &req.objects {
                            log::trace!(
                                "tq: enqueue retry #{retry_count} after {secs:.2}s for \"{}\" (size: {}): {e}",
                                obj.oid,
                                obj.size
                            );
                        }
                    }
                    last_err = Some(e);
                    tokio::time::sleep(delay).await;
                    if server_delay.is_none() {
                        backoff = (backoff * 2).min(self.config.backoff_max);
                    }
                }
            }
        }
        Err(TransferError::BatchResponse(Box::new(
            last_err.expect("loop ran at least once"),
        )))
    }
}

/// State shared by the rounds of one transfer.
struct Session {
    /// The custom adapter's processes, started with the first transfer.
    workers: Option<Arc<Workers>>,
    /// Whether the `starting transfer adapter` trace was printed.
    adapter_started: bool,
    /// One zstd decoder slot per concurrent download, handed out in turn,
    /// so concurrent downloads get different slots.
    zstd_slots: Vec<basic::ZstdSlot>,
    /// OIDs that have had their `Started` event.
    started: HashSet<Oid>,
}

impl Session {
    fn new(concurrency: usize) -> Self {
        Self {
            workers: None,
            adapter_started: false,
            zstd_slots: (0..concurrency)
                .map(|_| basic::ZstdSlot::default())
                .collect(),
            started: HashSet::new(),
        }
    }
}

/// An object's attempts so far and its next backoff delay.
struct RetryState {
    attempts: u32,
    backoff: Duration,
}

/// The delay before retry number `retry`, from the current `backoff`.
///
/// From the second retry on, the delay is cut by up to half at random, so
/// clients that failed together, such as when a server restarted, don't all
/// retry together. The first retry keeps upstream's exact delay, which its
/// trace shows.
fn jittered(backoff: Duration, retry: u32) -> Duration {
    if retry <= 1 {
        return backoff;
    }
    backoff.mul_f64(1.0 - fastrand::f64() / 2.0)
}

/// What every object in a round of a transfer shares.
struct Round<'a> {
    op: Operation,
    backend: &'a Backend,
    /// The custom adapter's processes, if one is configured.
    custom: Option<&'a Workers>,
    /// Whether uploads use tus.io.
    tus: bool,
    store: &'a Arc<Store>,
    config: &'a TransferConfig,
    events: Option<&'a UnboundedSender<Event>>,
    cancel: &'a CancellationToken,
}

impl Round<'_> {
    /// Make one attempt at transferring an object from the batch response,
    /// with `zstd_slot` for a compressed download.
    ///
    /// Emits `Started` when `announce` is set. The caller emits `Completed`
    /// or `Failed`, or retries the object in a new batch.
    async fn process(
        &self,
        oid: Oid,
        obj: ObjectResult,
        zstd_slot: Option<&basic::ZstdSlot>,
        announce: bool,
    ) -> Result<(), TransferError> {
        let Self {
            op,
            backend,
            custom,
            tus,
            store,
            config,
            events,
            cancel,
        } = *self;
        if let Some(err) = obj.error {
            return Err(TransferError::ServerObject(err));
        }

        if announce && let Some(s) = events {
            let _ = s.send(Event::Started {
                oid,
                size: obj.size,
            });
        }

        let transport = resolve_transport(backend, op).await;

        // The adapter stops by itself, with `terminate`.
        if let Some(workers) = custom {
            return self.process_custom(workers, &transport, oid, &obj).await;
        }

        let job = |http| http_job(http, store, config, oid, &obj, events, cancel);
        match (op, &obj.actions) {
            (Operation::Download, Some(actions)) => {
                let action = actions
                    .download
                    .as_ref()
                    .ok_or(TransferError::NoDownloadAction)?;
                check_not_expired("download", action)?;
                match &transport {
                    // Stops by itself, once what it wrote is closed.
                    Transport::Http(http) => basic::download(&job(http), action, zstd_slot)
                        .await
                        .map(|_| ()),
                    // Dropping it removes its temporary file.
                    Transport::Pool(pool) => {
                        let download = ssh::download(
                            pool.clone(),
                            store.clone(),
                            oid,
                            obj.size,
                            action,
                            events.cloned(),
                        );
                        until_cancelled(cancel, download).await
                    }
                    Transport::NoFallback(e) => Err(TransferError::Ssh(e.clone())),
                }
            }
            (Operation::Download, None) => Err(TransferError::NoDownloadAction),
            (Operation::Upload, Some(actions)) => {
                if let Some(upload) = actions.upload.as_ref() {
                    check_not_expired("upload", upload)?;
                }
                if let Some(verify) = actions.verify.as_ref() {
                    check_not_expired("verify", verify)?;
                }
                let upload = async {
                    match &transport {
                        Transport::Http(http) if tus => tus::upload(&job(http), actions).await,
                        Transport::Http(http) => basic::upload(&job(http), actions).await,
                        Transport::Pool(pool) => {
                            ssh::upload(
                                pool.clone(),
                                store.clone(),
                                oid,
                                obj.size,
                                actions,
                                events.cloned(),
                            )
                            .await
                        }
                        Transport::NoFallback(e) => Err(TransferError::Ssh(e.clone())),
                    }
                };
                until_cancelled(cancel, upload).await
            }
            // No actions: the server already has the object.
            (Operation::Upload, None) => Ok(()),
        }
    }

    /// Transfer one object through a custom adapter.
    ///
    /// After an upload, the verify action is sent over HTTP, as in upstream.
    /// A `standalone` adapter gets no actions, and uploads every object.
    async fn process_custom(
        &self,
        workers: &Workers,
        transport: &Transport,
        oid: Oid,
        obj: &ObjectResult,
    ) -> Result<(), TransferError> {
        let Self {
            op,
            store,
            config,
            events,
            ..
        } = *self;
        let standalone = config
            .standalone
            .as_ref()
            .is_some_and(|a| a.handles(op == Operation::Upload));
        let actions = obj.actions.as_ref();
        match op {
            Operation::Download => {
                let action = actions.and_then(|a| a.download.as_ref());
                if !standalone {
                    let action = action.ok_or(TransferError::NoDownloadAction)?;
                    check_not_expired("download", action)?;
                }
                workers
                    .download(store.clone(), oid, obj.size, action, events)
                    .await
            }
            Operation::Upload => {
                let action = actions.and_then(|a| a.upload.as_ref());
                if !standalone {
                    // No upload action: the server already has the object.
                    let Some(action) = action else {
                        return Ok(());
                    };
                    check_not_expired("upload", action)?;
                }
                let verify = actions.and_then(|a| a.verify.as_ref());
                if let Some(v) = verify {
                    check_not_expired("verify", v)?;
                }
                workers.upload(store, oid, obj.size, action, events).await?;
                match (verify, transport) {
                    (Some(v), Transport::Http(http)) => {
                        let job = http_job(http, store, config, oid, obj, events, self.cancel);
                        until_cancelled(self.cancel, basic::verify(&job, v)).await
                    }
                    _ => Ok(()),
                }
            }
        }
    }
}

/// What the HTTP requests for `obj` need.
fn http_job<'a>(
    http: &'a HttpTransport,
    store: &'a Arc<Store>,
    config: &'a TransferConfig,
    oid: Oid,
    obj: &'a ObjectResult,
    events: Option<&'a UnboundedSender<Event>>,
    cancel: &'a CancellationToken,
) -> basic::HttpJob<'a> {
    basic::HttpJob {
        clients: &http.http,
        store,
        oid,
        size: obj.size,
        config,
        auth: action_auth(config, obj),
        events,
        cancel,
    }
}

/// The credentials source for `obj`'s actions, unless the server said
/// they're already authenticated.
fn action_auth<'a>(
    config: &'a TransferConfig,
    obj: &ObjectResult,
) -> Option<&'a Arc<dyn crate::ActionAuth>> {
    if obj.authenticated == Some(true) {
        return None;
    }
    config.action_auth.as_ref()
}

/// Pick the transport for `op`.
async fn resolve_transport(backend: &Backend, op: Operation) -> Transport {
    match backend {
        Backend::Http(http) => Transport::Http(http.clone()),
        Backend::Ssh(ssh_backend) => ssh_backend.dispatch_async(op).await,
    }
}

/// How long an action must stay valid to be used, as upstream's
/// `objectExpirationToTransfer`.
const ACTION_EXPIRATION_BUFFER: Duration = Duration::from_secs(5);

fn check_not_expired(rel: &str, action: &git_lfs_api::Action) -> Result<(), TransferError> {
    let now = SystemTime::now();
    if let Some(at) = action.expiration(now)
        && at < now + ACTION_EXPIRATION_BUFFER
    {
        return Err(TransferError::ActionExpired {
            rel: rel.to_owned(),
            at,
        });
    }
    Ok(())
}

/// Trace that a `Retry-After` delay was too long, in upstream's format.
fn trace_retry_refused(oid: Oid, wait: Duration, max: Duration) {
    log::trace!(
        "tq: refusing to retry \"{oid}\", retry after {:.0}s exceeds maximum {}s",
        wait.as_secs_f64(),
        max.as_secs()
    );
}

/// Trace a retry in upstream's format.
///
/// Upstream logs `tq: retrying object` and `tq: enqueue retry` from
/// separate steps of its queue, and its tests match both, so each retry
/// prints both lines.
fn emit_retry_trace(oid: Oid, size: u64, count: u32, delay: Duration, err: &TransferError) {
    let secs = delay.as_secs_f64();
    if err.retry_after().is_some() {
        log::trace!("tq: retrying object {oid} after {secs:.2}s");
    } else {
        log::trace!("tq: retrying object {oid}: {err}");
    }
    log::trace!("tq: enqueue retry #{count} after {secs:.2}s for \"{oid}\" (size: {size}): {err}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_retry_waits_the_exact_backoff() {
        let backoff = Duration::from_millis(250);
        for _ in 0..100 {
            assert_eq!(jittered(backoff, 1), backoff);
        }
    }

    #[test]
    fn later_retries_wait_between_half_and_all_of_the_backoff() {
        let backoff = Duration::from_secs(4);
        let delays: Vec<Duration> = (0..100).map(|_| jittered(backoff, 3)).collect();
        for delay in &delays {
            assert!(*delay >= backoff / 2 && *delay <= backoff, "{delay:?}");
        }
        // 100 equal draws from a continuous range don't happen by chance.
        assert!(delays.iter().any(|d| *d != delays[0]), "no jitter");
    }
}
