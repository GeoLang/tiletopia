# Multi-stage build for TileTopia server
ARG MAGO_VERSION=1.16.2
ARG MAGO_SHA256=d37e58b634e91d7ce7ca046168b1db2cf950cd9b2ffacb826fd3b10a8d31f7e2
ARG MANBY_VERSION=0.2.20
ARG MANBY_SHA256=9626c6f3142c7a546903e2bb0624a2b122acebe74e464fe7d2a6cf63d0158472
ARG BUILDINGS_MODEL_SHA256=1995e8c2b4962af5871306ee0cece8188d4a17ad0f1049b75491d5673566b01c
ARG ONNXRUNTIME_WHEEL_URL=https://files.pythonhosted.org/packages/a3/81/55845186c20cba59f614991f4065dea148e48eeb9749893768c85ce64327/onnxruntime-1.32.0-cp312-cp312-manylinux_2_28_x86_64.whl
ARG ONNXRUNTIME_WHEEL_SHA256=99e1074c4b2197accd5073052a465361be17b89c093b8ffb6e6bd8f986c52df8
ARG CESIUM_VERSION=1.148.1
ARG CESIUM_SHA256=d78d9b3b1cd245dd8131b754c81b5d70503f0f5c24bde0e7ee9a34be5dd906c0

# CesiumJS for the offline viewer export, the version the exported page falls
# back to on the CDN
FROM debian:bookworm-slim AS cesium
ARG CESIUM_VERSION
ARG CESIUM_SHA256
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL -o /tmp/cesium.zip \
      "https://github.com/CesiumGS/cesium/releases/download/${CESIUM_VERSION}/Cesium-${CESIUM_VERSION}.zip" && \
    echo "${CESIUM_SHA256}  /tmp/cesium.zip" | sha256sum -c - && \
    unzip -q /tmp/cesium.zip "Build/Cesium/*" LICENSE.md -d /tmp/cesium && \
    mv /tmp/cesium/Build/Cesium /opt/cesium && \
    mv /tmp/cesium/LICENSE.md /opt/cesium/LICENSE.md && \
    rm -rf /tmp/cesium.zip /tmp/cesium

# find_buildings runs IGN's FLAIR-INC model on ONNX Runtime
FROM python:3.12-slim-bookworm AS buildings-model
ARG BUILDINGS_MODEL_SHA256
ARG ONNXRUNTIME_WHEEL_URL
ARG ONNXRUNTIME_WHEEL_SHA256
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /opt/buildings
RUN curl -fsSL -o panoptes-buildings-v2.onnx \
      https://github.com/GeoLang/panoptes/releases/download/weights-buildings-v2/panoptes-buildings-v2.onnx && \
    echo "${BUILDINGS_MODEL_SHA256}  panoptes-buildings-v2.onnx" | sha256sum -c -
RUN curl -fsSL -o /tmp/onnxruntime.whl "$ONNXRUNTIME_WHEEL_URL" && \
    echo "${ONNXRUNTIME_WHEEL_SHA256}  /tmp/onnxruntime.whl" | sha256sum -c - && \
    python3 -m zipfile -e /tmp/onnxruntime.whl /tmp/onnxruntime && \
    cp /tmp/onnxruntime/onnxruntime/capi/libonnxruntime.so.* libonnxruntime.so && \
    cp /tmp/onnxruntime/onnxruntime/LICENSE /tmp/onnxruntime/onnxruntime/ThirdPartyNotices.txt .

# manby builds vector tilesets
FROM debian:bookworm-slim AS manby
ARG MANBY_VERSION
ARG MANBY_SHA256
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL -o /tmp/manby.tar.gz \
      "https://github.com/birkskyum/manby/releases/download/v${MANBY_VERSION}/manby-x86_64-unknown-linux-gnu.tar.gz" && \
    echo "${MANBY_SHA256}  /tmp/manby.tar.gz" | sha256sum -c - && \
    mkdir /opt/manby && \
    tar -xzf /tmp/manby.tar.gz -C /opt/manby --strip-components=1

