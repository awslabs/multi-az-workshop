// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { chartDigest, istioImageSources, pullFirst } from '../../src/cdk/build-assets';

// The shape helm writes an index.yaml in: one `  - ` item per chart version, each with its digest
// and its urls (absolute, as blob.istio.io's, or relative to the index).
const INDEX = `apiVersion: v1
entries:
  base:
  - apiVersion: v2
    created: "2026-11-09T18:58:07Z"
    description: Helm chart for deploying Istio cluster resources
    digest: ${'a'.repeat(64)}
    keywords:
    - istio
    name: base
    urls:
    - https://blob.istio.io/istio-release/charts/base-1.32.0.tgz
    version: 1.32.0
  - apiVersion: v2
    digest: ${'b'.repeat(64)}
    name: base
    urls:
    - https://blob.istio.io/istio-release/charts/base-1.31.0.tgz
    version: 1.31.0
  aws-load-balancer-controller:
  - apiVersion: v2
    digest: "${'c'.repeat(64)}"
    name: aws-load-balancer-controller
    urls:
    - aws-load-balancer-controller-3.6.3.tgz
    version: 3.6.3
generated: "2026-11-13T01:41:30Z"
`;

describe('chartDigest', () => {
  test("the digest of the item whose urls name the file, an absolute url's", () => {
    expect(chartDigest(INDEX, 'repo', 'base-1.32.0.tgz')).toBe('a'.repeat(64));
    expect(chartDigest(INDEX, 'repo', 'base-1.31.0.tgz')).toBe('b'.repeat(64));
  });

  test("a relative url's, digest quoted", () => {
    expect(chartDigest(INDEX, 'repo', 'aws-load-balancer-controller-3.6.3.tgz')).toBe('c'.repeat(64));
  });

  test('a file no item names, or a suffix of another, is refused', () => {
    expect(() => chartDigest(INDEX, 'repo', 'base-1.30.0.tgz')).toThrow('0 digests for base-1.30.0.tgz');
    expect(() => chartDigest(INDEX, 'repo', 'se-1.32.0.tgz')).toThrow('0 digests');
  });
});

describe('istioImageSources', () => {
  test("Google's Docker Hub cache first, then Docker Hub; saved under Docker Hub's name", () => {
    expect(istioImageSources('pilot', '1.32.1')).toEqual({
      name: 'docker.io/istio/pilot:1.32.1-distroless',
      sources: ['mirror.gcr.io/istio/pilot:1.32.1-distroless', 'docker.io/istio/pilot:1.32.1-distroless'],
    });
  });
});

describe('pullFirst', () => {
  const { name, sources } = istioImageSources('proxyv2', '1.32.1');
  const [mirror, hub] = sources;

  /** A docker that serves only the refs in `serves`, recording every call. */
  function fakeDocker(serves: string[]) {
    const calls: string[][] = [];
    const exec = (cmd: string, args: string[]) => {
      calls.push([cmd, ...args]);
      if (args[0] === 'pull' && !serves.includes(args[args.length - 1])) throw new Error('toomanyrequests');
    };
    const sleeps: number[] = [];
    return { calls, exec, sleeps, sleep: (s: number) => { sleeps.push(s); } };
  }

  beforeEach(() => jest.spyOn(console, 'log').mockImplementation(() => undefined));
  afterEach(() => jest.restoreAllMocks());

  test('the mirror serves it: one pull for arm64, tagged with the Docker Hub name, no wait', () => {
    const docker = fakeDocker([mirror]);
    expect(pullFirst(name, sources, docker.exec, docker.sleep)).toBe(mirror);
    expect(docker.calls).toEqual([
      ['docker', 'pull', '--platform', 'linux/arm64', mirror],
      ['docker', 'tag', mirror, name],
    ]);
    expect(docker.sleeps).toEqual([]);
  });

  test('Docker Hub refusing the runner (Dec 2026) no longer fails the build while the mirror serves', () => {
    const docker = fakeDocker([mirror]);
    expect(() => pullFirst(name, sources, docker.exec, docker.sleep)).not.toThrow();
    expect(docker.calls.some((c) => c[1] === 'pull' && c.includes(hub))).toBe(false);
  });

  test('a tag the mirror lacks falls through to Docker Hub in the same round, untagged', () => {
    const docker = fakeDocker([hub]);
    expect(pullFirst(name, sources, docker.exec, docker.sleep)).toBe(hub);
    expect(docker.calls).toEqual([
      ['docker', 'pull', '--platform', 'linux/arm64', mirror],
      ['docker', 'pull', '--platform', 'linux/arm64', hub],
    ]);
    expect(docker.sleeps).toEqual([]);
  });

  test('every source refused: rounds with backoff, then it fails naming the sources', () => {
    const docker = fakeDocker([]);
    expect(() => pullFirst(name, sources, docker.exec, docker.sleep, 3))
      .toThrow(`docker pull ${name} failed 3 times from ${mirror}, ${hub}`);
    expect(docker.calls).toHaveLength(6);
    expect(docker.sleeps).toHaveLength(2);
    expect(docker.sleeps[1]).toBeGreaterThan(docker.sleeps[0]);
  });

  test('a later round succeeds after a wait', () => {
    let refused = 2;
    const calls: string[] = [];
    const exec = (_: string, args: string[]) => {
      calls.push(args.join(' '));
      if (args[0] === 'pull' && refused-- > 0) throw new Error('toomanyrequests');
    };
    const sleeps: number[] = [];
    expect(pullFirst(name, sources, exec, (s) => { sleeps.push(s); })).toBe(mirror);
    expect(sleeps).toHaveLength(1);
  });

  test('one source, its own name: never tagged', () => {
    const docker = fakeDocker([hub]);
    pullFirst(hub, [hub], docker.exec, docker.sleep);
    expect(docker.calls).toEqual([['docker', 'pull', '--platform', 'linux/arm64', hub]]);
  });
});
