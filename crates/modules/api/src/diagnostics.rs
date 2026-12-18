//! Diagnostics endpoints:
//! - `GET /api/v1/diagnostics/bundle` (authenticated): server identity, plugin
//!   statuses, and redacted in-memory diagnostic logs.
//! - `POST /api/v1/diagnostics/reports` (public, rate-limited, `<= 64 KiB`):
//!   validated, redacted client crash/playback-error report ingestion with
//!   on-disk rotation (`data_dir/crash_reports/`, max 200 reports).

use crate::diagnostics_store::{MAX_STORED_REPORTS, persist_report};
use crate::diagnostics_validate::validate_and_sanitize_report;
use crate::failures::ApiFailure;
use crate::log_events::{DIAGNOSTIC_REPORT_FAILED, DIAGNOSTIC_REPORT_RECEIVED};
use crate::support::{ApiError, actor, state};
use std::collections::BTreeMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use timbre_edge_api::envelope::{from_failure_retry, json_created, json_ok, parse_json_body};
use timbre_edge_api::model_diagnostics::{
    DiagnosticBundleWire, DiagnosticLogWire, DiagnosticProviderWire, DiagnosticReportAcceptedWire,
    DiagnosticReportRequest, DiagnosticServerWire, MAX_REPORT_BODY_BYTES, StoredDiagnosticReport,
    encode_stored_report,
};
use timbre_edge_api::params;
use timbre_edge_api::{PROTOCOL_VERSION, SERVER_VERSION};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::providers::{ProviderHealth, ProviderSetup, ProviderSetupStatus, Providers};
use timbre_kernel::{
    BoxFuture, Ctx, DIAGNOSTIC_RING_CAPACITY, Fallible, log, sanitize_single_line, truncate_utf8,
};

const MAX_PROVIDER_ERROR_BYTES: usize = 256;

/// `GET /api/v1/diagnostics/bundle`.
pub(crate) fn bundle(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let user = match actor(&ctx) {
            Ok(user) => user,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let limit = match params::opt_usize(&req, "limit") {
            Ok(Some(0)) => {
                return Ok(
                    ApiError::invalid_param("Query parameter `limit` must be positive.")
                        .into_response(&ctx),
                );
            }
            Ok(Some(n)) => n.min(DIAGNOSTIC_RING_CAPACITY),
            Ok(None) => DIAGNOSTIC_RING_CAPACITY,
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };

        let uptime_secs = state(&ctx)
            .ok()
            .map_or(0, |s| s.module().started_at.elapsed().as_secs());
        let providers = collect_provider_statuses(&ctx, &user).await;

        let all_logs = ctx.diagnostic_logs();
        let skip = all_logs.len().saturating_sub(limit);
        let logs: Vec<DiagnosticLogWire> = all_logs
            .into_iter()
            .skip(skip)
            .map(|entry| DiagnosticLogWire {
                ts: entry.ts,
                level: entry.level,
                event: entry.event,
                request: entry.request,
                fields: entry.fields.into_iter().collect(),
            })
            .collect();

        Ok(json_ok(&DiagnosticBundleWire {
            generated_at_ms: now_unix_ms(),
            server: DiagnosticServerWire {
                version: SERVER_VERSION,
                protocol: PROTOCOL_VERSION,
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                uptime_secs,
            },
            providers,
            log_buffer_capacity: DIAGNOSTIC_RING_CAPACITY,
            logs,
        }))
    })
}

