# Everything Ring runs in pods, in one image: ring-server, ring-media, ring-move-data and LiveKit.
# Each pod starts one of them (deploy/pod.yaml). For aarch64; nothing here is specific to a place.
#
#   docker build -t ring .
#   docker build -t ring-pod-call --target pod-call .    # the test client, never deployed

FROM livekit/livekit-server:v1.14.1 AS livekit

# Debian 13 in both, the image that builds and the image that runs: change them together.
FROM rust:1-trixie AS tools
# webrtc-sys compiles its C++ against the libc++ inside libwebrtc.a, which needs clang 21 or later,
# and includes GLib's headers. Neither GLib nor X11 is needed to run what comes out.
RUN curl -fsSL https://apt.llvm.org/llvm-snapshot.gpg.key -o /etc/apt/trusted.gpg.d/llvm.asc \
    && echo 'deb https://apt.llvm.org/trixie/ llvm-toolchain-trixie-21 main' > /etc/apt/sources.list.d/llvm.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends clang-21 lld-21 libglib2.0-dev pkg-config unzip \
    && rm -rf /var/lib/apt/lists/*
ENV CC=clang-21 CXX=clang++-21
# libwebrtc, in a step of its own, so that a change in Ring does not download it again. The release
# is the WEBRTC_TAG of the webrtc-sys-build in Cargo.lock.
ENV WEBRTC_TAG=webrtc-89d790b LK_CUSTOM_WEBRTC=/webrtc/linux-arm64-release
RUN curl -fsSL --retry 5 --retry-all-errors -o /tmp/webrtc.zip \
      "https://github.com/livekit/rust-sdks/releases/download/$WEBRTC_TAG/webrtc-linux-arm64-release.zip" \
    && unzip -q /tmp/webrtc.zip -d /webrtc && chmod -R a+rX /webrtc && rm /tmp/webrtc.zip
WORKDIR /src

# The test client. Its own step and its own Cargo.lock: a change in Ring does not build it again.
FROM tools AS build-pod-call
COPY deploy/pods/pod-call .
RUN cargo build --release --locked && install -D -t /out target/release/pod-call && rm -rf target

FROM gcr.io/distroless/cc-debian13:nonroot AS pod-call
COPY --from=build-pod-call /out/pod-call /pod-call
ENTRYPOINT ["/pod-call"]

FROM tools AS build
COPY Cargo.toml Cargo.lock ./
COPY docs/interface.md docs/
COPY crates crates
# Until ring-server's move to Postgres is in, `--build-arg SERVER=` leaves it out.
ARG SERVER="-p silicon-ring-server"
RUN cargo build --release --locked -p silicon-ring-media -p silicon-ring-move-data $SERVER \
    && install -d /out \
    && find target/release -maxdepth 1 -type f -name 'ring-*' ! -name '*.d' -exec install -t /out {} + \
    && rm -rf target

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=livekit /livekit-server /livekit-server
COPY deploy/pods/livekit.yaml /etc/livekit.yaml
COPY --from=build /out/ /
EXPOSE 8080 8081
ENTRYPOINT ["/ring-server"]
CMD ["serve"]
