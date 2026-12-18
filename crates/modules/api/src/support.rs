//! Shared handler state, error conversion, and blocking dispatch helpers.

use crate::config::Settings;
use crate::diagnostics_store::ReportRateLimiter;
use crate::failures::ApiFailure;
use crate::log_events::REQUEST_FAILED;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use timbre_edge_api::envelope;
use timbre_edge_api::failures::WireError;
use timbre_kernel::http::{Request, Response};
use timbre_kernel::identity::UserName;
use timbre_kernel::text::clean_label;
use timbre_kernel::{
    BoxFuture, Ctx, Cursor, Failure, Fallible, IdScope, Permit, Permits, Port, log,
};

/// Cover-art operations running at once; each may decode a large image.
const MAX_CONCURRENT_ART: usize = 8;
/// Cover-art requests parked behind the running ones before `503 api.busy`.
/// A client loading a page of thumbnails fits well inside it.
const MAX_QUEUED_ART: usize = 64;
/// Longest a queued cover-art request waits for a slot before `503 api.busy`.
const MAX_ART_WAIT: Duration = Duration::from_secs(10);

/// Internal module state held via a private port.
pub(crate) struct ApiModule {
    pub(crate) settings: OnceLock<Settings>,
    pub(crate) data_dir: OnceLock<PathBuf>,
    pub(crate) started_at: Instant,
    pub(crate) report_limiter: ReportRateLimiter,
    report_seq: AtomicU64,
    art_permits: Permits,
}

impl ApiModule {
    pub(crate) fn next_report_seq(&self) -> u64 {
        self.report_seq.fetch_add(1, Ordering::Relaxed) + 1
    }
}

impl Default for ApiModule {
    fn default() -> Self {
        Self {
            settings: OnceLock::new(),
            data_dir: OnceLock::new(),
            started_at: Instant::now(),
            report_limiter: ReportRateLimiter::default(),
            report_seq: AtomicU64::new(0),
            art_permits: Permits::new(MAX_CONCURRENT_ART, MAX_QUEUED_ART, MAX_ART_WAIT),
        }
    }
}

impl Port for ApiModule {}

pub(crate) trait ApiState: Port {
    fn module(&self) -> &ApiModule;
}

impl ApiState for ApiModule {
    fn module(&self) -> &ApiModule {
        self
    }
}

/// Wait for a cover-art slot; `None` when the queue is full.
pub(crate) async fn acquire_art_permit(ctx: &Ctx) -> Option<Permit> {
    let pending = state(ctx).ok()?.module().art_permits.acquire();
    pending.await
}

pub(crate) fn state(ctx: &Ctx) -> Fallible<Arc<dyn ApiState>> {
    ctx.ports()
        .get::<dyn ApiState>()
        .ok_or_else(|| ApiFailure::NotConfigured.boxed())
}

pub(crate) fn settings(ctx: &Ctx) -> Settings {
    state(ctx)
        .ok()
        .and_then(|s| s.module().settings.get().copied())
        .unwrap_or_default()
}

pub(crate) fn actor(ctx: &Ctx) -> Result<UserName, ApiError> {
    ctx.principal().map(|p| p.user().clone()).ok_or_else(|| {
        ApiError::Wire(WireError::new(
            403,
            timbre_edge_api::failures::FORBIDDEN,
            "Authentication context is missing.",
        ))
    })
}

/// Sanitized client label from `X-Timbre-Client`, falling back to `"api"`.
pub(crate) fn client_label(req: &Request) -> String {
    req.header("x-timbre-client")
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .and_then(|text| clean_label(text, 64))
        .unwrap_or("api")
        .to_owned()
}

/// Read a named route path parameter, failing with `400 api.invalid_param` if absent or empty.
pub(crate) fn path_param<'a>(req: &'a Request, name: &str) -> Result<&'a str, ApiError> {
    req.param_named(name)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| WireError::invalid_param("Required path parameter is missing.").into())
}

/// Offset continuation cursor accepted by kernel offset-paged ports.
pub(crate) fn cursor_for_offset(offset: usize) -> Option<Cursor> {
    (offset > 0).then(|| Cursor::new(offset.to_string()))
}

/// Convert any [`Failure`] to the `/api/v1` JSON error envelope and log
/// unexpected `5xx` failures (excluding deliberate `501`/`503` service states).
pub(crate) fn from_failure(ctx: &Ctx, failure: &dyn Failure) -> Response {
    let status = failure.status();
    if status >= 500 && status != 501 && status != 503 {
        log!(
            ctx,
            warn,
            REQUEST_FAILED,
            code = failure.code().as_str(),
            status = u64::from(status)
        );
    }
    envelope::from_failure(failure)
}

/// Unified handler error rendered into the `/api/v1` JSON error envelope.
pub(crate) enum ApiError {
    Wire(WireError),
    Module(ApiFailure),
    Domain(Box<dyn Failure>),
}

impl ApiError {
    pub(crate) fn unavailable(service: &'static str) -> Self {
        Self::Module(ApiFailure::Unavailable(service))
    }

