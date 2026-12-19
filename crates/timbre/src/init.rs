//! `timbre init`: write a starter `timbre.toml`, prepare the owner-only data
//! directory, validate the config against every compiled module, and optionally
//! create an admin user and device key through the kernel command table.

mod render;

use crate::failures::TimbreFailure;
use crate::log_events::{INIT_COMPLETED, USAGE};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use timbre_edge_config::Config;
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, LogFilter, Logger, ThreadRuntime, log};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InitTls {
    None,
    SelfSigned,
    Acme,
    Manual,
}

impl InitTls {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SelfSigned => "self_signed",
            Self::Acme => "acme",
            Self::Manual => "manual",
        }
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "none" => Some(Self::None),
            "self-signed" | "self_signed" => Some(Self::SelfSigned),
            "acme" => Some(Self::Acme),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

pub(super) struct InitOptions {
    pub(super) output: PathBuf,
    pub(super) music: Vec<String>,
    pub(super) data_dir: String,
    pub(super) listen: Option<String>,
    pub(super) tls: InitTls,
    pub(super) domains: Vec<String>,
    pub(super) contact: Option<String>,
    pub(super) challenge: String,
    pub(super) cert: Option<String>,
    pub(super) key: Option<String>,
    pub(super) admin: Option<String>,
    pub(super) device: Option<String>,
    pub(super) force: bool,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            output: timbre_edge_config::default_config_path(),
            music: Vec::new(),
            data_dir: timbre_edge_config::default_data_dir()
                .to_string_lossy()
                .into_owned(),
            listen: None,
            tls: InitTls::SelfSigned,
            domains: Vec::new(),
            contact: None,
            challenge: "tls-alpn-01".to_owned(),
            cert: None,
            key: None,
            admin: None,
            device: None,
            force: false,
        }
    }
}

impl InitOptions {
    pub(super) fn effective_listen(&self) -> &str {
        if let Some(listen) = self.listen.as_deref() {
            listen
        } else if self.tls == InitTls::Acme {
            "0.0.0.0:443"
        } else {
            "127.0.0.1:4533"
        }
    }
}

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest).await })
}

async fn execute(ctx: &Ctx, args: &[String]) -> Fallible {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_help(ctx)?;
        return Ok(());
    }
    let mut opts =
        if args.is_empty() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            render::prompt_interactive(ctx)?
        } else {
            parse_args(ctx, args)?
        };
    validate_options(ctx, &mut opts)?;
    if !opts.force && std::fs::symlink_metadata(&opts.output).is_ok() {
        return usage(
            ctx,
            &format!(
                "{} exists; pass --force to replace it",
                opts.output.display()
            ),
        );
    }
    if let Ok(meta) = std::fs::symlink_metadata(&opts.output)
        && render::is_link_or_reparse(&meta)
    {
        return Err(init_err("refusing to overwrite a symbolic link"));
    }

    let rendered = render::render_toml(&opts);
    let tmp = render::write_temp_config(&opts.output, rendered.as_bytes())?;
    let validated = match validate_generated(&tmp) {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    };
    if let Err(err) = render::install_config(&tmp, &opts.output, opts.force) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    let db_path = Path::new(&opts.data_dir).join("timbre.db");
    crate::prepare_data_dir(ctx, &db_path)?;

    if let Some(admin) = opts.admin.as_deref() {
        provision_admin(validated, admin, opts.device.as_deref()).await?;
    }

    log!(
        ctx,
        info,
        INIT_COMPLETED,
        config = opts.output.display().to_string(),
        data_dir = opts.data_dir.as_str(),
        tls = opts.tls.as_str(),
    );
    ctx.say(format_args!(
        "Wrote {} (data_dir={}, tls={}).",
        opts.output.display(),
        opts.data_dir,
        opts.tls.as_str()
    ))?;
    ctx.say(format_args!(
        "Next: timbre --config {} serve  (or run `timbre doctor` to verify)",
        opts.output.display()
    ))?;
    Ok(())
}

