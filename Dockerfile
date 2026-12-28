# syntax=docker/dockerfile:1

# ---- client: the Vite SPA the Rust binary embeds ----------------------------------------------
# Runs on the build machine's CPU ($BUILDPLATFORM): its output is plain files, the same for
# every target architecture. The Rust build only takes dist/spa.
FROM --platform=$BUILDPLATFORM oven/bun:1.5.0-slim AS client
WORKDIR /app
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile
# Only what the client build reads, so a change under crates/ keeps this stage cached.
COPY index.html vite.config.ts tsconfig.json ./
COPY scripts/precompress.ts ./scripts/
COPY src ./src
RUN bun run build:client

# ---- chef: the Rust toolchain with cargo-chef, which caches dependencies as their own layer -----
# No --platform here: buildx builds the Rust stages once per target architecture, so the binary
# matches the image. aws-lc-rs, the crypto library of rustls, compiles C code: the slim Rust image
# has the C compiler for it.
FROM lukemathwalker/cargo-chef:0.1.79-rust-1.100-slim AS chef
WORKDIR /app/crates

# ---- planner: the dependency recipe, which changes only with the manifests and Cargo.lock ------
FROM chef AS planner
COPY crates ./
RUN cargo chef prepare --recipe-path recipe.json

# ---- build: the single Rust binary (server + CLI + embedded SPA) ------------------------------
FROM chef AS build
# Cargo runs one compiler per CPU. On a machine with little memory, limit them with
# --build-arg CARGO_BUILD_JOBS=2.
ARG CARGO_BUILD_JOBS
# Every dependency is compiled here and stays cached until the recipe changes.
COPY --from=planner /app/crates/recipe.json ./
RUN cargo chef cook --release --locked -p powview-server --recipe-path recipe.json
COPY crates ./
COPY --from=client /app/dist/spa /app/dist/spa
RUN cargo build --release --locked -p powview-server

# ---- PostgreSQL 19 client tools ---------------------------------------------------------------
# pg_dump, pg_restore and psql 19 (they work with servers 14 to 19), from the PostgreSQL apt
# repository with the signing key checked by fingerprint. Only the three programs and the shared
# libraries they load are copied to the runtime image (the package pulls in Perl and more).
FROM debian:trixie-slim AS pgtools
RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl gpg; \
    . /etc/os-release; \
    install -d /usr/share/postgresql-common/pgdg; \
    curl -fsSL --output /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc https://www.postgresql.org/media/keys/ACCC4CF8.asc; \
    gpg --show-keys --with-colons /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc \
      | awk -F: '$1 == "fpr" { print $10; exit }' \
      | grep -qx 'B97B0AFCAA1A47F044F244A07FCC7D46ACCC4CF8'; \
    printf '%s\n' \
      'Types: deb' \
      'URIs: https://apt.postgresql.org/pub/repos/apt' \
      "Suites: ${VERSION_CODENAME}-pgdg" \
      'Components: main' \
      'Signed-By: /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc' \
      > /etc/apt/sources.list.d/pgdg.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends postgresql-client-19; \
    bin=/usr/lib/postgresql/19/bin; \
    # /lib is a link to /usr/lib in the runtime image, so libraries go to the real directory
    libdir=/usr/lib/$(uname -m)-linux-gnu; \
    mkdir -p /out$bin /out$libdir; \
    for tool in pg_dump pg_restore psql; do cp $bin/$tool /out$bin/; done; \
    # every shared library they need, except glibc itself (the runtime image has the same one)
    for tool in pg_dump pg_restore psql; do ldd $bin/$tool; done \
      | awk '$3 ~ /^\// { print $3 }' | sort -u \
      | grep -vE '/(libc|libm|libpthread|libdl|ld-linux[^/]*)\.so' \
      | while read -r lib; do cp -L "$lib" /out$libdir/; done; \
    /out$bin/pg_dump --version; \
    # the runtime image has no shell, so /data is created here, owned by the runtime user
    # (COPY --from keeps the owner)
    mkdir -p /out/data; \
    chown 1000:1000 /out/data

# ---- runtime: one binary on distroless --------------------------------------------------------
# cc-debian13 is the same Debian 13 userland as the pg tools above, but without a shell,
# package manager or the rest of the base image: about a third of debian:trixie-slim.
FROM gcr.io/distroless/cc-debian13 AS runtime
WORKDIR /app

LABEL org.opencontainers.image.source="https://github.com/powroom/powview" \
      org.opencontainers.image.title="pow/view" \
      org.opencontainers.image.description="A web app for browsing and managing PostgreSQL databases." \
      org.opencontainers.image.url="https://github.com/powroom/powview" \
      org.opencontainers.image.licenses="Apache-2.0"

ENV HOST=0.0.0.0 \
    PORT=3333 \
    POWVIEW_DATA_DIR=/data \
    POWVIEW_INSTALL=docker \
    POWVIEW_PG_DUMP=/usr/lib/postgresql/19/bin/pg_dump

COPY --from=pgtools /out/ /
COPY --from=build /app/crates/target/release/powview /usr/local/bin/powview
COPY --chown=1000:1000 LICENSE NOTICE ./

# the app runs as uid 1000, which owns /data
USER 1000:1000
VOLUME ["/data"]

EXPOSE 3333
# Exec form: distroless has no shell. `status` exits 1 when the server cannot be reached.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/powview", "status", "--json"]

ENTRYPOINT ["/usr/local/bin/powview", "serve"]
