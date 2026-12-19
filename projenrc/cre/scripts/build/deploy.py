#!/usr/bin/env python3
"""Run the deploy pipeline on this machine from the same stack-job graph the CI workflows render.

    npx projen deploy [--no-build] [--profile <p>] [--dns-profile <p>]

Reads the jobs projen generated into cre-stacks.json (the same records the GitLab / GitHub pipelines
are generated from) and does what those runners do:

  0. Says whose credentials it uses and builds (`npx projen build`) unless --no-build.
  1. Gets every variable the jobs need. Role ARNs come from setup:aws stacks; other values come
     from the environment, then, on a terminal, a prompt.
  2. Runs `npx projen deploy:upload` once for the complete staged S3 and ECR asset set.
  3. Runs `npx projen deploy:stack` for every stack. Jobs whose dependencies have completed start
     together, just as CI's needs graph does. A completed job's dist/<stack>.env supplies its outputs
     to dependent jobs; provider CI transports the same values through dotenv artifacts or outputs.
  4. Runs `npx projen deploy:prune` only when the project generated that opt-in task and every stack
     succeeded.

--profile is the app account's credentials, --dns-profile the DNS account's (the same switches as
setup:aws). A stack that deploys as another account's role runs as that role, as in CI: assumed from
--dns-profile's credentials, with the template read from the app account's bucket. Checked before
anything deploys.

Nothing here defines a second workflow: ordering, variables, regions and dependencies all come from
the same cre-stacks.json job graph that generated CI. CRE_PROJEN overrides the projen command
(default `npx projen`).
"""
import concurrent.futures
import datetime
import json
import os
import pathlib
import re
import shlex
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent / "lib"))
import crelib  # noqa: E402  (one copy of the output-to-variable rule, review 10f D4)
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import aws as awscli  # noqa: E402  (cresetup/, on the path through crelib: the one aws CLI runner)
import cfn  # noqa: E402

PLAN = pathlib.Path("cre-stacks.json")
# The setup stacks' outputs, as the CI variables setup:repo stores them (account.py prints the same names).
SETUP_OUTPUTS = {"cre-setup-": {"RunnerRoleArn": "RUNNER_ROLE_ARN", "CfnExecutionRoleArn": "CFN_EXECUTION_ROLE_ARN"},
                 "cre-setup-dns-": {"DnsDeployRoleArn": "DNS_ROLE_ARN", "DnsExecRoleArn": "DNS_CFN_EXECUTION_ROLE_ARN"}}
VARIABLE = re.compile(r"^[A-Z_][A-Z0-9_]*$")


def die(msg):
    print(f"deploy: {msg}", file=sys.stderr)
    sys.exit(1)


def read_env_file(path):
    values = {}
    if not path.is_file():
        return values
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        values[k.strip()] = v
    return values


def render(value, env, outputs):
    """A job value as the CI runner expands it (stack-jobs.ts JobValue)."""
    kind = value["kind"]
    if kind == "literal":
        return value["value"]
    if kind == "var":
        got = env.get(value["name"], "")
        fallback = value.get("fallback")
        if not got and fallback is not None:
            got = env.get(fallback, "") if VARIABLE.match(fallback) else fallback
        return got
    if kind == "output":
        return outputs.get(value["variable"], "")
    if kind == "lines":
        return "\n".join(f"{k}={render(v, env, outputs)}" for k, v in value["lines"])
    die(f"unknown job value kind {kind!r} in {PLAN}; re-run npx projen.")


def setup_roles(project, region, env, dns_env):
    """The role ARNs from the setup stacks (an environment value wins)."""
    for prefix, creds, where in (("cre-setup-", env, "this account"), ("cre-setup-dns-", dns_env, "the DNS account")):
        if creds is None:
            continue
        name = prefix + project
        found = describe(creds, region, name)
        if not found:
            die(f"{name} isn't in {where} ({region}).\n"
                f"  Run npx projen setup:aws{' --dns-profile <p>' if prefix == 'cre-setup-dns-' else ''} first: it makes the roles a deploy uses.")
        outs = {o["OutputKey"]: o["OutputValue"] for o in found.get("Outputs", [])}
        for key, var in SETUP_OUTPUTS[prefix].items():
            if not env.get(var) and outs.get(key):
                env[var] = outs[key]


