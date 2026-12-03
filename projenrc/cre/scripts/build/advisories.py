#!/usr/bin/env python3
"""advisories.py — the daily upgrade's fix for security advisories no range allows.

  advisories.py fix [--file build/security-resolutions.json]

The upgrade moves every package to the newest version its parents' ranges allow (`yarn up -R`).
An advisory whose fix is only in a version outside those ranges (minimatch's in 11.x, under a
glob that asks for ^9 or ^10) stays open after that: no upgrade, and no Dependabot PR, can move
it. This step does:

  1. `yarn npm audit --all --recursive --json`: every advisory on a package in yarn.lock (a
     deprecation notice isn't an advisory, and is left alone).
  2. For each advisory, the lockfile's descriptors (`minimatch@npm:^9.0.4`) whose resolved version
     is vulnerable, and the lowest published version that no advisory of that package covers,
     above the vulnerable ones (`11.0.1`). A descriptor whose own range takes that version is
     skipped: the upgrade's `yarn up -R`, which runs first, moves it.
  3. A direct dependency of the project is left alone, and named: its version is the project's
     choice (a library's minimum aws-cdk-lib), so raising it belongs in .projenrc.ts.
  4. A resolution for each such descriptor alone (`"minimatch@^9.0.4": "^11.0.1"`), recorded in
     the --file (committed; the project type writes it into package.json's resolutions), so a
     parent that asks for an unaffected major keeps it (minimatch ^3 stays 3.x).
  5. `npx projen` and `yarn install`: package.json and yarn.lock follow.

A major the parent wasn't written for may break it: the upgrade's MR/PR build is the test, and it
doesn't merge unless that passes. An entry is never removed here (its descriptor stops appearing
once it is resolved); delete one by hand when its parent moved on.

Exit 0 (or nothing to fix) | 20 failed. Last stdout line `RESULT code=<n> step=advisories`.
"""
import argparse
import json
import os
import re
import subprocess
import sys

DEFAULT_FILE = os.path.join("build", "security-resolutions.json")
TIMEOUT = 300

# Semver through the semver package every projen project has (no Python semver library here).
SEMVER_JS = r"""
const semver = require('semver');
const q = JSON.parse(require('fs').readFileSync(0, 'utf-8'));
const out = {};
for (const [name, p] of Object.entries(q)) {
  const bad = (v) => p.ranges.some((r) => semver.satisfies(v, r, { includePrerelease: false }));
  const vulnerable = Object.fromEntries(Object.entries(p.descriptors).filter(([, v]) => bad(v)));
  if (!Object.keys(vulnerable).length) continue;
  const floor = semver.maxSatisfying(Object.values(vulnerable), '*');
  const fixed = p.published.filter((v) => semver.valid(v) && !semver.prerelease(v) && semver.gt(v, floor) && !bad(v)).sort(semver.compare)[0];
  // A descriptor whose own range takes the fix needs no resolution: the upgrade's `yarn up -R`
  // moves it (this step runs after it).
  const outside = fixed ? Object.fromEntries(Object.entries(vulnerable).filter(([r]) => !semver.satisfies(fixed, r))) : vulnerable;
  if (!Object.keys(outside).length) continue;
  out[name] = { vulnerable: outside, fixed: fixed || null };
}
process.stdout.write(JSON.stringify(out));
"""


class Fail(Exception):
    pass


def say(msg):
    print(msg, file=sys.stderr, flush=True)


def run(cmd, input=None, check=True):
    r = subprocess.run(cmd, capture_output=True, text=True, input=input, timeout=TIMEOUT)
    if check and r.returncode != 0:
        raise Fail(f"{' '.join(cmd[:4])} failed: {(r.stderr or r.stdout).strip()[-400:]}")
    return r


def audit():
    """{package: {"ranges": [...], "urls": [...]}} from yarn's audit (exit 1 when it found any)."""
    r = run(["yarn", "npm", "audit", "--all", "--recursive", "--json"], check=False)
    found = {}
    for line in r.stdout.splitlines():
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        c = entry.get("children") or {}
        # A deprecation notice has a text ID ("eslint (deprecation)") and no range to fix.
        if not isinstance(c.get("ID"), int) or not c.get("Vulnerable Versions"):
            continue
        a = found.setdefault(entry["value"], {"ranges": [], "urls": []})
        a["ranges"].append(c["Vulnerable Versions"])
        a["urls"].append(c.get("URL", ""))
    if r.returncode not in (0, 1) and not found:
        raise Fail(f"yarn npm audit failed: {(r.stderr or r.stdout).strip()[-400:]}")
    return found


