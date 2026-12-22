# Multi-stage build for TileTopia server
ARG MAGO_VERSION=1.16.2
ARG MAGO_SHA256=d37e58b634e91d7ce7ca046168b1db2cf950cd9b2ffacb826fd3b10a8d31f7e2
ARG MANBY_VERSION=0.2.20
ARG MANBY_SHA256=9626c6f3142c7a546903e2bb0624a2b122acebe74e464fe7d2a6cf63d0158472
ARG CESIUM_VERSION=1.119
ARG CESIUM_SHA256=b171f3397eb8ee58dd1f07f99d4dfd75aecb7a8aaeec18e7baf2f4c18e301705
# matches the grokj2k-sys tag in Cargo.toml
ARG GROK_TAG=v21.3.2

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

# Grok decodes JPEG 2000 uploads. bookworm's libgrokj2k is older than the API the
# jp2 feature binds, so it is built from the pinned tag
FROM debian:bookworm-slim AS grok
ARG GROK_TAG
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates git cmake g++ make \
    && rm -rf /var/lib/apt/lists/*
RUN git init /usr/src/grok && \
    git -C /usr/src/grok remote add origin https://github.com/GrokImageCompression/grok.git && \
    git -C /usr/src/grok fetch --depth 1 origin "${GROK_TAG}" && \
    git -C /usr/src/grok checkout FETCH_HEAD && \
    git -C /usr/src/grok submodule update --init --recursive
# grok's cmake fails without cargo unless its mercury codec is off, and this stage has no cargo
RUN cmake -S /usr/src/grok -B /usr/src/grok/build \
      -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_INSTALL_PREFIX=/opt/grok \
      -DCMAKE_INSTALL_LIBDIR=lib \
      -DGRK_BUILD_CODEC=OFF \
      -DGRK_BUILD_CORE_EXAMPLES=OFF \
      -DGRK_BUILD_CORE_SWIG_BINDINGS=OFF \
      -DGRK_BUILD_JPEG=OFF \
      -DGRK_BUILD_MERCURY=OFF && \
    cmake --build /usr/src/grok/build -j"$(nproc)" && \
    cmake --install /usr/src/grok/build

FROM rust:bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake g++ make libclang-dev nasm pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY --from=grok /opt/grok /opt/grok
ENV PKG_CONFIG_PATH=/opt/grok/lib/pkgconfig

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/

# Build release binary
RUN cargo build --release --bin tiletopia --features martin,jp2

# Minimal runtime image
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=manby /opt/manby/manby /usr/local/bin/manby
COPY --from=manby /opt/manby/LICENSE.md /opt/manby/NOTICE.md /usr/share/doc/manby/
COPY --from=grok /opt/grok/lib/ /usr/local/lib/
RUN ldconfig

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
COPY gui /opt/tiletopia/gui
COPY --from=cesium /opt/cesium /opt/tiletopia/cesium

USER tiletopia

ENV TILETOPIA_MAGO_JAR=/opt/mago/mago-3d-tiler.jar
ENV TILETOPIA_DATA_DIR=/data
ENV TILETOPIA_TILESET_DIR=/data/tilesets
ENV TILETOPIA_PORT=3000
ENV TILETOPIA_GUI_DIR=/opt/tiletopia/gui
ENV TILETOPIA_CESIUM_DIR=/opt/tiletopia/cesium
ENV RUST_LOG=info,tiletopia=debug

EXPOSE 3000
VOLUME /data

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:3000/api/v1/health || exit 1

ENTRYPOINT ["tiletopia"]
# tiletopia serve exits unless docker run sets TILETOPIA_ION_BASE_URL
CMD ["serve", "--data-dir", "/data", "--host", "0.0.0.0", "--port", "3000"]