fn print_help(ctx: &Ctx) -> Fallible {
    ctx.say(format_args!("usage: timbre init [OPTIONS]"))?;
    ctx.say(format_args!(
        "  --output <path>       Config file path (default: XDG config dir)"
    ))?;
    ctx.say(format_args!(
        "  --data-dir <dir>      Data directory (default: XDG data dir)"
    ))?;
    ctx.say(format_args!(
        "  --music <dir>         Music library directory (repeatable)"
    ))?;
    ctx.say(format_args!(
        "  --listen <addr>       Listen address (default: 127.0.0.1:4533)"
    ))?;
    ctx.say(format_args!(
        "  --tls <mode>          self-signed | acme | manual | none"
    ))?;
    ctx.say(format_args!(
        "  --domain <host>       ACME or self-signed hostname (repeatable)"
    ))?;
    ctx.say(format_args!("  --contact <email>     ACME contact email"))?;
    ctx.say(format_args!(
        "  --challenge <type>    tls-alpn-01 | http-01"
    ))?;
    ctx.say(format_args!(
        "  --cert <path>         TLS certificate PEM (manual mode)"
    ))?;
    ctx.say(format_args!(
        "  --key <path>          TLS private key PEM (manual mode)"
    ))?;
    ctx.say(format_args!(
        "  --admin <user>        Create initial admin user"
    ))?;
    ctx.say(format_args!(
        "  --device <label>      Issue initial device key for --admin"
    ))?;
    ctx.say(format_args!(
        "  --force               Overwrite an existing config file"
    ))?;
    Ok(())
}

fn parse_args(ctx: &Ctx, args: &[String]) -> Fallible<InitOptions> {
    let mut opts = InitOptions::default();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--force" => opts.force = true,
            "--output" => opts.output = PathBuf::from(need_value(ctx, flag, iter.next())?),
            "--music" => opts.music.push(need_value(ctx, flag, iter.next())?),
            "--data-dir" => opts.data_dir = need_value(ctx, flag, iter.next())?,
            "--listen" => opts.listen = Some(need_value(ctx, flag, iter.next())?),
            "--tls" => {
                let raw = need_value(ctx, flag, iter.next())?;
                opts.tls = InitTls::parse(&raw).ok_or_else(|| {
                    usage_err(
                        ctx,
                        &format!(
                            "unknown `--tls` mode `{raw}` (use none, self-signed, acme, manual)"
                        ),
                    )
                })?;
            }
            "--domain" => opts.domains.push(need_value(ctx, flag, iter.next())?),
            "--contact" => opts.contact = Some(need_value(ctx, flag, iter.next())?),
            "--challenge" => opts.challenge = need_value(ctx, flag, iter.next())?,
            "--cert" => opts.cert = Some(need_value(ctx, flag, iter.next())?),
            "--key" => opts.key = Some(need_value(ctx, flag, iter.next())?),
            "--admin" => opts.admin = Some(need_value(ctx, flag, iter.next())?),
            "--device" => opts.device = Some(need_value(ctx, flag, iter.next())?),
            other => {
                return Err(usage_err(
                    ctx,
                    &format!(
                        "unknown argument `{other}`; usage: timbre init [--output <path>] [--music <dir>] [--data-dir <dir>] [--listen <addr>] [--tls <none|self-signed|acme|manual>] [--domain <host>] [--contact <email>] [--challenge <tls-alpn-01|http-01>] [--cert <path>] [--key <path>] [--admin <user>] [--device <label>] [--force]"
                    ),
                ));
            }
        }
    }
    Ok(opts)
}

fn need_value(ctx: &Ctx, flag: &str, value: Option<&String>) -> Fallible<String> {
    match value {
        Some(v) if !v.is_empty() => Ok(v.clone()),
        _ => Err(usage_err(ctx, &format!("`{flag}` requires a value"))),
    }
}

