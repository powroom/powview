# syntax=docker/dockerfile:1

# ---- client: the Vite SPA the Rust binary embeds ----------------------------------------------
# Runs on the build machine's CPU ($BUILDPLATFORM): its output is plain files, the same for
# every target architecture. This stage also produces dist/cli for the TypeScript oracle; the
# Rust image only takes dist/spa.
FROM --platform=$BUILDPLATFORM oven/bun:1.4.4-slim AS client
WORKDIR /app
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile
COPY . .
RUN bun run build:client

# ---- build: the single Rust binary (server + CLI + embedded SPA) ------------------------------
# No --platform here: buildx builds this stage once per target architecture, so the binary matches
# the image. ring/rustls need a C compiler only; the slim Rust image ships gcc.
FROM rust:1.100-slim AS build
# Keep a multi-arch release build from running one rustc per reported CPU; the build is the
# slow part of the image, and two jobs is the sweet spot on a 4-core CI runner.
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
WORKDIR /app
COPY crates ./crates
COPY --from=client /app/dist/spa ./dist/spa
RUN cargo build --release --locked -p powview-server --manifest-path crates/Cargo.toml

# ---- PostgreSQL 18 client tools ---------------------------------------------------------------
# pg_dump, pg_restore and psql 18 (they work with servers 14 to 18), from the PostgreSQL apt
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
    apt-get install -y --no-install-recommends postgresql-client-18; \
    bin=/usr/lib/postgresql/18/bin; \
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
    # the runtime image has no shell, so /data is created here with the right owner
    mkdir -p /out/data

# ---- runtime: one static binary on distroless -------------------------------------------------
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
    POWVIEW_PG_DUMP=/usr/lib/postgresql/18/bin/pg_dump

COPY --from=pgtools /out/ /
COPY --from=build /app/crates/target/release/powview /usr/local/bin/powview
COPY --chown=1000:1000 LICENSE NOTICE ./

# uid 1000 owns /data, so a bind mount created by the old Bun image keeps working
USER 1000:1000
VOLUME ["/data"]

EXPOSE 3333
# Exec form: distroless has no shell. `status` exits 1 when the server cannot be reached.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/powview", "status", "--json"]

ENTRYPOINT ["/usr/local/bin/powview", "serve"]