DESCRIPTOR = re.compile(r'^((?:@[^@/]+/)?[^@]+)@npm:(.+)$')


def lock_descriptors(path="yarn.lock"):
    """{name: {range: version}} for every npm descriptor in yarn.lock (yarn berry's format)."""
    out, keys = {}, []
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line and not line[0].isspace() and line.rstrip().endswith(":") and not line.startswith("#"):
                keys = [k.strip().strip('"') for k in line.rstrip()[:-1].strip('"').split(",")]
            elif line.startswith("  version: ") and keys:
                version = line.split(":", 1)[1].strip().strip('"')
                for k in keys:
                    m = DESCRIPTOR.match(k.strip('"'))
                    if m:
                        out.setdefault(m.group(1), {})[m.group(2)] = version
                keys = []
    return out


def published(name):
    r = run(["yarn", "npm", "info", name, "--fields", "versions", "--json"])
    data = json.loads(r.stdout or "{}")
    return data.get("versions") or []


def plan(found, lock):
    query = {name: {"ranges": a["ranges"], "descriptors": lock.get(name, {}), "published": published(name)}
             for name, a in found.items() if lock.get(name)}
    if not query:
        return {}
    r = run(["node", "-e", SEMVER_JS], input=json.dumps(query))
    return json.loads(r.stdout or "{}")


def direct_dependencies(path="package.json"):
    """The project's own dependencies (every kind): their versions are the project's choice."""
    try:
        data = json.load(open(path))
    except (OSError, ValueError):
        return set()
    return {n for k in ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies") for n in (data.get(k) or {})}


def fix(path):
    found = audit()
    if not found:
        say("✓  no advisories.")
        return False
    decided = plan(found, lock_descriptors())
    current = json.load(open(path)) if os.path.isfile(path) else {}
    changed = False
    direct = direct_dependencies()
    for name, d in sorted(decided.items()):
        if name in direct:
            # A resolution would silently override the project's own pin (a library's minimum
            # aws-cdk-lib): moving it is a decision about what the project supports.
            say(f"⚠  {name} is a direct dependency the upgrade didn't move past {', '.join(found[name]['ranges'])}: "
                f"raise its version in .projenrc.ts{' to ' + d['fixed'] if d['fixed'] else ''} (left for a person).")
            continue
        if not d["fixed"]:
            say(f"⚠  {name}: no published version is outside {', '.join(found[name]['ranges'])}; left for a person.")
            continue
        for rng, version in sorted(d["vulnerable"].items()):
            key, to = f"{name}@{rng}", f"^{d['fixed']}"
            entry = {"to": to, "advisories": sorted(set(u for u in found[name]["urls"] if u))}
            if current.get(key) != entry:
                current[key] = entry
                changed = True
                say(f"→  {key} ({version}) resolves to {to}: {', '.join(entry['advisories'])}")
    if not changed:
        say("✓  every advisory with a fix is resolved already.")
        return False
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    with open(path, "w") as f:
        json.dump(dict(sorted(current.items())), f, indent=2)
        f.write("\n")
    # package.json is projen's: it writes the resolutions from the file. Then the lockfile follows.
    run(["npx", "projen"])
    run(["yarn", "install", "--no-immutable"])
    left = [n for n in audit() if n in decided and decided[n]["fixed"]]
    if left:
        say(f"⚠  still reported after the resolutions: {', '.join(left)} (the build will show why).")
    return True


def main(argv=None):
    p = argparse.ArgumentParser(prog="advisories.py", description="Resolve advisories no dependency range allows a fix for.")
    p.add_argument("command", choices=["fix"])
    p.add_argument("--file", default=DEFAULT_FILE, help=f"the committed resolutions (default {DEFAULT_FILE})")
    a = p.parse_args(argv)
    try:
        fix(a.file)
        code = 0
    except (Fail, subprocess.TimeoutExpired, OSError, ValueError) as e:
        say(f"❌ {e}")
        code = 20
    print(f"RESULT code={code} step=advisories")
    return code


if __name__ == "__main__":
    sys.exit(main())
