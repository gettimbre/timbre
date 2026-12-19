//! Built-in post-quantum HTTPS edge crate for Timbre.
//!
//! Terminates TLS 1.3 (and optional TLS 1.2) using `rustls` with hybrid
//! provider selection (`rustls-graviola` on AVX2/ARMv8-CE CPUs with
//! automatic `aws-lc-rs` fallback so `X25519MLKEM768` stays active on every
//! supported CPU), true server-side PQ preference, hot-reloading PEM files,
//! self-signed certificate storage, and automatic ACME (`tls-alpn-01` and
//! `http-01`) certificate management.

#![warn(missing_docs)]

mod acceptor;
#[cfg(feature = "acme")]
mod acme;
mod config;
#[cfg(any(feature = "acme", feature = "fuzzing"))]
mod http_challenge;
mod probe;
mod provider;
mod reload;
mod store;
mod x509;

pub mod failures;
pub mod log_events;

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;

pub use acceptor::{ACME_TLS_ALPN, AlpnGuard, CertSlot, ChallengeStore, Http01Guard, TlsAcceptor};
#[cfg(feature = "acme")]
pub use acme::build_tls_alpn_challenge_cert;
pub use config::{
    AcmeChallenge, DEFAULT_HSTS_VALUE, LETS_ENCRYPT_PRODUCTION, LETS_ENCRYPT_STAGING, PqKxPolicy,
    TlsConfig, TlsMinVersion, TlsMode, TlsProviderChoice,
};
pub use probe::{ProbeResponse, parse_http_response, probe_https};
pub use provider::{
    SelectedProvider, graviola_cpu_supported, has_hardware_aes, is_pq_group, select_provider,
};
pub use store::LoadedCert;
pub use x509::{CertValidity, parse_validity};

use crate::failures::TlsFailure;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use timbre_edge_http::TransportAcceptor;
use timbre_kernel::{Ctx, Fallible, log};

/// Prepared TLS state ready to hand its [`TransportAcceptor`] to `edge/http`
/// and start any background reload, ACME or HTTP-01 challenge tasks.
pub struct PreparedTls {
    /// Transport acceptor passed to `timbre_edge_http::serve_with_acceptor`.
    pub acceptor: Arc<dyn TransportAcceptor>,
    /// Selected crypto provider metadata.
    pub provider: SelectedProvider,
    /// Shared certificate slot (for tests or runtime inspection).
    pub cert_slot: Arc<CertSlot>,
    /// Shared challenge registry (`tls-alpn-01` and `http-01`).
    pub challenges: Arc<ChallengeStore>,
    /// Optional bound HTTP-01 listener address (when `challenge = "http-01"`).
    pub http_challenge_addr: Option<std::net::SocketAddr>,
    background: Option<BackgroundPlan>,
}

enum BackgroundPlan {
    ManualReload {
        provider: Arc<rustls::crypto::CryptoProvider>,
        cert_slot: Arc<CertSlot>,
        cert_path: std::path::PathBuf,
        key_path: std::path::PathBuf,
        interval: std::time::Duration,
        chain_der: Vec<Vec<u8>>,
        initial_stamps: reload::PairStamps,
    },
    #[cfg(feature = "acme")]
    Acme {
        config: Box<TlsConfig>,
        https_provider: Arc<rustls::crypto::CryptoProvider>,
        acme_provider: Arc<rustls::crypto::CryptoProvider>,
        cert_slot: Arc<CertSlot>,
        challenges: Arc<ChallengeStore>,
        cached: Option<LoadedCert>,
        http_listener: Option<tokio::net::TcpListener>,
    },
}

