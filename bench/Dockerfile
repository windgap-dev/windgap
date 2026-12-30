# syntax=docker/dockerfile:1
# The benchmark tool with fortio, which it runs for the traffic test. Build
# from the repository root: docker build -f bench/Dockerfile .

FROM fortio/fortio:1.77.0@sha256:516a4d9369652532ce85c1a7bb7893478fb8deb8f984df01d0a7cd7bcc3afeec AS fortio

FROM rust:1.101.0-bookworm@sha256:2c873f08f668851095c2df73442a1a3097ba696d5a3ad46b05b52b69cf6b2e19 AS build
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
