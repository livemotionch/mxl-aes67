# syntax=docker/dockerfile:1
# lm-mxl-aes67: AES67 ⇄ MXL gateway.
#   docker build -f docker/Dockerfile -t lm-mxl-aes67:dev .
#
# MXL pin: dmf-mxl/mxl release/v1.1 218ddaa0a08c12ffe75fc475ae65aa3d9eef16d7, fabrics off
# (the mxl-stack functions' pin).
# UBUNTU: the base image (e.g. public.ecr.aws/docker/library/ubuntu:24.04 when
# Docker Hub rate-limits).

ARG UBUNTU=ubuntu:24.04

FROM ${UBUNTU} AS mxl
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential cmake ninja-build git curl ca-certificates zip unzip tar pkg-config uuid-dev python3 \
    && rm -rf /var/lib/apt/lists/*
COPY scripts/build-mxl.sh /usr/local/bin/build-mxl.sh
RUN VCPKG_ROOT=/opt/vcpkg MXL_BUILD_DIR=/tmp/mxl /usr/local/bin/build-mxl.sh /opt/mxl \
    && rm -rf /tmp/mxl /opt/vcpkg/buildtrees /opt/vcpkg/downloads

FROM ${UBUNTU} AS build
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential curl ca-certificates git pkg-config clang libclang-dev \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.98.1
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
RUN --mount=type=cache,target=/opt/cargo/registry --mount=type=cache,target=/opt/cargo/git \
    cargo test --release --locked \
    && cargo build --release --locked --bins \
    && install -m 0755 target/release/lm-mxl-aes67 /usr/local/bin/

FROM ${UBUNTU} AS runtime
ARG MXL_REF=218ddaa0a08c12ffe75fc475ae65aa3d9eef16d7
ARG VERSION=dev
# libcap2-bin: setcap below.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates libstdc++6 libcap2-bin \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /config && chown 1000:1000 /config
COPY --from=mxl /opt/mxl/lib/libmxl.so* /usr/local/lib/
COPY --from=build /usr/local/bin/lm-mxl-aes67 /usr/local/bin/
# PTP's ports 319 and 320 are privileged. The gateway runs as an ordinary
# user (1000, the MXL tmpfs owner), and Docker's --cap-add gives a non-root
# process nothing, so the capability sits on the executable. Real-time
# priority for the packet threads needs no capability: run with
# --ulimit rtprio=60.
RUN ldconfig && ldd /usr/local/lib/libmxl.so.1 | (! grep -q "not found") \
    && ldd /usr/local/bin/lm-mxl-aes67 | (! grep -q "not found") \
    && setcap cap_net_bind_service=+ep /usr/local/bin/lm-mxl-aes67
ENV AES67_STATE_DIR=/config
USER 1000:1000
# Web/API/metrics, NMOS. AES67: PTP UDP 319-320, SAP UDP 9875, RTP UDP 5004
# (host networking).
EXPOSE 8230 3337
LABEL org.opencontainers.image.title="lm-mxl-aes67" \
      org.opencontainers.image.description="AES67 <-> MXL gateway with NMOS, following PTP (Livemotion)" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="MIT" \
      io.dmf.mxl.revision="${MXL_REF}"
ENTRYPOINT ["/usr/local/bin/lm-mxl-aes67"]