impl PreparedTls {
    /// Spawn background certificate reload, ACME renewal and HTTP-01 challenge
    /// tasks bound to `ctx.shutdown()`.
    pub fn spawn_background(mut self, ctx: &Ctx) {
        let Some(plan) = self.background.take() else {
            return;
        };
        match plan {
            BackgroundPlan::ManualReload {
                provider,
                cert_slot,
                cert_path,
                key_path,
                interval,
                chain_der,
                initial_stamps,
            } => {
                let task_ctx = ctx.clone();
                tokio::spawn(async move {
                    reload::watch_manual_cert(
                        task_ctx,
                        provider,
                        cert_slot,
                        cert_path,
                        key_path,
                        interval,
                        chain_der,
                        initial_stamps,
                    )
                    .await;
                });
            }
            #[cfg(feature = "acme")]
            BackgroundPlan::Acme {
                config,
                https_provider,
                acme_provider,
                cert_slot,
                challenges,
                cached,
                http_listener,
            } => {
                if let Some(listener) = http_listener {
                    let http_ctx = ctx.clone();
                    let http_challenges = Arc::clone(&challenges);
                    let redirect = config
                        .http_redirect
                        .then(|| config.domains.first().cloned())
                        .flatten();
                    tokio::spawn(async move {
                        http_challenge::serve_http_challenge(
                            http_ctx,
                            listener,
                            http_challenges,
                            redirect,
                        )
                        .await;
                    });
                }
                let acme_ctx = ctx.clone();
                tokio::spawn(async move {
                    acme::run_acme_loop(
                        acme_ctx,
                        *config,
                        https_provider,
                        acme_provider,
                        cert_slot,
                        challenges,
                        cached,
                    )
                    .await;
                });
            }
        }
    }
}

/// Validate, select provider, load/generate the initial certificate, bind any
/// `http-01` challenge listener, and build a [`PreparedTls`] ready to serve.
///
/// # Errors
/// Returns `tls.*` failures if config, provider, certificates, keys or challenge
/// listener cannot be initialized.
pub async fn prepare(ctx: &Ctx, config: &TlsConfig) -> Fallible<PreparedTls> {
    let config = config.clone().validate()?;
    let selected = select_provider(ctx, config.provider, config.pq_kx, config.min_version)?;
    let acme_provider = provider::build_acme_provider(config.provider)?;
    let challenges = Arc::new(ChallengeStore::default());
    let warned = AtomicBool::new(false);

    match config.mode {
        TlsMode::Manual => {
            prepare_manual(ctx, &config, selected, acme_provider, challenges, &warned)
        }
        TlsMode::SelfSigned => {
            prepare_self_signed(ctx, &config, selected, acme_provider, challenges, &warned)
        }
        TlsMode::Acme => {
            prepare_acme(ctx, &config, selected, acme_provider, challenges, &warned).await
        }
    }
}

fn prepare_manual(
    ctx: &Ctx,
    config: &TlsConfig,
    selected: SelectedProvider,
    acme_provider: Arc<rustls::crypto::CryptoProvider>,
    challenges: Arc<ChallengeStore>,
    warned: &AtomicBool,
) -> Fallible<PreparedTls> {
    let cert_path = config.cert_file.clone().ok_or_else(|| {
        TlsFailure::InvalidConfig {
            reason: "`cert_file` is required for manual mode".to_owned(),
        }
        .boxed()
    })?;
    let key_path = config.key_file.clone().ok_or_else(|| {
        TlsFailure::InvalidConfig {
            reason: "`key_file` is required for manual mode".to_owned(),
        }
        .boxed()
    })?;
    let initial_stamps = reload::pair_stamps(&cert_path, &key_path);
    let loaded = store::load_pem_pair(ctx, &selected.provider, &cert_path, &key_path, warned)?;
    log!(
        ctx,
        info,
        log_events::CERT_LOADED,
        mode = "manual",
        cert = cert_path.display().to_string(),
    );
    let cert_slot = Arc::new(CertSlot::new(Arc::clone(&loaded.certified_key)));
    let acceptor: Arc<dyn TransportAcceptor> = Arc::new(TlsAcceptor::new(
        ctx.clone(),
        &selected.provider,
        acme_provider,
        Arc::clone(&cert_slot),
        Arc::clone(&challenges),
        config.pq_kx,
        config.min_version,
        config.hsts_header(),
    )?);
    let background = (!config.reload_interval.is_zero()).then(|| BackgroundPlan::ManualReload {
        provider: Arc::clone(&selected.provider),
        cert_slot: Arc::clone(&cert_slot),
        cert_path,
        key_path,
        interval: config.reload_interval,
        chain_der: loaded.chain_der,
        initial_stamps,
    });
    Ok(PreparedTls {
        acceptor,
        provider: selected,
        cert_slot,
        challenges,
        http_challenge_addr: None,
        background,
    })
}

