// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Records what the web app does, as seen from outside it: its HTTP responses and the EMF records
//! it sends the CloudWatch agent, for each environment it runs in (EC2, EKS) and each path through
//! it. The records are written as golden files under `test/contract/golden/`, normalized so that
//! two runs of the same app produce the same files.
//!
//! - `contract capture [--out <dir>]` (on the laptop): builds the app image as the deploy does,
//!   runs it in a podman pod with the fakes and a real Postgres, drives every scenario, writes the
//!   golden files.
//! - `contract verify` (on the laptop): runs the Rust app through the same scenarios and compares
//!   it with the golden files, allowing only the differences `verify.rs` lists.
//! - `contract fakes` (inside the pod): IMDS on 169.254.169.254, the EMF agent on 127.0.0.1:25888,
//!   Secrets Manager on 127.0.0.1:4566, and a control API on port 9000.

mod capture;
mod fakes;
mod normalize;
mod verify;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("fakes") => fakes::run(),
        Some("capture") => {
            let out = match args.get(1).map(String::as_str) {
                Some("--out") => args.get(2).cloned().ok_or_else(|| anyhow::anyhow!("--out needs a directory"))?,
                Some(other) => anyhow::bail!("unknown argument: {other}"),
                None => "test/contract/golden".to_string(),
            };
            capture::capture(std::path::Path::new(&out))
        }
        Some("verify") => verify::run(std::path::Path::new("test/contract/golden")),
        _ => anyhow::bail!("usage: contract capture [--out <dir>] | contract verify | contract fakes"),
    }
}