def gather_variables(jobs, env):
    """Every variable the jobs use; prompt for the missing required ones."""
    required, used = [], []
    for spec in jobs:
        for v in spec["variables"]:
            if v not in used:
                used.append(v)
        for v in spec["env"]["REQUIRED_VARS"]["value"].split():
            if v not in required:
                required.append(v)
    missing = [v for v in required if not env.get(v)]
    if missing and sys.stdin.isatty():
        print(f"deploy: {len(missing)} variable(s) not set in the environment:")
        for v in missing:
            env[v] = input(f"  {v} = ").strip()
        missing = [v for v in required if not env.get(v)]
    if missing:
        die(f"set {', '.join(missing)} in the environment (or run it on a terminal to be asked). The CI pipeline gets them "
            "from CI/CD variables or secrets of the same names.")


def describe(env, region, name):
    """The stack (cfn), with `env`'s credentials; None when it doesn't exist."""
    try:
        return cfn.describe(awscli.Aws(env=env, timeout=None).call, region, name)
    except cfn.Failed as e:
        die(str(e))


def check_account(env, which="--profile"):
    """The credentials' account, said with their ARN."""
    try:
        account, arn = awscli.identity(awscli.Aws(env=env, timeout=None).call)
    except cfn.Failed:
        die(f"AWS credentials missing or expired (sts get-caller-identity failed). Refresh them, or pass {which}.")
    print(f"deploy: as {arn} (account {account})", flush=True)
    return account


