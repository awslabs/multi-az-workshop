// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { AwsCdkTypeScriptApp } from 'projen/lib/awscdk';

/**
 * The workshop's own build tasks, in the project type's lifecycle:
 *  - compile: every asset (src/cdk/build-assets.ts: the app's images and bundles, the charts and
 *    images for ECR, kubectl and docker compose), after pre-compile emptied assets/, before the
 *    synth that takes the images and charts as CDK assets;
 *  - test: the Rust workspace's tests (in the pinned builder image), after jest and eslint.
 * The guide's "on your own" download (assets/content.zip) is the release's zip, which publish puts there.
 */
export function createBuildTasks(project: AwsCdkTypeScriptApp): void {
  const buildAssets = project.addTask('build:assets', {
    description: 'Build all workshop assets: assets/ (fetched by name) and the ECR images and charts (dist/ecr-import)',
    exec: 'ts-node -P tsconfig.json --prefer-ts-exts src/cdk/build-assets.ts',
  });

  project.compileTask.spawn(buildAssets);

  const testRust = project.addTask('test:rust', {
    description: 'Run the Rust workspace\'s tests in the pinned toolchain (the test stage of src/app/rust/Dockerfile)',
    exec: 'ts-node -P tsconfig.json --prefer-ts-exts src/cdk/rust-image.ts test',
  });
  project.testTask.spawn(testRust);

}
