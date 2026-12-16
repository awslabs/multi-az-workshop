#!/usr/bin/env node
// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
/**
 * The web app's image (src/app/rust/Dockerfile), built from the repository root: its builder and
 * base from build/versions.json (RUST_BUILDER, ALPINE), for linux/arm64 (the fleet, the cluster,
 * the CI runners).
 *
 * `npx projen test:rust` runs `ts-node src/cdk/rust-image.ts test`: the Dockerfile's test stage,
 * every test of the cargo workspace in the pinned toolchain (no Rust on the host needed).
 */
import { execFileSync } from 'child_process';
import * as path from 'path';
import { CreVersions } from '@cre/constructs';

const PLATFORM = 'linux/arm64';
const DOCKERFILE = 'src/app/rust/Dockerfile';

export interface RustImageOptions {
  /** The Dockerfile stage: `test` runs the tests; omitted, the runtime image. */
  readonly target?: 'test';
  /** Cargo features (`fail`: Lab 7's failing build). */
  readonly features?: string[];
  /** The local tag of the runtime image. */
  readonly tag?: string;
}

/** The `docker build` arguments for the image (an argument list: no shell). */
export function rustImageArgs(versions: CreVersions, options: RustImageOptions = {}): string[] {
  const image = (name: string) => {
    const e = versions.entry(name, 'container-image');
    return `${e.image}:${e.version}`;
  };
  const args = ['build', '--platform', PLATFORM, '--file', DOCKERFILE,
    '--build-arg', `BUILDER=${image('RUST_BUILDER')}`, '--build-arg', `BASE=${image('ALPINE')}`];
  if (options.features?.length) args.push('--build-arg', `FEATURES=${options.features.join(',')}`);
  if (options.target) args.push('--target', options.target);
  if (options.tag) args.push('--tag', options.tag);
  args.push('.');
  return args;
}

export function buildRustImage(options: RustImageOptions = {}): void {
  const versions = CreVersions.fromFile(path.resolve('build', 'versions.json'));
  execFileSync('docker', rustImageArgs(versions, options), { stdio: 'inherit' });
}

if (require.main === module) {
  const [mode] = process.argv.slice(2);
  if (mode !== 'test') {
    console.error('usage: rust-image.ts test');
    process.exit(2);
  }
  buildRustImage({ target: 'test' });
}
