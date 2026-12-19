//! The `timbre db` commands: check, backup, prune. The command table calls
//! these through `commands.rs`; every one runs on the database the process
//! opened and migrated once, so a `db` command never opens the file again.

use crate::failures::TimbreFailure;
use crate::log_events::{DB_CHECK, USAGE};
use std::path::Path;
use timbre_kernel::{Ctx, Failure, Fallible, Kernel, log};

/// A bad word -- an unknown verb, a missing target, an existing destination
/// without `--force` -- is a usage error: one `timbre.usage` line, exit 2,
/// never a `db_check`/`db_backup` line and never `timbre.command_failed`.
fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    log!(ctx, error, USAGE, reason = reason);
    Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>)
}

/// The verb under `db` that the command table does not know: the bare `db`
/// entry receives it.
pub(crate) fn unknown_verb(ctx: &Ctx, verb: &str) -> Fallible {
    if matches!(verb, "-h" | "--help") {
        ctx.say(format_args!("usage: timbre db <check|backup|prune>"))?;
        ctx.say(format_args!(
            "  check              run SQLite's integrity check"
        ))?;
        ctx.say(format_args!(
            "  backup <file>      copy the database (--force to overwrite)"
        ))?;
        ctx.say(format_args!(
            "  prune [--yes]      list or drop tables no module owns"
        ))?;
        return Ok(());
    }
    if verb.is_empty() {
        return usage(ctx, "usage: timbre db <check|backup|prune>");
    }
    usage(
        ctx,
        format!("unknown db command `{verb}`; try check, backup or prune").as_str(),
    )
}

/// Refuse to silently create a brand-new empty `./data/timbre.db` in CWD when
/// no config file was loaded, `TIMBRE_SERVER__DATA_DIR` was not set, and no
/// database file exists yet.
pub(crate) fn ensure_db_target_configured(
    ctx: &Ctx,
    shared: &timbre_edge_sqlite::SharedDatabase,
) -> Fallible {
    let db_path = shared.path();
    if db_path.exists() {
        return Ok(());
    }
    let has_config = ctx
        .resource::<timbre_edge_config::Config>()
        .is_some_and(|cfg| cfg.path().is_some());
    let has_env_dir =
        std::env::var_os("TIMBRE_SERVER__DATA_DIR").is_some_and(|val| !val.is_empty());
    if has_config || has_env_dir {
        return Ok(());
    }
    let searched: Vec<String> = timbre_edge_config::search_paths()
        .into_iter()
        .map(|(_, path)| path.display().to_string())
        .collect();
    ctx.say(format_args!(
        "No Timbre config or database found (expected {}).",
        db_path.display()
    ))?;
    ctx.say(format_args!("Searched: {}", searched.join(", ")))?;
    ctx.say(format_args!(
        "fix: run `timbre init` or pass `--config <path>`."
    ))?;
    log!(
        ctx,
        error,
        crate::log_events::DATABASE_FAILED,
        code = "timbre.database_missing",
        path = db_path.display().to_string(),
        reason = "refusing to create an empty database without a config"
    );
    Err(Box::new(TimbreFailure::Reported) as Box<dyn Failure>)
}

/// `timbre db check`: report the integrity check.
/// A check that ran and found corruption exits 1 like any failed command; a
/// bad word after `check` is a usage error.
pub(crate) fn check(
    ctx: &Ctx,
    database: &timbre_edge_sqlite::Database,
    rest: &[String],
) -> Fallible {
    if let Some(word) = rest.first() {
        return usage(
            ctx,
            format!("`db check` takes no argument, not `{word}`").as_str(),
        );
    }
    match database.check() {
        Ok(()) => ctx.say(format_args!("Database integrity check passed.")),
        Err(failure) => {
            log!(
                ctx,
                error,
                DB_CHECK,
                ok = false,
                code = failure.code().as_str()
            );
            // The check ran and reported; `timbre.db_check` is the line and
            // the exit is 1 without a second `command_failed`.
            Err(Box::new(TimbreFailure::Reported) as Box<dyn Failure>)
        }
    }
}

/// `timbre db backup <file> [--force]`: `--force` is accepted in any
/// position; a destination that already exists without it, or a missing
/// target, is a usage error before anything is written.
pub(crate) fn backup(
    ctx: &Ctx,
    database: &timbre_edge_sqlite::Database,
    rest: &[String],
) -> Fallible {
    if has(rest, "--yes") {
        return usage(ctx, "`db backup` takes `--force`, not `--yes`");
    }
    let force = has(rest, "--force");
    // The target is the one word that is not a flag, in any position.
    let Some(target) = rest.iter().find(|word| !word.starts_with("--")) else {
        return usage(ctx, "usage: timbre db backup <file> [--force]");
    };
    let path = Path::new(target);
    // An existing destination without `--force` is a usage mistake, not a
    // failed copy (the edge refuses one too, for direct callers).
    if !force && std::fs::symlink_metadata(path).is_ok() {
        return usage(
            ctx,
            format!("{} exists; pass --force to replace it", path.display()).as_str(),
        );
    }
    database.backup(path, force)?;
    ctx.say(format_args!("Database backed up to {}.", path.display()))
}

/// `timbre db prune [--yes]`: `--yes` is accepted in any position; anything
/// else under `prune` is a usage error.
pub(crate) fn prune(
    ctx: &Ctx,
    kernel: &Kernel,
    database: &timbre_edge_sqlite::Database,
    rest: &[String],
) -> Fallible {
    if has(rest, "--force") {
        return usage(ctx, "`db prune` takes `--yes`, not `--force`");
    }
    let confirmed = has(rest, "--yes");
    let positional = rest.iter().filter(|word| !word.starts_with("--")).count();
    if positional > 0 {
        return usage(ctx, "usage: timbre db prune [--yes]");
    }
    let registered: Vec<&str> = kernel
        .migrations()
        .iter()
        .map(timbre_kernel::Migration::module)
        .collect();
    let unowned = database.owned_tables(&registered)?;
    let action = if confirmed {
        database.drop_tables(&unowned)?;
        "Dropped"
    } else {
        "Would drop"
    };
    if unowned.is_empty() {
        ctx.say(format_args!("{action} 0 unowned tables."))
    } else {
        ctx.say(format_args!(
            "{action} {} unowned tables: {}",
            unowned.len(),
            unowned.join(", ")
        ))
    }
}

/// Whether any word is exactly `flag`: `--force` and `--yes` are accepted in
/// any position, so no typo silently changes what runs.
fn has(words: &[String], flag: &str) -> bool {
    words.iter().any(|word| word == flag)
}
