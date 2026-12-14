//! `Entities::archive`: copy a provider's full original into the library
//! import directory, index it and pin it as the entity's local source.
//!
//! Only an item whose source set `archivable` and whose origin link delivers
//! plain bytes qualifies; timed, DRM and preview streams never do.

use crate::config::shared_db;
use crate::failures::EntitiesFailure;
use crate::log_events::{ARCHIVE_REFUSED, ARCHIVED};
use crate::service::materialize_impl;
use crate::store;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use timbre_kernel::catalog::Catalog;
use timbre_kernel::entities::{Archived, SourceLinkUpsert};
use timbre_kernel::entity::{Delivery, EntityKind, EntityRef, LinkOrigin, Retention};
use timbre_kernel::identity::UserName;
use timbre_kernel::media::ByteSpan;
use timbre_kernel::providers::{ByteSource, Opened, Providers};
use timbre_kernel::{Ctx, Failure, Fallible, Permission, log};

/// Archiving writes into the library every user shares.
pub(crate) const ARCHIVE: Permission = Permission::new("entities.archive");

/// Largest original accepted for archiving (4 GiB).
const MAX_ARCHIVE_BYTES: u64 = 4 << 30;

fn forbidden(reason: &'static str) -> Box<dyn Failure> {
    EntitiesFailure::ArchiveForbidden(reason).boxed()
}

fn failed(reason: &'static str) -> Box<dyn Failure> {
    EntitiesFailure::ArchiveFailed(reason).boxed()
}

pub(crate) async fn archive(ctx: &Ctx, user: &UserName, id: &str) -> Fallible<Archived> {
    let result = run(ctx, user, id).await;
    match &result {
        Ok(done) => log!(
            ctx,
            info,
            ARCHIVED,
            user = user.as_str(),
            entity = done.canonical_id.as_str(),
            track = done.track_id.as_str(),
            bytes = done.bytes,
            reused = done.reused
        ),
        Err(failure) => log!(
            ctx,
            info,
            ARCHIVE_REFUSED,
            user = user.as_str(),
            entity = id,
            code = failure.code().as_str()
        ),
    }
    result
}

async fn run(ctx: &Ctx, user: &UserName, id: &str) -> Fallible<Archived> {
    if !ctx.principal().is_some_and(|p| p.has(ARCHIVE)) {
        ctx.deny_permission(ARCHIVE);
        return Err(EntitiesFailure::Forbidden.boxed());
    }
    let entity_ref = EntityRef::parse_wire(EntityKind::Track, id)
        .ok()
        .filter(|r| !r.is_local())
        .ok_or_else(|| {
            EntitiesFailure::InvalidInput("Only remote tracks can be archived.").boxed()
        })?;
    // Downloading is explicit intent, so the entity becomes durable first.
    let canonical = materialize_impl(ctx, user, vec![entity_ref.clone()], Retention::Durable)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| EntitiesFailure::NotFound("Entity not found.").boxed())?;
    check_archivable(ctx, user, &canonical, &entity_ref)?;
    let catalog = ctx
        .ports()
        .get::<dyn Catalog>()
        .ok_or_else(|| EntitiesFailure::CatalogUnavailable.boxed())?;
    let dir_ctx = ctx.clone();
    let dir_catalog = Arc::clone(&catalog);
    let import_dir = ctx
        .blocking(move || dir_catalog.import_dir(&dir_ctx))
        .await??
        .ok_or_else(|| EntitiesFailure::ArchiveDisabled.boxed())?;
    let providers = ctx
        .ports()
        .get::<dyn Providers>()
        .ok_or_else(|| EntitiesFailure::ProvidersUnavailable.boxed())?;
    let opened = providers
        .open(
            ctx,
            user,
            entity_ref.clone(),
            Vec::new(),
            std::time::Duration::ZERO,
        )
        .await?;
    let Opened::Bytes(source) = opened else {
        return Err(forbidden("Only byte streams can be archived."));
    };
    let size = source.meta().size;
    if size == 0 || size > MAX_ARCHIVE_BYTES {
        return Err(failed("The source reported an unusable size."));
    }
    let target = target_path(&import_dir, &entity_ref, &source.meta().container);
    let reused = std::fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() == size);
    if !reused {
        download(ctx, source.as_ref(), &target, size).await?;
    }
    let index_ctx = ctx.clone();
    let index_path = target.clone();
    let track_id = ctx
        .blocking(move || catalog.index_imported(&index_ctx, &index_path))
        .await??;
    let Some(track_id) = track_id else {
        let _ = std::fs::remove_file(&target);
        return Err(failed("The archived file could not be indexed as audio."));
    };
    let local = EntityRef::local(EntityKind::Track, &track_id)
        .map_err(|_| failed("The library returned an invalid track id."))?;
    let quality = source.meta().codec.clone();
    let link_ctx = ctx.clone();
    let link_user = user.clone();
    let link_canonical = canonical.clone();
    ctx.blocking(move || {
        crate::manual::upsert_source_link(
            &link_ctx,
            &SourceLinkUpsert {
                user: &link_user,
                canonical_id: &link_canonical,
                source: &local,
                delivery: Delivery::Bytes,
                origin: LinkOrigin::User,
                key_value: "archive",
                quality_hint: Some(&quality),
            },
        )
    })
    .await??;
    Ok(Archived {
        canonical_id: canonical,
        track_id,
        bytes: size,
        reused,
    })
}

