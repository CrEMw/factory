# syntax=docker/dockerfile:1
# One Dockerfile for the whole workspace: both Aspire (publish) and Tekton (buildctl) read it.
# The service is chosen by an argument: --build-arg PACKAGE=hub
FROM docker.io/library/rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS build
ARG PACKAGE=hub
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --package "$PACKAGE" \
    && cp "target/release/$PACKAGE" /app

# Only glibc, libgcc and the root certificates: no shell or package tools to patch.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=build /app /app
# No installation seeds in the image: an install passes them as values (hub.seed.files, a ConfigMap mounted at
# HUB_SEED_DIR, src/seed.rs).
USER 65532:65532
ENTRYPOINT ["/app"]
