//! `GET /api/v1/updates`: the cached check result, for admins. It reads the
//! cache and never starts a check or an update.

use crate::check::CURRENT;
use crate::config::Settings;
use timbre_edge_release::{InstallKind, UpdateCache, UpdatesStatus};
use timbre_kernel::http::{Body, Request, Response};
use timbre_kernel::providers::Providers;
use timbre_kernel::{BoxFuture, Ctx, Fallible};

pub(crate) fn status(ctx: Ctx, _request: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let settings = Settings::load(&ctx)?;
        let path = settings.cache.clone();
        let (cache, install) = ctx
            .blocking(move || (UpdateCache::load(&path), InstallKind::detect()))
            .await?;
        let mut plugin_versions = Vec::new();
        if let (Some(providers), Some(principal)) =
            (ctx.ports().get::<dyn Providers>(), ctx.principal())
            && let Ok(statuses) = providers.status(&ctx, principal.user()).await
        {
            plugin_versions = statuses
                .into_iter()
                .map(|status| status.descriptor.version)
                .collect();
        }
        let body = UpdatesStatus::build(settings.check, CURRENT, install, &plugin_versions, &cache)
            .to_json();
        Ok(Response::new(200)
            .with_header("content-type", b"application/json")
            .with_header("cache-control", b"no-store")
            .with_body(Body::Bytes(body)))
    })
}
