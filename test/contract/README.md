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

## Recording them again

From the repository root, with podman and the .NET SDK:

```sh
cargo run -p contract -- capture            # writes test/contract/golden/
cargo run -p contract -- capture --out /tmp/g  # somewhere else, to diff
```

It builds the app's image as `src/cdk/build-assets.ts` does, then runs it in a podman pod with:

- a fake IMDS on 169.254.169.254 (the pod's loopback holds that address, added by a NET_ADMIN
  container) answering for one instance in us-east-2b (`use2-az2`);
- a fake CloudWatch agent EMF endpoint on 127.0.0.1:25888;
- a fake Secrets Manager on 127.0.0.1:4566 (`AWS_ENDPOINT_URL_SECRETS_MANAGER`);
- a real Postgres.

The app gets the environment its platform gives it: on EC2 what `src/app/docker/docker-compose.yml`
passes, on EKS what the pod spec in `src/cdk/lib/constructs/eks-application.ts` passes plus
`KUBERNETES_SERVICE_HOST` and `HOSTNAME`. Two runs write identical files.
