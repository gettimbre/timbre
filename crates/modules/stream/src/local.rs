//! Opening local catalog audio files and linked local copies of remote tracks.

use crate::direct::DirectAsset;
use crate::failures::StreamFailure;
use crate::permits::{PermitPool, permit_key, principal_user};
use crate::{local_link, require_catalog};
use std::sync::Arc;
use std::time::Instant;
use timbre_kernel::media::Asset;
use timbre_kernel::{Ctx, Fallible};

/// Open the local file linked onto remote `track_id`, or `None` to stream remotely.
pub(crate) async fn open_linked(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    track_id: &str,
) -> Fallible<Option<Box<dyn Asset>>> {
    let Some(local) = local_link::linked_local(ctx, track_id).await else {
        return Ok(None);
    };
    match open_local(ctx, direct_pool, local.clone()).await {
        Ok(asset) => {
            local_link::note_substitution(ctx, track_id, &local);
            Ok(Some(asset))
        }
        Err(failure) if local_link::falls_back(&*failure) => Ok(None),
        Err(failure) => Err(failure),
    }
}

pub(crate) async fn open_local(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    track_id: String,
) -> Fallible<Box<dyn Asset>> {
    let started = Instant::now();
    let catalog = require_catalog(ctx)?;
    let key = permit_key(ctx);
    let user = principal_user(ctx);
    let permit = direct_pool.acquire(ctx, &key)?;
    let hold = Arc::clone(&permit);

    let blocking_ctx = ctx.clone();
    let blocking_track = track_id.clone();
    let (open_res, _hold) = ctx
        .blocking(move || {
            let result = (|| {
                let opened = catalog.open_media(&blocking_ctx, &blocking_track)?;
                let fs_meta = opened
                    .file
                    .metadata()
                    .map_err(|e| StreamFailure::Io(e).boxed())?;
                Ok((opened, fs_meta))
            })();
            // Tuple drops left-to-right on cancellation, closing `File`
            // before `hold` returns the permit.
            (result, hold)
        })
        .await?;
    let (opened, fs_meta) = open_res?;

    let asset = DirectAsset::from_opened(
        ctx.clone(),
        started,
        opened,
        &fs_meta,
        track_id,
        user,
        permit,
    );
    Ok(Box::new(asset) as Box<dyn Asset>)
}
