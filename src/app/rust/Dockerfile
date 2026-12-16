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
RUN apk add --no-cache musl-dev build-base cmake perl curl
# The RDS certificate authorities the app verifies the database with: AWS's bundle for every
# commercial region, current at each build (the build stops when it can't be had).
RUN curl --fail --silent --show-error --location --retry 5 --retry-all-errors --retry-delay 5 --connect-timeout 10 --max-time 300 \
      --output /rds-global-bundle.pem https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem \
    && test "$(grep -c 'BEGIN CERTIFICATE' /rds-global-bundle.pem)" -gt 0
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
COPY --from=builder /rds-global-bundle.pem /etc/ssl/certs/rds-global-bundle.pem
USER 65534:65534
EXPOSE 5000
ENTRYPOINT [ "/var/www/multi-az-workshop-application/multi-az-workshop-application" ]
