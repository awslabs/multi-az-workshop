// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as fs from 'fs';
import * as path from 'path';
import { APP_LOCAL_IMAGE, CLOUDWATCH_AGENT_LOCAL_IMAGE } from '../../src/cdk/lib/asset-files';

/** The name Docker shows for a reference: docker.io's prefix (and library/ for official images) dropped. */
const dockerShort = (ref: string) => ref.replace(/^docker\.io\/(library\/)?/, '');

describe('the image names the EC2 fleet loads', () => {
  const compose = fs.readFileSync(path.join(__dirname, '..', '..', 'src', 'app', 'docker', 'docker-compose.yml'), 'utf-8');
  const composeImages = [...compose.matchAll(/^\s+image: (\S+)$/gm)].map((m) => m[1]);

  test('are fully qualified, so podman saves them as they are (not as localhost/<name>)', () => {
    for (const ref of [APP_LOCAL_IMAGE, CLOUDWATCH_AGENT_LOCAL_IMAGE]) expect(ref).toMatch(/^docker\.io\//);
  });

  test('load as the names docker-compose.yml runs', () => {
    expect(composeImages).toEqual([dockerShort(APP_LOCAL_IMAGE), dockerShort(CLOUDWATCH_AGENT_LOCAL_IMAGE)]);
  });
});
