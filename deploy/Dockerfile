# syntax=docker/dockerfile:1
# Builds both images from one compile: `--target controller` and `--target proxy`.

FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS tools
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
# Two build tools, as released binaries checked against their checksums:
# compiling them would take longer than using them. Dependabot does not see
# these versions or the one of cargo-about below: raise them by hand, with the
# checksums of both platforms.
ARG TARGETARCH
# cargo-auditable writes the list of crates into each binary, so that image
# scanners find a vulnerable dependency.
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 sum=6de0005fc0d414551da45d679bca258565d521ff8ee51c9da10ceed6b957a033 ;; \
      arm64) arch=aarch64 sum=3a84e9242f1309e519e7eeb941e08c7857ca62ce663913c222a73481120461a5 ;; \
      *) echo "no cargo-auditable for $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && name="cargo-auditable-$arch-unknown-linux-musl" \
    && curl -fsSL -o /tmp/tool.tar.xz "https://github.com/rust-secure-code/cargo-auditable/releases/download/v0.7.8/$name.tar.xz" \
    && echo "$sum  /tmp/tool.tar.xz" | sha256sum -c - \
    && tar -xJf /tmp/tool.tar.xz -C /usr/local/cargo/bin --strip-components=1 "$name/cargo-auditable" \
    && rm /tmp/tool.tar.xz
# cargo-chef lets the dependencies compile before the code is copied in.
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 sum=691dab93f98ca8d9008a2fa2968cb66fc536ccd62e3654ab798c147f7e0625f5 ;; \
      arm64) arch=aarch64 sum=88e7cc098891895068489621dd2fb70612f4d1576fe20d8e97b9dc5932dfca17 ;; \
      *) echo "no cargo-chef for $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && name="cargo-chef-$arch-unknown-linux-musl" \
    && curl -fsSL -o /tmp/tool.tar.xz "https://github.com/LukeMathWalker/cargo-chef/releases/download/v0.1.79/$name.tar.xz" \
    && echo "$sum  /tmp/tool.tar.xz" | sha256sum -c - \
    && tar -xJf /tmp/tool.tar.xz -C /usr/local/cargo/bin --strip-components=1 "$name/cargo-chef" \
    && rm /tmp/tool.tar.xz
WORKDIR /src

# What the dependencies are. The result changes only when a manifest or the
# lock file does.
FROM tools AS plan
COPY . .
RUN cargo chef prepare --recipe-path /recipe.json

FROM tools AS build
# The dependencies, in a layer that a change to the code leaves alone. A build
# cache can keep it: CI does.
COPY --from=plan /recipe.json /recipe.json
# For the whole workspace, as the build below resolves the features of its
# crates: with another selection, crates such as tokio compile twice.
RUN cargo chef cook --release --locked --workspace --recipe-path /recipe.json
COPY . .
RUN cargo auditable build --release --locked --bin windgap-controller --bin windgap-proxy \
    && mkdir /out && cp target/release/windgap-controller target/release/windgap-proxy /out/

# The license texts of the dependencies of each binary. This stage runs on the
# platform of the build machine: its result is the same for every target.
FROM --platform=$BUILDPLATFORM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS licenses
# cargo-about, as the released binary, checked against its checksum.
ARG BUILDARCH
RUN case "$BUILDARCH" in \
      amd64) arch=x86_64 sum=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4 ;; \
      arm64) arch=aarch64 sum=eb4d9ff6ebd2518152a8308729431a04b3836e71d2bd5ead7aea69f91a71162e ;; \
      *) echo "no cargo-about for $BUILDARCH" >&2; exit 1 ;; \
    esac \
    && name="cargo-about-0.9.3-$arch-unknown-linux-musl" \
    && curl -fsSL -o /tmp/tool.tar.gz "https://github.com/EmbarkStudios/cargo-about/releases/download/0.9.3/$name.tar.gz" \
    && echo "$sum  /tmp/tool.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/tool.tar.gz -C /usr/local/cargo/bin --strip-components=1 "$name/cargo-about" \
    && rm /tmp/tool.tar.gz
WORKDIR /src
COPY . .
# A download cache of its own: this stage and the build stage run at the same
# time, and two downloads into one folder break each other.
RUN --mount=type=cache,id=licenses-registry,target=/usr/local/cargo/registry \
    cargo fetch --locked && mkdir /out \
    && for bin in controller proxy; do \
         cargo about generate --frozen --fail --manifest-path "crates/windgap-$bin/Cargo.toml" \
           --output-file "/out/$bin.txt" deploy/third-party-licenses.hbs || exit 1; \
       done

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS controller
LABEL org.opencontainers.image.licenses="Apache-2.0"
COPY LICENSE NOTICE /licenses/
COPY --from=licenses /out/controller.txt /licenses/THIRD-PARTY-LICENSES.txt
COPY --from=build /out/windgap-controller /usr/local/bin/windgap-controller
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/windgap-controller"]

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS proxy
LABEL org.opencontainers.image.licenses="Apache-2.0"
COPY LICENSE NOTICE /licenses/
COPY --from=licenses /out/proxy.txt /licenses/THIRD-PARTY-LICENSES.txt
COPY --from=build /out/windgap-proxy /usr/local/bin/windgap-proxy
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/windgap-proxy"]