    pub(crate) fn not_found(msg: &'static str) -> Self {
        Self::Module(ApiFailure::NotFound(msg))
    }

    pub(crate) fn invalid_param(msg: &'static str) -> Self {
        Self::Wire(WireError::invalid_param(msg))
    }

    pub(crate) fn into_response(self, ctx: &Ctx) -> Response {
        match self {
            Self::Wire(err) => from_failure(ctx, &err),
            Self::Module(err) => from_failure(ctx, &err),
            Self::Domain(err) => from_failure(ctx, &*err),
        }
    }
}

impl From<WireError> for ApiError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<ApiFailure> for ApiError {
    fn from(err: ApiFailure) -> Self {
        Self::Module(err)
    }
}

impl From<Box<dyn Failure>> for ApiError {
    fn from(err: Box<dyn Failure>) -> Self {
        Self::Domain(err)
    }
}

/// Parse `X-Timbre-Capabilities` and attach [`IdScope::Federated`] when the
/// client advertises `entities=1`; otherwise leave the default [`IdScope::LocalOnly`].
pub(crate) fn scoped_ctx(ctx: &Ctx, req: &Request) -> Ctx {
    let federated = req
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-timbre-capabilities"))
        .filter_map(|(_, val)| std::str::from_utf8(val).ok())
        .flat_map(|text| text.split([',', ';']))
        .map(str::trim)
        .any(|token| token.eq_ignore_ascii_case("entities=1"));
    if federated {
        ctx.with_id_scope(IdScope::Federated)
    } else {
        ctx.clone()
    }
}

/// Append `X-Timbre-Capabilities` to the response's `Vary` header so caches
/// never conflate `LocalOnly` and `Federated` representations.
pub(crate) fn with_vary_capabilities(mut resp: Response) -> Response {
    const TOKEN: &str = "X-Timbre-Capabilities";
    if let Some((_, value)) = resp
        .headers
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case("vary"))
    {
        let already = std::str::from_utf8(value).is_ok_and(|text| {
            text.split(',')
                .map(str::trim)
                .any(|part| part.eq_ignore_ascii_case(TOKEN))
        });
        if !already {
            if !value.is_empty() {
                value.extend_from_slice(b", ");
            }
            value.extend_from_slice(TOKEN.as_bytes());
        }
        resp
    } else {
        resp.with_header("vary", TOKEN.as_bytes())
    }
}

/// Run blocking domain work and render its [`Response`] or JSON error envelope.
pub(crate) fn blocking_response<F>(ctx: Ctx, req: Request, work: F) -> BoxFuture<Fallible<Response>>
where
    F: FnOnce(&Ctx, &Request) -> Result<Response, ApiError> + Send + 'static,
{
    Box::pin(async move {
        let work_ctx = ctx.clone();
        match ctx.blocking(move || work(&work_ctx, &req)).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(err)) => Ok(err.into_response(&ctx)),
            Err(panic_failure) => Ok(from_failure(&ctx, &*panic_failure)),
        }
    })
}

/// Run blocking domain work with `X-Timbre-Capabilities` applied to [`Ctx`],
/// optionally marking the response with `Vary: X-Timbre-Capabilities`.
pub(crate) fn scoped_blocking_response<F>(
    ctx: Ctx,
    req: Request,
    vary: bool,
    work: F,
) -> BoxFuture<Fallible<Response>>
where
    F: FnOnce(&Ctx, &Request) -> Result<Response, ApiError> + Send + 'static,
{
    Box::pin(async move {
        let scoped = scoped_ctx(&ctx, &req);
        let work_ctx = scoped.clone();
        let resp = match scoped.blocking(move || work(&work_ctx, &req)).await {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => err.into_response(&scoped),
            Err(panic_failure) => from_failure(&scoped, &*panic_failure),
        };
        Ok(if vary {
            with_vary_capabilities(resp)
        } else {
            resp
        })
    })
}

/// Run async domain work (such as pre-write entity materialization followed by
/// blocking storage writes) with `X-Timbre-Capabilities` applied to [`Ctx`].
pub(crate) fn async_scoped_response<F, Fut>(
    ctx: Ctx,
    req: Request,
    vary: bool,
    work: F,
) -> BoxFuture<Fallible<Response>>
where
    F: FnOnce(Ctx, Request) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Response, ApiError>> + Send + 'static,
{
    Box::pin(async move {
        let scoped = scoped_ctx(&ctx, &req);
        let resp = match work(scoped.clone(), req).await {
            Ok(response) => response,
            Err(err) => err.into_response(&scoped),
        };
        Ok(if vary {
            with_vary_capabilities(resp)
        } else {
            resp
        })
    })
}

/// Await blocking storage work from inside an async handler, converting task
/// failures into [`ApiError`].
pub(crate) async fn run_blocking<F, T>(ctx: &Ctx, work: F) -> Result<T, ApiError>
where
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
    T: Send + 'static,
{
    match ctx.blocking(work).await {
        Ok(result) => result,
        Err(panic_failure) => Err(ApiError::Domain(panic_failure)),
    }
}