/// `POST /api/v1/diagnostics/reports` (public, rate-limited, `<= 64 KiB`).
pub(crate) fn submit_report(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let holder = match state(&ctx) {
            Ok(holder) => holder,
            Err(err) => return Ok(ApiError::Domain(err).into_response(&ctx)),
        };
        if let Err(retry_after) = holder
            .module()
            .report_limiter
            .check(req.client, Instant::now())
        {
            let failure = ApiFailure::RateLimited(
                "Too many diagnostic reports sent recently; please try again later.",
            );
            return Ok(from_failure_retry(&failure, retry_after));
        }

        let raw_len = req.body.as_bytes().map_or(0, <[u8]>::len);
        if raw_len > MAX_REPORT_BODY_BYTES {
            return Ok(ApiError::Module(ApiFailure::PayloadTooLarge(
                "Diagnostic report exceeds the 64 KiB size limit.",
            ))
            .into_response(&ctx));
        }

        let Some(data_dir) = holder.module().data_dir.get().cloned() else {
            return Ok(ApiError::unavailable(
                "Diagnostic report storage is not configured on this server.",
            )
            .into_response(&ctx));
        };

        let parsed: DiagnosticReportRequest = match parse_json_body(&req) {
            Ok(parsed) => parsed,
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };
        let sanitized = match validate_and_sanitize_report(parsed) {
            Ok(report) => report,
            Err(err) => return Ok(err.into_response(&ctx)),
        };

        let received_at_ms = now_unix_ms();
        let seq = holder.module().next_report_seq();
        let report_id = format!("rpt-{received_at_ms:013}-{seq:06}");

        let stored = StoredDiagnosticReport {
            report_id: report_id.clone(),
            received_at_ms,
            server_version: SERVER_VERSION,
            report: sanitized,
        };
        let encoded = match encode_stored_report(&stored) {
            Ok(bytes) => bytes,
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };

        let write_outcome = ctx
            .blocking(move || {
                persist_report(&data_dir, received_at_ms, seq, &encoded, MAX_STORED_REPORTS)
            })
            .await;
        match write_outcome {
            Ok(Ok(_)) => {}
            Ok(Err(io_err)) => {
                let detail = sanitize_single_line(&io_err.to_string());
                log!(
                    ctx,
                    warn,
                    DIAGNOSTIC_REPORT_FAILED,
                    report_id = report_id.as_str(),
                    reason = detail.as_str()
                );
                return Ok(ApiError::Module(ApiFailure::MediaIo(
                    "Failed to save diagnostic report.",
                ))
                .into_response(&ctx));
            }
            Err(panic_err) => return Ok(ApiError::Domain(panic_err).into_response(&ctx)),
        }

        log_report_received(&ctx, &report_id, &stored.report);

        Ok(json_created(&DiagnosticReportAcceptedWire {
            accepted: true,
            report_id,
        }))
    })
}

fn log_report_received(ctx: &Ctx, report_id: &str, report: &DiagnosticReportRequest) {
    let app = report.app.as_deref().unwrap_or("timbre-client");
    let client_mode = report.mode.as_deref().unwrap_or("");
    let err_code = report.error_code.as_deref().unwrap_or("");
    let err_reason = report.error_reason.as_deref().unwrap_or("");
    let provider = report.provider.as_deref().unwrap_or("");
    let log_lines =
        u64::try_from(report.recent_logs.as_ref().map_or(0, Vec::len)).unwrap_or(u64::MAX);

    if report.kind == "crash" {
        log!(
            ctx,
            warn,
            DIAGNOSTIC_REPORT_RECEIVED,
            report_id = report_id,
            kind = report.kind.as_str(),
            app = app,
            app_version = report.app_version.as_str(),
            os = report.os.as_str(),
            mode = client_mode,
            error_code = err_code,
            error_reason = err_reason,
            provider = provider,
            log_lines = log_lines,
        );
    } else {
        log!(
            ctx,
            info,
            DIAGNOSTIC_REPORT_RECEIVED,
            report_id = report_id,
            kind = report.kind.as_str(),
            app = app,
            app_version = report.app_version.as_str(),
            os = report.os.as_str(),
            mode = client_mode,
            error_code = err_code,
            error_reason = err_reason,
            provider = provider,
            log_lines = log_lines,
        );
    }
}

async fn collect_provider_statuses(
    ctx: &Ctx,
    user: &timbre_kernel::identity::UserName,
) -> Vec<DiagnosticProviderWire> {
    let Some(providers) = ctx.ports().get::<dyn Providers>() else {
        return Vec::new();
    };
    let Ok(list) = providers.status(ctx, user).await else {
        return Vec::new();
    };
    let setup_map: BTreeMap<String, ProviderSetupStatus> =
        match ctx.ports().get::<dyn ProviderSetup>() {
            Some(setup) => setup.setup_all(ctx).await.map_or_default(|all| {
                all.into_iter()
                    .map(|s| (s.provider.as_str().to_owned(), s))
                    .collect()
            }),
            None => BTreeMap::new(),
        };

    list.into_iter()
        .map(|status| {
            let id = status.descriptor.id.as_str().to_owned();
            let setup = setup_map.get(&id);
            let setup_state = setup.map(|s| s.state.as_str());
            let enabled = setup.map_or(status.health != ProviderHealth::Disabled, |s| s.enabled);
            let last_error = setup
                .and_then(|s| s.last_error.as_deref())
                .map(|raw| truncate_utf8(&sanitize_single_line(raw), MAX_PROVIDER_ERROR_BYTES));
            DiagnosticProviderWire {
                id,
                display_name: status.descriptor.display_name,
                version: status.descriptor.version,
                health: status.health.as_str(),
                setup_state,
                enabled,
                account_optional: status.descriptor.account_optional,
                account_linked: status.account_linked,
                supports_search: status.descriptor.supports_search,
                supports_collections: status.descriptor.supports_collections,
                last_error,
            }
        })
        .collect()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
