//! The background check: at most once per interval per repository, asking
//! with the cached `ETag`, recording the answer in the cache file.

use crate::config::Settings;
use crate::log_events::{AVAILABLE, CACHE_FAILED, CHECK_DISABLED, CHECK_FAILED, CHECKED};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use timbre_edge_release::{Latest, ReleaseClient, Repo, RepoState, Source, UpdateCache, Version};
use timbre_kernel::{BoxFuture, Ctx, Fallible, log};

/// How long an answer stays fresh.
pub(crate) const INTERVAL_SECS: u64 = 24 * 60 * 60;
/// How often the job wakes to see whether a check is due.
const WAKE: Duration = Duration::from_hours(1);
/// The first look after startup, past the busy first minute of serving.
const FIRST_WAKE: Duration = Duration::from_secs(90);

pub(crate) const CURRENT: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The kernel job: a pass every hour that asks GitHub only when the cached
/// answer is older than [`INTERVAL_SECS`].
pub(crate) fn job(ctx: Ctx) -> BoxFuture<Fallible> {
    Box::pin(async move {
        if !Settings::load(&ctx)?.check {
            log!(ctx, info, CHECK_DISABLED);
            return Ok(());
        }
        timbre_kernel::run_periodic(&ctx, FIRST_WAKE, WAKE, CHECK_FAILED, pass).await
    })
}

fn pass(ctx: &Ctx) -> Fallible {
    let settings = Settings::load(ctx)?;
    if !settings.check {
        return Ok(());
    }
    let mut cache = UpdateCache::load(&settings.cache);
    let now = now();
    let due: Vec<Repo> = [Repo::Server, Repo::Providers]
        .into_iter()
        .filter(|repo| cache.repo(*repo).due(now, INTERVAL_SECS))
        .collect();
    if due.is_empty() {
        return Ok(());
    }
    let client = ReleaseClient::new(Source::github())?;
    let mut first_failure = None;
    for repo in &due {
        if let Err(failure) = refresh(ctx, &client, cache.repo_mut(*repo), *repo, now) {
            first_failure.get_or_insert(failure);
        }
    }
    let cache = record(ctx, &settings, &cache, &due);
    if let Some(latest) = cache.server.latest()
        && Version::parse(CURRENT).is_some_and(|current| latest > current)
        && cache.server.dismissed_version.as_deref() != Some(latest.to_string().as_str())
    {
        log!(
            ctx,
            info,
            AVAILABLE,
            current = CURRENT,
            latest = latest.to_string(),
            release_url = Repo::Server.release_url(&latest),
        );
    }
    first_failure.map_or(Ok(()), Err)
}

/// Ask for the latest release of `repo` and record the answer in `state`.
pub(crate) fn refresh(
    ctx: &Ctx,
    client: &ReleaseClient,
    state: &mut RepoState,
    repo: Repo,
    now: u64,
) -> Fallible<Option<Version>> {
    // A cached ETag is only worth sending with the version it vouches for.
    let etag = state.latest().and(state.etag.clone());
    match client.latest(ctx, repo, etag.as_deref())? {
        Latest::NotModified => state.checked_at = Some(now),
        Latest::Found {
            version,
            etag,
            release_notes,
            published_at,
        } => state.record_with_notes(repo, now, &version, etag, release_notes, published_at),
    }
    let latest = state.latest();
    log!(
        ctx,
        info,
        CHECKED,
        repo = repo.slug(),
        latest = latest
            .as_ref()
            .map_or_else(String::new, ToString::to_string),
    );
    Ok(latest)
}

/// Write `change` into the cache file as it is now, and return the result;
/// when it cannot be written, `fallback`, after logging why.
pub(crate) fn modify(
    ctx: &Ctx,
    settings: &Settings,
    fallback: &UpdateCache,
    change: impl FnOnce(&mut UpdateCache),
) -> UpdateCache {
    if let Some(parent) = settings
        .cache
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        let _ = std::fs::create_dir_all(parent);
    }
    UpdateCache::modify(&settings.cache, change).unwrap_or_else(|failure| {
        log!(
            ctx,
            warn,
            CACHE_FAILED,
            code = failure.code().as_str(),
            path = settings.cache.display().to_string(),
        );
        fallback.clone()
    })
}

/// Record the checks of `repos` held in `checked`, keeping what others
/// wrote to the file meanwhile.
pub(crate) fn record(
    ctx: &Ctx,
    settings: &Settings,
    checked: &UpdateCache,
    repos: &[Repo],
) -> UpdateCache {
    modify(ctx, settings, checked, |fresh| {
        for repo in repos {
            fresh.repo_mut(*repo).take_check(checked.repo(*repo));
        }
    })
}
