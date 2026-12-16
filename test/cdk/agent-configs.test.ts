// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as fs from 'fs';

/** The fleet's CloudWatch agents: the host's (cw-agent-config.json) and the app's (docker-compose.yml). */
describe('the fleet agent configurations', () => {
  const compose = fs.readFileSync('src/app/docker/docker-compose.yml', 'utf-8');

  test('the app container sends traces over OTLP to the agent container, not to an X-Ray daemon', () => {
    expect(compose).toContain('OTEL_EXPORTER_OTLP_ENDPOINT=http://cwagent:4318');
    expect(compose).not.toContain('AWS_XRAY_DAEMON_ADDRESS');
  });

  test("the agent container's config: EMF, and an OTLP receiver every container can reach", () => {
    const line = compose.split('\n').find((l) => l.includes('CW_CONFIG_CONTENT='))!;
    const config = JSON.parse(line.slice(line.indexOf('CW_CONFIG_CONTENT=') + 'CW_CONFIG_CONTENT='.length).replace(/'\s*$/, ''));
    expect(config.logs.metrics_collected.emf).toEqual({});
    expect(config.opentelemetry.collect.otlp).toEqual({ http_endpoint: '0.0.0.0:4318', grpc_endpoint: '0.0.0.0:4317' });
    expect(config.traces).toBeUndefined();
  });

  test('the host agent collects no traces (the app sends them to its container agent)', () => {
    const host = JSON.parse(fs.readFileSync('src/cdk/configs/cw-agent-config.json', 'utf-8'));
    expect(host.traces).toBeUndefined();
  });

  test('no one-box configuration is left', () => {
    expect(fs.existsSync('src/cdk/configs/cw-agent-onebox-config.json')).toBe(false);
    expect(fs.readFileSync('src/cdk/lib/nested-stacks/ec2-fleet-stack.ts', 'utf-8')).not.toMatch(/onebox/i);
  });
});
