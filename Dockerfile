# syntax=docker/dockerfile:1.12
#
# `docker build .` compiles the server from this checkout. The release
# workflow builds `--target release` instead, which packs the binaries it
# already compiled natively per architecture into dist/<arch>/timbre.

# The release workflow builds the Linux archives in this same image, so a
# binary needs no glibc newer than Debian 12's.
ARG RUST_IMAGE=rust:1.100.0-slim-bookworm@sha256:bb875b0f8ce726053e259034848c471840e96bfe591fd52556178ae9a05e6126
# glibc and libgcc only: no shell, no package manager.
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG BUSYBOX_IMAGE=busybox:1.37.0-musl@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478

# The runtime has no shell to create its directories; they are made here, on
# the build platform, so a multi-arch build needs no emulation.
FROM --platform=$BUILDPLATFORM ${BUSYBOX_IMAGE} AS state
RUN mkdir -p /state/var/lib/timbre /state/srv/music

FROM ${RUST_IMAGE} AS build
# The image already carries this toolchain; naming it keeps rustup from
# fetching the rustfmt and clippy components rust-toolchain.toml lists.
ENV RUSTUP_TOOLCHAIN=1.100.0
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release --locked --bin timbre \
    && cp target/release/timbre /timbre

FROM ${RUNTIME_IMAGE} AS runtime
COPY --from=state /state/srv/ /srv/
COPY --from=state --chown=10001:10001 --chmod=0700 /state/var/lib/timbre/ /var/lib/timbre/
# No config file is needed: these defaults reach every section through the
# environment, and a missing TIMBRE_CONFIG file reads as an empty one.
# Environment values win over the file, so change them with `-e`.
ENV TIMBRE_CONFIG=/var/lib/timbre/timbre.toml \
    TIMBRE_SERVER__DATA_DIR=/var/lib/timbre \
    TIMBRE_HTTP__LISTEN='["0.0.0.0:4533"]' \
    TIMBRE_LIBRARY__ROOTS='["/srv/music"]'
WORKDIR /var/lib/timbre
USER 10001:10001
EXPOSE 4533
VOLUME ["/var/lib/timbre"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD ["timbre", "health"]
ENTRYPOINT ["timbre"]
CMD ["serve"]

FROM runtime AS release
ARG TARGETARCH
COPY --chmod=0755 dist/${TARGETARCH}/timbre /usr/local/bin/timbre

FROM runtime AS source
COPY --from=build /timbre /usr/local/bin/timbre
