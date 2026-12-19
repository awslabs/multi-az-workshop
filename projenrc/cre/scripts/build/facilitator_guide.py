#!/usr/bin/env python3
"""The facilitator guide, which lives only in the workshop's Workshop Studio repository.

  facilitator_guide.py pull [--force] [--workshop-id <id>]
  facilitator_guide.py publish [--workshop-id <id>]

FACILITATOR_GUIDE.md is internal, and this repository may be public: it is gitignored here, and
`npx projen publish` keeps the workshop repository's copy. These two edit it from a laptop, with the
workshop's 1-hour repository credentials from the builder's Midway session (publish.py's --local
inputs: held in memory, given only to git).

  pull     the workshop repository's FACILITATOR_GUIDE.md into the project's root, to edit. A local
           copy that differs from it is refused without --force (it would be lost). The blob it
           came from is recorded (.cre/facilitator-guide.sha) for publish's check.
  publish  the local FACILITATOR_GUIDE.md as the workshop repository's, alone, in one commit on
           mainline; nothing else there changes. Refused when the repository's copy changed since
           the pull (someone edited it in Workshop Studio: pull, merge, publish), or when the file
           is over Workshop Studio's 100,000 characters. The same content: nothing to push.

Exit 0 | 10 refused | 11 credentials refused or expired | 20 failed. Last stdout line
`RESULT code=<n> step=facilitator-guide:<pull|publish>`.
"""
import argparse
import os
import shutil
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import publish as pub  # noqa: E402

FILE = "FACILITATOR_GUIDE.md"
RECORD = os.path.join(".cre", "facilitator-guide.sha")
MAX_CHARS = 100_000   # Workshop Studio's limit for the facilitator guide


def blob(path):
    """git's object id for a file's content, or '' when there is no file."""
    if not os.path.isfile(path):
        return ""
    return subprocess.run(["git", "hash-object", path], capture_output=True, text=True).stdout.strip()


def clone(env, remote, work):
    repo = os.path.join(work, "repo")
    pub.say("→  clone the workshop repository (mainline)")
    r = pub.git("clone", "-q", "--branch", "mainline", remote, repo, env=env)
    if r.returncode != 0:
        err = r.stderr.strip()
        raise pub.Stop(pub.CREDS if "expired" in err.lower() or "denied" in err.lower() else pub.FAILED,
                       f"Cloning the workshop repository failed: {err[-400:]}")
    return repo


def pull(repo, force):
    there = os.path.join(repo, FILE)
    if not os.path.isfile(there):
        raise pub.Stop(pub.REFUSED, f"The workshop repository has no {FILE} yet: write one here and run "
                                    "npx projen facilitator-guide:publish.")
    if os.path.isfile(FILE) and blob(FILE) != blob(there) and not force:
        raise pub.Stop(pub.REFUSED, f"Your {FILE} differs from the workshop repository's, and pulling would replace it: "
                                    "publish it first, or pull with --force to drop your changes.")
    shutil.copyfile(there, FILE)
    record(blob(there))
    pub.say(f"✅ {FILE} is the workshop repository's: edit it, then npx projen facilitator-guide:publish.")


def publish(env, repo, tag_line):
    if not os.path.isfile(FILE):
        raise pub.Stop(pub.REFUSED, f"No {FILE} here: npx projen facilitator-guide:pull brings the workshop repository's.")
    with open(FILE, encoding="utf-8") as f:
        chars = len(f.read())
    if chars > MAX_CHARS:
        raise pub.Stop(pub.REFUSED, f"{FILE} has {chars:,} characters: Workshop Studio takes at most {MAX_CHARS:,}.")
    there = os.path.join(repo, FILE)
    pulled = open(RECORD).read().strip() if os.path.isfile(RECORD) else ""
    now = blob(there)
    if now == blob(FILE):
        record(now)
        pub.say(f"✓  the workshop repository already has this {FILE}: nothing to push")
        return
    if now and now != pulled:
        raise pub.Stop(pub.REFUSED, f"The workshop repository's {FILE} changed since you pulled it (edited in Workshop Studio?): "
                                    "publishing would overwrite that. Save yours aside, npx projen facilitator-guide:pull, "
                                    "merge, then publish.")
    shutil.copyfile(FILE, there)
    pub.git("add", FILE, cwd=repo)
    name = pub.git("config", "user.name").stdout.strip() or "cre-publish"
    email = pub.git("config", "user.email").stdout.strip() or f"{name}@users.noreply.github.com"
    if pub.git("-c", f"user.name={name}", "-c", f"user.email={email}", "commit", "-q", "-m", tag_line, cwd=repo, env=env).returncode != 0:
        raise pub.Stop(pub.FAILED, "Committing to the workshop repository failed.")
    pub.say("→  push to the workshop repository (mainline)")
    r = pub.git("push", "-q", "origin", "mainline", cwd=repo, env=env)
    if r.returncode != 0:
        raise pub.Stop(pub.FAILED, f"Pushing to the workshop repository failed (pull again if it moved): {r.stderr.strip()[-400:]}")
    record(blob(there))
    pub.say(f"✅ Published {FILE} to the workshop repository: Workshop Studio builds it.")


def record(sha):
    os.makedirs(os.path.dirname(RECORD), exist_ok=True)
    with open(RECORD, "w") as f:
        f.write(sha + "\n")


def run(a, inputs=None):
    inp = inputs or pub.local_inputs(a.workshop_id)
    pub.check_inputs(inp)
    env = pub.child_env(inp)
    work = tempfile.mkdtemp(prefix="cre-facilitator-")
    try:
        if not inp["REMOTE_REPO"].startswith(("file://", "/")):
            pub.git_plugin(env, inp)
        repo = clone(env, inp["REMOTE_REPO"], work)
        if a.command == "pull":
            pull(repo, a.force)
        else:
            origin = pub.git("remote", "get-url", "origin").stdout.strip()
            publish(env, repo, f"Update {FILE}\n\nFrom {origin or 'the project repository'}.")
    finally:
        shutil.rmtree(work, ignore_errors=True)
        for k in pub.CREDENTIALS:
            inp.pop(k, None)


def main(argv=None, inputs=None):
    p = argparse.ArgumentParser(prog="facilitator_guide.py", description="Pull or publish FACILITATOR_GUIDE.md, which lives only in the "
                                "workshop's Workshop Studio repository.")
    sub = p.add_subparsers(dest="command", required=True)
    for name in ("pull", "publish"):
        c = sub.add_parser(name)
        if name == "pull":
            c.add_argument("--force", action="store_true", help="pull: replace a local copy that differs")
        c.add_argument("--workshop-id", help="the workshop (default: $WORKSHOP_ID, or the repository's WORKSHOP_ID variable)")
    a = p.parse_args(sys.argv[1:] if argv is None else argv)
    try:
        run(a, inputs)
        code = pub.OK
    except pub.Stop as e:
        pub.say(f"❌ {e}")
        code = e.code
    except Exception as e:  # noqa: BLE001 (an unexpected error is still a RESULT line)
        pub.say(f"❌ facilitator-guide {a.command} failed: {type(e).__name__}: {e}")
        code = pub.FAILED
    print(f"RESULT code={code} step=facilitator-guide:{a.command}")
    return code


if __name__ == "__main__":
    sys.exit(main())
