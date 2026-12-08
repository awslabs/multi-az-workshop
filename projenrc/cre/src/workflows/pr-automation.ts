import type { GitHub } from 'projen/lib/github';
import { GithubWorkflow } from 'projen/lib/github';
import { JobPermission } from 'projen/lib/github/workflows-model';
import type { JobStep } from 'projen/lib/github/workflows-model';

/**
 * The PR automation, without `pull_request_target` (GitHub blocks it by default in public
 * repositories, and it runs with secrets on every PR event).
 *
 *  - `pull-request-lint` runs on `pull_request`: it only reads the title, which a read-only token
 *    can, fork PRs included.
 *  - `auto-approve` and `auto-queue` run on `workflow_run`, after the `build` workflow of a PR
 *    succeeded. GitHub runs a `workflow_run` workflow from the default branch only, never the PR's
 *    copy, so a PR can't change who is approved; and the job gets a write token and secrets, which
 *    approving and enabling auto-merge need. (Plain `pull_request` would run the PR's own copy.)
 *
 * The event carries no PR, so each job looks it up and acts only when every check passes
 * (PR_GATE): exactly one open PR into the default branch whose head is the commit that was built;
 * its head repository is this repository (never a fork); its author, the account whose push
 * started the build, and whoever re-ran it are trusted (by numeric account ID, never by login); it has the job's label. The approval is of that commit, and
 * auto-merge is pinned to it, so a commit pushed later needs its own build and approval. Nothing is
 * checked out and no artifact is read; the event's values reach the shell only through `env:`.
 *
 * Two workflows, so either can be used without the other; the checks are one script, the same in both.
 */

/** The build workflow whose successful PR runs start them. */
export const BUILD_WORKFLOW_NAME = 'build';

export interface PrAutomationOptions {
  /** The numeric IDs of who may author the PR and push the commit, space-separated (trustedIds). */
  readonly trusted: string;
  /** The repository's default branch. */
  readonly defaultBranch: string;
  /** The token step for auto-merge (the App's: a GITHUB_TOKEN merge starts no workflow). */
  readonly tokenSteps: JobStep[];
  /** That step's token expression. */
  readonly tokenRef: string;
}

/**
 * The shell check both jobs run first. Prints `pr=<n>` to $GITHUB_OUTPUT when every condition
 * holds, else says which failed and prints nothing (the next steps are skipped). LABELS is a
 * space-separated list: any one of them is enough.
 */
export const PR_GATE = [
  'set -euo pipefail',
  // The open PRs whose head is exactly the built commit, from this repository, into the default branch.
  'prs="$(gh api "repos/$GH_REPO/commits/$HEAD_SHA/pulls" --jq \'[.[] | select(.state == "open" and .head.sha == env.HEAD_SHA and .head.repo.full_name == env.GH_REPO and .base.ref == env.BASE)] | map(.number | tostring) | join(" ")\')"',
  'set -- $prs',
  'if [ "$#" != 1 ]; then echo "No single open PR from this repository at $HEAD_SHA (found: ${prs:-none}): nothing to do."; exit 0; fi',
  'pr="$1"',
  // Accounts are compared by numeric ID: a renamed account's old login can be registered by anyone.
  'IFS=$\'\\t\' read -r author author_id <<<"$(gh api "repos/$GH_REPO/pulls/$pr" --jq \'[.user.login, .user.id] | @tsv\')"',
  'labels="$(gh api "repos/$GH_REPO/pulls/$pr" --jq \'[.labels[].name] | join(" ")\')"',
  'trusted() { case " $TRUSTED_IDS " in *" $1 "*) return 0;; esac; return 1; }',
  'if ! trusted "$author_id"; then echo "PR #$pr is by $author (ID $author_id), who isn\'t trusted: nothing to do."; exit 0; fi',
  'if ! trusted "$PUSHER_ID"; then echo "The build of PR #$pr ran for a push by $PUSHER (ID $PUSHER_ID), who isn\'t trusted: nothing to do."; exit 0; fi',
  // A re-run counts as its starter's: someone untrusted re-running a build approves nothing.
  'if ! trusted "$RERUN_BY_ID"; then echo "The build of PR #$pr was run by $RERUN_BY (ID $RERUN_BY_ID), who isn\'t trusted: nothing to do."; exit 0; fi',
  'has=""; for l in $LABELS; do case " $labels " in *" $l "*) has=1;; esac; done',
  'if [ -z "$has" ]; then echo "PR #$pr has none of the labels $LABELS: nothing to do."; exit 0; fi',
  'echo "pr=$pr" >> "$GITHUB_OUTPUT"',
].join('\n');

