# syntax=docker/dockerfile:1
# The benchmark tool with fortio, which it runs for the traffic test. Build
# from the repository root: docker build -f bench/Dockerfile .

FROM fortio/fortio:1.77.0@sha256:516a4d9369652532ce85c1a7bb7893478fb8deb8f984df01d0a7cd7bcc3afeec AS fortio

FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin windgap-bench \
    && mkdir /out && cp target/release/windgap-bench /out/

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=fortio /usr/bin/fortio /usr/local/bin/fortio
COPY --from=build /out/windgap-bench /usr/local/bin/windgap-bench
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/windgap-bench"]