FROM debian:bookworm-slim AS geoid-grids
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /opt/geoid-grids
COPY docker/geoid-grids.sha256 /tmp/geoid-grids.sha256
RUN cut -d ' ' -f 3 /tmp/geoid-grids.sha256 | sed 's|.*|url = "https://cdn.proj.org/&"|' | \
      curl -fsSL --retry 3 --remote-name-all --config - && \
    sha256sum -c /tmp/geoid-grids.sha256

FROM mcr.microsoft.com/dotnet/sdk:10.0 AS navisworks
WORKDIR /converter
COPY converters/navisworks/ ./
RUN dotnet publish -c Release -r linux-x64 -p:RestoreLockedMode=true -o /opt/navisworks && \
    cp LICENSE-NwcIO LICENSE-IOScene /usr/share/dotnet/LICENSE.txt /usr/share/dotnet/ThirdPartyNotices.txt /opt/navisworks/

FROM node:22-bookworm-slim AS dashboard
WORKDIR /gui
RUN corepack enable
COPY gui/package.json gui/pnpm-lock.yaml gui/pnpm-workspace.yaml ./
COPY gui/patches/ ./patches/
RUN pnpm install --frozen-lockfile
COPY gui/ ./
RUN pnpm build

FROM rust:bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake g++ make libclang-dev nasm pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates/ crates/

# Build release binary
RUN cargo build --release --bin tiletopia --features martin

# Minimal runtime image
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=manby /opt/manby/manby /usr/local/bin/manby
COPY --from=manby /opt/manby/LICENSE.md /opt/manby/NOTICE.md /usr/share/doc/manby/

# Non-root user for security
RUN useradd -r -s /bin/false tiletopia && \
    mkdir -p /data && chown tiletopia:tiletopia /data

# mago-3d-tiler tiles meshes and vector files, and it needs a JDK 21 runtime
COPY --from=eclipse-temurin:21-jre /opt/java/openjdk /opt/java/openjdk
ENV JAVA_HOME=/opt/java/openjdk
ENV PATH=/opt/java/openjdk/bin:$PATH

ARG MAGO_VERSION
ARG MAGO_SHA256
RUN mkdir -p /opt/mago && \
    curl -fsSL -o /opt/mago/mago-3d-tiler.jar \
      "https://github.com/Gaia3D/mago-3d-tiler/releases/download/v${MAGO_VERSION}/mago-3d-tiler-${MAGO_VERSION}.jar" && \
    echo "${MAGO_SHA256}  /opt/mago/mago-3d-tiler.jar" | sha256sum -c -

COPY --from=builder /app/target/release/tiletopia /usr/local/bin/tiletopia
COPY --from=dashboard /gui/dist /opt/tiletopia/gui
COPY --from=cesium /opt/cesium /opt/tiletopia/cesium
COPY --from=geoid-grids /opt/geoid-grids /opt/tiletopia/geoid-grids
COPY --from=buildings-model /opt/buildings /opt/tiletopia/buildings
COPY --from=navisworks /opt/navisworks /opt/tiletopia/navisworks

USER tiletopia

ENV TILETOPIA_MAGO_JAR=/opt/mago/mago-3d-tiler.jar
ENV TILETOPIA_DATA_DIR=/data
ENV TILETOPIA_TILESET_DIR=/data/tilesets
ENV TILETOPIA_PORT=3000
ENV TILETOPIA_GUI_DIR=/opt/tiletopia/gui
ENV TILETOPIA_CESIUM_DIR=/opt/tiletopia/cesium
ENV PROJ_DATA=/opt/tiletopia/geoid-grids
ENV TILETOPIA_BUILDINGS_MODEL=/opt/tiletopia/buildings/panoptes-buildings-v2.onnx
ENV ORT_DYLIB_PATH=/opt/tiletopia/buildings/libonnxruntime.so
ENV TILETOPIA_NAVISWORKS_CONVERTER=/opt/tiletopia/navisworks/navisworks-to-ifc
ENV RUST_LOG=info,tiletopia=debug

EXPOSE 3000
VOLUME /data

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:3000/api/v1/health || exit 1

ENTRYPOINT ["tiletopia"]
# tiletopia serve exits unless docker run sets TILETOPIA_ION_BASE_URL
CMD ["serve", "--data-dir", "/data", "--host", "0.0.0.0", "--port", "3000"]
