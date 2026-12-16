// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as path from 'path';
import { CreVersions } from '@cre/constructs';
import { rustImageArgs } from '../../src/cdk/rust-image';

describe('rustImageArgs', () => {
  const versions = CreVersions.fromFile(path.resolve('build', 'versions.json'));
  const builder = versions.entry('RUST_BUILDER', 'container-image');
  const base = versions.entry('ALPINE', 'container-image');

  test('builds for arm64 from the repository root, with both bases from versions.json', () => {
    const args = rustImageArgs(versions);
    expect(args.slice(0, 5)).toEqual(['build', '--platform', 'linux/arm64', '--file', 'src/app/rust/Dockerfile']);
    expect(args).toContain(`BUILDER=${builder.image}:${builder.version}`);
    expect(args).toContain(`BASE=${base.image}:${base.version}`);
    expect(args[args.length - 1]).toBe('.');
    expect(args).not.toContain('--target');
  });

  test('the test stage, and the failing build', () => {
    expect(rustImageArgs(versions, { target: 'test' })).toEqual(expect.arrayContaining(['--target', 'test']));
    expect(rustImageArgs(versions, { features: ['fail'], tag: 'app:fail' })).toEqual(expect.arrayContaining(['FEATURES=fail', '--tag', 'app:fail']));
  });
});