fn check_archivable(ctx: &Ctx, user: &UserName, canonical: &str, origin: &EntityRef) -> Fallible {
    let stored = shared_db(ctx)?
        .get(ctx)?
        .read(|sql| store::load_one(sql, user.as_str(), canonical))?
        .ok_or_else(|| EntitiesFailure::NotFound("Entity not found.").boxed())?;
    let entity = stored.entity;
    if !entity.snapshot.archivable {
        return Err(forbidden("The source does not allow archiving this item."));
    }
    if entity.snapshot.meta.preview.is_some_and(|p| p.is_preview) {
        return Err(forbidden("A preview cannot be archived."));
    }
    let bytes_origin = entity.sources.iter().any(|link| {
        link.origin == LinkOrigin::Origin
            && link.source == origin.source
            && link.native == origin.native
            && link.delivery == Delivery::Bytes
    });
    if !bytes_origin {
        return Err(forbidden("Only byte streams can be archived."));
    }
    Ok(())
}

/// `<import_dir>/<provider>/<native>.<ext>`; native ids are path-safe by
/// construction, a leading dot only gets a prefix so the file is not hidden.
fn target_path(dir: &Path, entity: &EntityRef, container: &str) -> PathBuf {
    let ext: String = container
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    let ext = if ext.is_empty() {
        "bin".to_owned()
    } else {
        ext
    };
    let native = entity.native.as_str();
    let stem = if native.starts_with('.') {
        format!("_{native}")
    } else {
        native.to_owned()
    };
    dir.join(entity.source.as_str())
        .join(format!("{stem}.{ext}"))
}

async fn download(ctx: &Ctx, source: &dyn ByteSource, target: &Path, size: u64) -> Fallible {
    let span = ByteSpan::new(0, size.saturating_sub(1))
        .ok_or_else(|| failed("The source reported an unusable size."))?;
    let partial = target.with_extension("part");
    let open_path = partial.clone();
    let mut file = ctx
        .blocking(move || -> Fallible<File> {
            if let Some(parent) = open_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|_| failed("Writing the archive failed."))?;
            }
            File::create(&open_path).map_err(|_| failed("Writing the archive failed."))
        })
        .await??;
    let mut body = source.read(ctx, span).await?;
    let mut written: u64 = 0;
    while let Some(chunk) = std::future::poll_fn(|cx| body.as_mut().poll_chunk(cx)).await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(failure) => {
                let _ = std::fs::remove_file(&partial);
                return Err(failure);
            }
        };
        written = written.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if written > size {
            break;
        }
        file = ctx
            .blocking(move || -> Fallible<File> {
                file.write_all(&chunk)
                    .map_err(|_| failed("Writing the archive failed."))?;
                Ok(file)
            })
            .await??;
    }
    if written != size {
        let _ = std::fs::remove_file(&partial);
        return Err(failed(
            "The source delivered a different length than announced.",
        ));
    }
    let final_path = target.to_path_buf();
    ctx.blocking(move || -> Fallible {
        file.sync_all()
            .map_err(|_| failed("Writing the archive failed."))?;
        drop(file);
        std::fs::rename(&partial, &final_path).map_err(|_| failed("Writing the archive failed."))
    })
    .await?
}