fn prepare_self_signed(
    ctx: &Ctx,
    config: &TlsConfig,
    selected: SelectedProvider,
    acme_provider: Arc<rustls::crypto::CryptoProvider>,
    challenges: Arc<ChallengeStore>,
    warned: &AtomicBool,
) -> Fallible<PreparedTls> {
    #[cfg(feature = "acme")]
    {
        let loaded = store::load_or_create_self_signed(ctx, &selected.provider, config, warned)?;
        log!(
            ctx,
            info,
            log_events::CERT_LOADED,
            mode = "self_signed",
            hosts = config.self_signed_hosts.join(",").as_str(),
        );
        let cert_slot = Arc::new(CertSlot::new(Arc::clone(&loaded.certified_key)));
        let acceptor: Arc<dyn TransportAcceptor> = Arc::new(TlsAcceptor::new(
            ctx.clone(),
            &selected.provider,
            acme_provider,
            Arc::clone(&cert_slot),
            Arc::clone(&challenges),
            config.pq_kx,
            config.min_version,
            config.hsts_header(),
        )?);
        Ok(PreparedTls {
            acceptor,
            provider: selected,
            cert_slot,
            challenges,
            http_challenge_addr: None,
            background: None,
        })
    }
    #[cfg(not(feature = "acme"))]
    {
        let _ = (ctx, config, selected, acme_provider, challenges, warned);
        Err(TlsFailure::ProviderUnavailable {
            reason: "`mode = \"self_signed\"` requires the `acme` feature (rcgen)".to_owned(),
        }
        .boxed())
    }
}

#[cfg(feature = "acme")]
async fn prepare_acme(
    ctx: &Ctx,
    config: &TlsConfig,
    selected: SelectedProvider,
    acme_provider: Arc<rustls::crypto::CryptoProvider>,
    challenges: Arc<ChallengeStore>,
    warned: &AtomicBool,
) -> Fallible<PreparedTls> {
    let cached = acme::load_cached_cert(ctx, &selected.provider, config, warned);
    let initial = if let Some(cert) = &cached {
        log!(
            ctx,
            info,
            log_events::CERT_LOADED,
            mode = "acme_cached",
            domains = config.domains.join(",").as_str(),
        );
        cert.clone()
    } else {
        log!(
            ctx,
            info,
            log_events::CERT_LOADED,
            mode = "acme_bootstrap",
            domains = config.domains.join(",").as_str(),
        );
        store::generate_ephemeral_self_signed(&selected.provider, &config.domains)?
    };
    let (http_listener, http_challenge_addr) = if config.challenge == AcmeChallenge::Http01 {
        let listener =
            http_challenge::bind_http_challenge(ctx, &config.http_challenge_listen).await?;
        let addr = listener.local_addr().ok();
        (Some(listener), addr)
    } else {
        (None, None)
    };
    let cert_slot = Arc::new(CertSlot::new(Arc::clone(&initial.certified_key)));
    let acceptor: Arc<dyn TransportAcceptor> = Arc::new(TlsAcceptor::new(
        ctx.clone(),
        &selected.provider,
        Arc::clone(&acme_provider),
        Arc::clone(&cert_slot),
        Arc::clone(&challenges),
        config.pq_kx,
        config.min_version,
        config.hsts_header(),
    )?);
    let https_provider = Arc::clone(&selected.provider);
    let bg_cert_slot = Arc::clone(&cert_slot);
    let bg_challenges = Arc::clone(&challenges);
    Ok(PreparedTls {
        acceptor,
        provider: selected,
        cert_slot,
        challenges,
        http_challenge_addr,
        background: Some(BackgroundPlan::Acme {
            config: Box::new(config.clone()),
            https_provider,
            acme_provider,
            cert_slot: bg_cert_slot,
            challenges: bg_challenges,
            cached,
            http_listener,
        }),
    })
}

#[cfg(not(feature = "acme"))]
#[expect(
    clippy::unused_async,
    reason = "matches the async signature when the acme feature is compiled in"
)]
async fn prepare_acme(
    _ctx: &Ctx,
    _config: &TlsConfig,
    _selected: SelectedProvider,
    _acme_provider: Arc<rustls::crypto::CryptoProvider>,
    _challenges: Arc<ChallengeStore>,
    _warned: &AtomicBool,
) -> Fallible<PreparedTls> {
    Err(TlsFailure::ProviderUnavailable {
        reason: "`mode = \"acme\"` requires the `acme` feature".to_owned(),
    }
    .boxed())
}