function gateStep(trusted: string, defaultBranch: string, labels: string[], token: string): JobStep {
  return {
    name: 'The PR this build was for, if it qualifies',
    id: 'gate',
    env: {
      GH_TOKEN: token,
      GH_REPO: '${{ github.repository }}',
      HEAD_SHA: '${{ github.event.workflow_run.head_sha }}',
      PUSHER: '${{ github.event.workflow_run.actor.login }}',
      PUSHER_ID: '${{ github.event.workflow_run.actor.id }}',
      RERUN_BY: '${{ github.event.workflow_run.triggering_actor.login }}',
      RERUN_BY_ID: '${{ github.event.workflow_run.triggering_actor.id }}',
      BASE: defaultBranch,
      TRUSTED_IDS: trusted,
      LABELS: labels.join(' '),
    },
    run: PR_GATE,
  };
}

/** A successful build of a pull request: never a merge-group run, a dispatch or a failed build. */
const AFTER_PR_BUILD = "github.event.workflow_run.event == 'pull_request' && github.event.workflow_run.conclusion == 'success'";

function workflowRun(github: GitHub, name: string): GithubWorkflow {
  const wf = new GithubWorkflow(github, name);
  wf.on({ workflowRun: { workflows: [BUILD_WORKFLOW_NAME], types: ['completed'] } });
  return wf;
}

/** `auto-approve`: approves the built commit of a qualifying PR labelled `auto-approve`, once. */
export function addAutoApproveWorkflow(github: GitHub, opts: PrAutomationOptions): void {
  const wf = workflowRun(github, 'auto-approve');
  wf.addJob('approve', {
    runsOn: ['ubuntu-latest'],
    permissions: { contents: JobPermission.READ, pullRequests: JobPermission.WRITE },
    if: AFTER_PR_BUILD,
    steps: [
      gateStep(opts.trusted, opts.defaultBranch, ['auto-approve'], '${{ secrets.GITHUB_TOKEN }}'),
      {
        name: 'Approve the commit that was built',
        if: "steps.gate.outputs.pr != ''",
        env: { GH_TOKEN: '${{ secrets.GITHUB_TOKEN }}', GH_REPO: '${{ github.repository }}', PR: '${{ steps.gate.outputs.pr }}', HEAD_SHA: '${{ github.event.workflow_run.head_sha }}' },
        // Once per commit: a re-run of the build doesn't send its author another review email.
        run: [
          'set -euo pipefail',
          'done="$(gh api "repos/$GH_REPO/pulls/$PR/reviews" --jq \'[.[] | select(.state == "APPROVED" and .commit_id == env.HEAD_SHA and .user.login == "github-actions[bot]")] | length\')"',
          'if [ "$done" != 0 ]; then echo "PR #$PR is approved at $HEAD_SHA already."; exit 0; fi',
          'gh api -X POST "repos/$GH_REPO/pulls/$PR/reviews" -f event=APPROVE -f commit_id="$HEAD_SHA" >/dev/null',
          'echo "Approved PR #$PR at $HEAD_SHA."',
        ].join('\n'),
      },
    ],
  });
}

/** `auto-queue`: enables auto-merge (squash) of a qualifying PR labelled `auto-approve` or `auto-merge`, pinned to the built commit. */
export function addAutoQueueWorkflow(github: GitHub, opts: PrAutomationOptions): void {
  const wf = workflowRun(github, 'auto-queue');
  wf.addJob('enableAutoQueue', {
    runsOn: ['ubuntu-latest'],
    permissions: { contents: JobPermission.READ, pullRequests: JobPermission.READ },
    if: AFTER_PR_BUILD,
    steps: [
      gateStep(opts.trusted, opts.defaultBranch, ['auto-approve', 'auto-merge'], '${{ secrets.GITHUB_TOKEN }}'),
      // The App's token only once the PR qualified.
      ...opts.tokenSteps.map((s) => ({ ...s, if: "steps.gate.outputs.pr != ''" })),
      {
        name: 'Enable auto-merge of the commit that was built',
        if: "steps.gate.outputs.pr != ''",
        env: { GH_TOKEN: opts.tokenRef, GH_REPO: '${{ github.repository }}', PR: '${{ steps.gate.outputs.pr }}', HEAD_SHA: '${{ github.event.workflow_run.head_sha }}' },
        run: 'gh pr merge --auto --squash --match-head-commit "$HEAD_SHA" "$PR" --repo "$GH_REPO"',
      },
    ],
  });
}

/** `pull-request-lint` on `pull_request` instead of projen's `pull_request_target` (same event types). */
export function lintOnPullRequest(github: GitHub): void {
  const file = github.tryFindWorkflow('pull-request-lint')?.file;
  if (!file) return;
  file.addDeletionOverride('on.pull_request_target');
  file.addOverride('on.pull_request', { types: ['labeled', 'opened', 'synchronize', 'reopened', 'ready_for_review', 'edited'] });
  // Its job only ran for these two events; now only the first comes.
  file.addOverride('jobs.validate.if', "github.event_name == 'pull_request'");
}