def with_profile(env, profile):
    """env using `profile`'s credentials, never keys left over from the caller's."""
    env = {k: v for k, v in env.items() if k not in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN")}
    env["AWS_PROFILE"] = profile
    return env


class Roles:
    """The credentials each stack's job deploys with: the app account's, or for a stack whose
    `assumeRole` is in another account, that role assumed from --dns-profile's (as CI holds it)."""

    def __init__(self, env, app_account, dns_env):
        self.env, self.app_account, self.dns_env = env, app_account, dns_env
        self.assumed_envs = {}

    def foreign(self, role):
        return bool(role) and crelib.account_of(role) != self.app_account

    def assumed(self, sid, role):
        """env holding `role`, assumed once before uploads begin and reused by that stack job."""
        if role in self.assumed_envs:
            return self.assumed_envs[role]
        if self.dns_env is None:
            die(f"{sid} deploys as {role}, in account {crelib.account_of(role)}: pass --dns-profile <that account's profile> "
                "(it assumes the role, as CI holds it).")
        code, out, err = awscli.Aws(env=self.dns_env, timeout=None).call(
            "sts", "assume-role", "--role-arn", role, "--role-session-name", f"cre-local-{os.environ.get('USER', 'deploy')}"[:64],
            "--duration-seconds", "3600")
        if code != 0:
            die(f"{sid} deploys as {role}, which --dns-profile's credentials can't assume: {crelib.last_line(err, '?')}")
        c = json.loads(out)["Credentials"]
        env = {k: v for k, v in self.env.items() if k != "AWS_PROFILE"}
        env.update(AWS_ACCESS_KEY_ID=c["AccessKeyId"], AWS_SECRET_ACCESS_KEY=c["SecretAccessKey"], AWS_SESSION_TOKEN=c["SessionToken"])
        self.assumed_envs[role] = env
        return env


def check_roles(stacks, jobs_by_id, env, outputs_none, roles):
    """Every role a selected stack deploys as can be had, before anything deploys."""
    for s in stacks:
        spec = jobs_by_id[s["id"]]
        role = render(spec["env"]["ASSUME_ROLE"], env, outputs_none) if "ASSUME_ROLE" in spec["env"] else ""
        if roles.foreign(role):
            roles.assumed(s["id"], role)


def parse(argv):
    # The documented codes are 0 or 1, not argparse's 2 (review 10c D5).
    p = crelib.ExitParser(prog="npx projen deploy", code=1)
    p.add_argument("--no-build", dest="build", action="store_false")
    p.add_argument("--profile", default="", help="the app account's AWS profile (default: the ambient credentials)")
    p.add_argument("--dns-profile", default="", help="the DNS account's profile, for a stack deployed there (its assumeRole)")
    return p.parse_args(argv)


def main(argv):
    a = parse(argv[1:])
    if not PLAN.is_file():
        die(f"no {PLAN}; run npx projen first.")
    try:
        doc = crelib.plan_doc(PLAN)
        stacks = doc["stacks"]
        jobs_by_id = {k: v["spec"] for k, v in (doc.get("jobs") or {}).items()}
    except crelib.BadFile as e:
        die(str(e))
    if not stacks:
        # A fresh scaffold: nothing to deploy yet (the CI deploy stage is the same no-op).
        print(f"{PLAN} lists no stacks: nothing to deploy. Add CreStacks to the CDK app and run npx projen.")
        return 0
    projen = shlex.split(os.environ.get("CRE_PROJEN", "npx projen"))
    project = os.environ.get("PROJECT_NAME") or die("PROJECT_NAME is not set (npx projen deploy sets it).")

    env = dict(os.environ)
    if a.profile:
        env = with_profile(env, a.profile)
    app_account = check_account(env)
    dns_env = None
    if a.dns_profile:
        dns_env = with_profile(env, a.dns_profile)
        if check_account(dns_env, "--dns-profile") == app_account:
            die("--dns-profile is the app account's: leave it out (a stack there needs no other credentials).")
    setup_roles(project, crelib.IAM_CONTROL_PLANE[crelib.partition_of(stacks[0]["region"])], env, dns_env)
    gather_variables([jobs_by_id[s["id"]] for s in stacks], env)
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H-%M-%SZ")
    env["ASSETS_PREFIX"] = env.get("ASSETS_PREFIX") or f"{project}/{stamp}/"
    roles = Roles(env, app_account, dns_env)
    check_roles(stacks, jobs_by_id, env, {}, roles)
    pathlib.Path("dist").mkdir(exist_ok=True)

    def run_serial(task):
        print(f"\n=== {task}", flush=True)
        r = subprocess.run([*projen, task], env=env)
        if r.returncode != 0:
            die(f"{task} failed (exit {r.returncode}); later jobs did not run.")

    if a.build:
        run_serial("build")
    run_serial("deploy:upload")
    # Role access was proven before any upload. Mint fresh role sessions after the potentially long
    # build so a one-hour CI-equivalent session does not expire during stack deployment.
    roles.assumed_envs.clear()

    completed, failed, running = set(), {}, {}

    def stack_job(s):
        spec = jobs_by_id[s["id"]]
        outputs = {}
        for need in spec["needs"]:
            f = pathlib.Path("dist") / f"{need}.env"
            if not f.is_file():
                return s["id"], 1, f"{need} completed without writing {f}"
            outputs.update(read_env_file(f))
        job_env = {k: render(v, env, outputs) for k, v in spec["env"].items()}
        role = job_env.get("ASSUME_ROLE", "")
        base = roles.assumed(s["id"], role) if roles.foreign(role) else env
        print(f"\n=== deploy:stack {s['id']}", flush=True)
        r = subprocess.run([*projen, "deploy:stack"], env={**base, **outputs, **job_env})
        return s["id"], r.returncode, ""

    # CI starts every job whose `needs` have completed. Do the same here: launch each ready wave
    # together, then unlock its dependants as jobs complete. After a failure, let jobs already in
    # flight settle but start no more work; prune therefore cannot run.
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(stacks))) as pool:
        while len(completed) + len(failed) < len(stacks):
            if not failed:
                active = set(running.values())
                for s in stacks:
                    sid = s["id"]
                    if sid in completed or sid in failed or sid in active:
                        continue
                    if all(need in completed for need in jobs_by_id[sid]["needs"]):
                        running[pool.submit(stack_job, s)] = sid
            if not running:
                if failed:
                    break
                blocked = [s["id"] for s in stacks if s["id"] not in completed]
                die(f"deploy graph made no progress; blocked: {', '.join(blocked)}")
            done, _ = concurrent.futures.wait(running, return_when=concurrent.futures.FIRST_COMPLETED)
            for future in done:
                sid = running.pop(future)
                try:
                    _, code, reason = future.result()
                except Exception as e:  # a runner defect still waits for the other active jobs
                    code, reason = 1, str(e)
                if code == 0:
                    completed.add(sid)
                else:
                    failed[sid] = reason or f"deploy:stack exited {code}"

    if failed:
        details = "; ".join(f"{sid}: {why}" for sid, why in failed.items())
        die(f"{len(failed)} stack job(s) failed ({details}); dependent jobs and prune did not run.")

    tasks = json.loads(pathlib.Path(".projen/tasks.json").read_text()).get("tasks", {})
    if "deploy:prune" in tasks:
        run_serial("deploy:prune")
    print(f"\ndeploy: {len(stacks)} stack(s) deployed with prefix {env['ASSETS_PREFIX']}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
