# syntax=docker/dockerfile:1
# Builds both images from one compile: `--target controller` and `--target proxy`.

FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
# Writes the list of crates into each binary, so that image scanners find a
# vulnerable dependency.
RUN cargo install cargo-auditable --locked --version 0.7.8
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo auditable build --release --locked --bin windgap-controller --bin windgap-proxy \
    && mkdir /out && cp target/release/windgap-controller target/release/windgap-proxy /out/

# The license texts of the dependencies of each binary. This stage runs on the
# platform of the build machine: its result is the same for every target.
FROM --platform=$BUILDPLATFORM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS licenses
RUN cargo install cargo-about --locked --version 0.9.3 --features cli
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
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