fn validate_options(ctx: &Ctx, opts: &mut InitOptions) -> Fallible {
    opts.domains.retain(|d| !d.trim().is_empty());
    if opts.device.is_some() && opts.admin.is_none() {
        return usage(ctx, "`--device` requires `--admin <username>`");
    }
    if opts.tls == InitTls::Acme && opts.domains.is_empty() {
        return usage(ctx, "`--tls acme` requires at least one `--domain <host>`");
    }
    if opts.tls == InitTls::Manual && (opts.cert.is_none() || opts.key.is_none()) {
        return usage(ctx, "`--tls manual` requires both `--cert` and `--key`");
    }
    if !matches!(opts.challenge.as_str(), "tls-alpn-01" | "http-01") {
        return usage(ctx, "`--challenge` must be `tls-alpn-01` or `http-01`");
    }
    if opts.admin.is_some()
        && ctx
            .kernel()
            .find_command(&["user".to_owned(), "add".to_owned()])
            .is_none()
    {
        return Err(init_err(
            "`--admin` requires the `auth` module to be built in",
        ));
    }
    if opts.device.is_some()
        && ctx
            .kernel()
            .find_command(&["device".to_owned(), "issue".to_owned()])
            .is_none()
    {
        return Err(init_err(
            "`--device` requires the `auth` module to be built in",
        ));
    }
    Ok(())
}

fn validate_generated(tmp_path: &Path) -> Fallible<Config> {
    let loaded = Config::load_file_only(tmp_path)?;
    let mut registry = crate::modules::registry()?;
    crate::commands::register(&mut registry)?;
    let resources = crate::runtime_resources(loaded)?;
    let kernel = registry.finish_with_resources(
        Logger::stdout(LogFilter::parse("error").unwrap_or_default()),
        Arc::new(ThreadRuntime::new()),
        resources,
    );
    kernel.check_config()?;
    // Reload strictly from the still-private temp file so `provision_admin`
    // uses the exact file-only config without TIMBRE_* env interference or
    // post-install TOCTOU.
    Config::load_file_only(tmp_path)
}

async fn provision_admin(config: Config, admin: &str, device: Option<&str>) -> Fallible {
    let mut registry = crate::modules::registry()?;
    crate::commands::register(&mut registry)?;
    let resources = crate::runtime_resources(config)?;
    let kernel = registry.finish_with_resources(
        Logger::stdout(LogFilter::parse("warn").unwrap_or_default()),
        Arc::new(ThreadRuntime::new()),
        resources,
    );
    kernel.check_config()?;
    let fresh_ctx = Ctx::root(&kernel).for_cli();
    let user_args = vec![
        "user".to_owned(),
        "add".to_owned(),
        admin.to_owned(),
        "--admin".to_owned(),
    ];
    let Some((user_cmd, user_rest)) = kernel.find_command(&user_args) else {
        return Err(init_err(
            "`--admin` requires the `auth` module to be built in",
        ));
    };
    let outcome = async {
        user_cmd(fresh_ctx.clone(), user_rest).await?;
        if let Some(label) = device {
            let dev_args = vec![
                "device".to_owned(),
                "issue".to_owned(),
                admin.to_owned(),
                label.to_owned(),
            ];
            let Some((dev_cmd, dev_rest)) = kernel.find_command(&dev_args) else {
                return Err(init_err(
                    "`--device` requires the `auth` module to be built in",
                ));
            };
            dev_cmd(fresh_ctx.clone(), dev_rest).await?;
        }
        Ok(())
    }
    .await;
    kernel.flush_log();
    outcome
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    Err(usage_err(ctx, reason))
}

pub(super) fn usage_err(ctx: &Ctx, reason: &str) -> Box<dyn Failure> {
    log!(ctx, error, USAGE, reason = reason);
    Box::new(TimbreFailure::Usage)
}

pub(super) fn init_err(reason: &str) -> Box<dyn Failure> {
    Box::new(TimbreFailure::Init {
        reason: reason.to_owned(),
    })
}
