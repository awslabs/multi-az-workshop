# The web app's contract

What the web app does as seen from outside it, the HTTP responses it sends and the EMF records it
sends the CloudWatch agent, recorded as golden files. The dashboards, alarms, Contributor Insights
rules and Logs Insights queries the guide uses read those records, so a rewrite of the app must
send the same ones.

- `golden/<platform>/<scenario>.json`: one file per platform (`ec2`, `eks`) and scenario
  (`healthy`, `database-unreachable`, `database-id-unset` (no `DB_SECRET`), `database-id-unknown` (Secrets Manager answers ResourceNotFound), and on EC2
  `failing-build`, Lab 7's failing deployment). Each holds the cache worker's first record, the IMDS
  calls the app made starting up and while serving, and for each request the request, the response
  and its EMF record. Values that differ between runs (clocks, generated ids, measured latencies,
  addresses, .NET call stacks, the database's table list) are placeholders naming their kind
  (`<uuid>`, `<float>`, ...); everything else is the app's exact output.
- `observed/deployed-records.json`: the structure of records the deployed app really sent (key
  order, metadata, dimension sets, metrics, JSON types; no identifiers). `cargo test -p contract`
  checks the golden files against it, so a fake that differs from AWS fails there.

## Checking the app against them

From the repository root, with podman:

```sh
cargo run -p contract -- verify
```

builds the app's images (`src/app/rust/Dockerfile`, normal and `--features fail`), runs them
through the same scenarios, stops each with SIGTERM (its shutdown must send the queued records
and spans), and compares the result with the golden files. Every difference fails it, except the
intended ones `src/verify.rs` lists and applies to the C# side first:

- `/health`'s operation is `Health` (the C# action was `HealthCheck`);
- no `OneBox` property (one-box mode is gone), and the sink's `LogGroupName` / `LogStreamName`
  only in `_aws`;
- a database error's response carries the error's message, not the serialized .NET exception
  with its call stacks; the record's `Exception` holds the whole error chain as text;
- no `server: Kestrel` header, `Allow: GET,HEAD` on a 405, and body framing (chunked or a length)
  not compared;
- IMDS read differently at startup, and never while serving (checked);
- spans exported to the agent's OTLP receiver (checked: at least one export per scenario).

## Where the golden files came from

`contract capture` recorded them from the C# app at commit `5efdf55` (`git show 5efdf55:test/contract/src/capture.rs`),
before the C# app was removed. They are the fixed reference now: nothing records them again, and
a change to the contract is a change to these files or to the differences `verify.rs` allows,
reviewed like code.

The pod `verify` runs the app in:

- a fake IMDS on 169.254.169.254 (the pod's loopback holds that address, added by a NET_ADMIN
  container) answering for one instance in us-east-2b (`use2-az2`);
- a fake CloudWatch agent: EMF on 127.0.0.1:25888, OTLP/HTTP on 127.0.0.1:4318;
- a fake Secrets Manager on 127.0.0.1:4566 (`AWS_ENDPOINT_URL_SECRETS_MANAGER`);
- a real Postgres serving TLS with a test certificate authority (`DB_CA_BUNDLE`).

The app gets the environment its platform gives it: on EC2 what `src/app/docker/docker-compose.yml`
passes, on EKS what the pod spec in `src/cdk/lib/constructs/eks-application.ts` passes plus
`KUBERNETES_SERVICE_HOST` and `HOSTNAME`.
