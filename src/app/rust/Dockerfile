# Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0
#
# The web app's image, built from the repository root (the cargo workspace; .dockerignore keeps
# the context to it). Both bases come from build/versions.json as build arguments, so the image
# rebuilds when an entry moves: BUILDER (RUST_BUILDER) compiles, BASE (ALPINE) runs.
#
#   --target test        the workspace's tests, in the pinned toolchain (npx projen test:rust)
#   --build-arg FEATURES=fail   Lab 7's failing build
ARG BUILDER
ARG BASE

FROM ${BUILDER} AS builder
RUN apk upgrade --no-cache
# aws-lc-sys (rustls' crypto in the AWS SDK and the database client) compiles C.
RUN apk add --no-cache musl-dev build-base cmake perl
WORKDIR /build
COPY . .
ARG FEATURES=""
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target,id=maz-target-release \
    cargo build --release --locked -p multi-az-workshop-application ${FEATURES:+--features ${FEATURES}} \
    && cp target/release/multi-az-workshop-application /multi-az-workshop-application

FROM builder AS test
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target,id=maz-target-test \
    cargo test --locked --workspace \
    && cargo test --locked -p multi-az-workshop-application --features fail

FROM ${BASE}
RUN apk upgrade --no-cache
COPY --from=builder /multi-az-workshop-application /var/www/multi-az-workshop-application/multi-az-workshop-application
USER 65534:65534
EXPOSE 5000
ENTRYPOINT [ "/var/www/multi-az-workshop-application/multi-az-workshop-application" ]
