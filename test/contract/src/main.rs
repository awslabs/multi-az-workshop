// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Checks the web app against its contract: the HTTP responses and EMF records the C# app gave
//! for each environment it ran in (EC2, EKS) and each path through it, kept as golden files under
//! `test/contract/golden/` (recorded at commit 5efdf55, before the C# app was removed).
//!
//! - `contract verify` (on the laptop): builds the app's image as the deploy does, runs it in a
//!   podman pod with the fakes and a real Postgres, drives every scenario, and compares the result
//!   with the golden files, allowing only the differences `verify.rs` lists.
//! - `contract fakes` (inside the pod): IMDS on 169.254.169.254, the EMF agent on 127.0.0.1:25888,
//!   the agent's OTLP receiver on 127.0.0.1:4318, Secrets Manager on 127.0.0.1:4566, and a control
//!   API on port 9000.

mod capture;
mod fakes;
mod normalize;
mod verify;

fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("fakes") => fakes::run(),
        Some("verify") => verify::run(std::path::Path::new("test/contract/golden")),
        _ => anyhow::bail!("usage: contract verify | contract fakes"),
    }
}
