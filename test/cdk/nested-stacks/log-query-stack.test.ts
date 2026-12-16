// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { IService } from '@cdklabs/multi-az-observability';
import { App, Stack } from 'aws-cdk-lib';
import { Template } from 'aws-cdk-lib/assertions';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as elbv2 from 'aws-cdk-lib/aws-elasticloadbalancingv2';
import * as logs from 'aws-cdk-lib/aws-logs';
import { OperationLogQueries } from '../../../src/cdk/lib/constructs/operation-log-queries';
import { LogQueryStack } from '../../../src/cdk/lib/nested-stacks/log-query-stack';
import { createService } from '../../../src/cdk/lib/utils/service-factory';
import { createMockVpc, createMockLoadBalancer, createMockLogGroup } from '../../helpers/mock-factories';
import { synthesizeStack, getResourceCount, resourceOf } from '../../helpers/stack-helpers';

/** Every query definition of a set of operations' queries: the regional ones and each AZ's */
function queriesOf(byOperation: Readonly<Record<string, OperationLogQueries>>): logs.QueryDefinition[] {
  return Object.values(byOperation)
    .flatMap((queries) => [queries.regional, ...Object.values(queries.perAvailabilityZone)])
    .flatMap((set) => [set.requests, set.highLatencyRequests, set.faults]);
}

describe('LogQueryStack', () => {
  let app: App;
  let parentStack: Stack;
  let vpc: ec2.Vpc;
  let loadBalancer: elbv2.ILoadBalancerV2;
  let service: IService;
  let serverLogGroup: any;
  let canaryLogGroup: any;
  const availabilityZoneIds = ['use1-az1', 'use1-az2', 'use1-az3'];

  beforeEach(() => {
    app = new App();
    parentStack = new Stack(app, 'ParentStack', {
      env: { region: 'us-east-1', account: '123456789012' },
    });
    vpc = createMockVpc(parentStack, { azCount: 3 });
    loadBalancer = createMockLoadBalancer(parentStack, { type: 'application', vpc });
    serverLogGroup = createMockLogGroup(parentStack, 'ServerLogGroup');
    canaryLogGroup = createMockLogGroup(parentStack, 'CanaryLogGroup');
    service = createService({
      loadBalancer,
      vpc,
      serverLogGroups: [serverLogGroup],
    });
  });

  describe('stack creation', () => {
    test('synthesizes without errors', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      expect(() => synthesizeStack(logQueryStack)).not.toThrow();
    });

    test('creates nested stack resource', () => {
      new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(parentStack);
      template.resourceCountIs('AWS::CloudFormation::Stack', 1);
    });
  });

  describe('CloudWatch Insights query creation', () => {
    test('creates query definitions for server-side logs', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);

      // Should create queries for each operation (4 operations in service)
      // Each operation gets: regional requests, regional high latency, regional faults
      // Plus per-AZ: requests, high latency, faults (3 queries * 3 AZs = 9)
      // Total per operation: 3 regional + 9 per-AZ = 12 queries
      // Total for 4 operations: 48 queries
      expect(getResourceCount(template, 'AWS::Logs::QueryDefinition')).toBeGreaterThan(0);
    });

    test('creates query definitions for canary logs when provided', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        canaryLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);

      // Should create queries for both server and canary logs
      expect(getResourceCount(template, 'AWS::Logs::QueryDefinition')).toBeGreaterThan(0);
    });

    test('does not create canary queries when canary log group is not provided', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      expect(logQueryStack.canaryQueries).toEqual({});
      expect(Object.keys(logQueryStack.serverQueries)).toEqual(['Signin', 'Pay', 'Ride', 'Home']);
      expect(text(logQueryStack.serverQueries.Ride.regional.requests)).toBeDefined();
    });
  });

  describe('query configuration for operations', () => {
    test('creates queries for each operation in the service', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);

      // Service has 4 operations: Signin, Pay, Ride, Home
      // Each operation gets 3 regional queries + 9 per-AZ queries = 12 queries per operation
      // Total: 4 operations * 12 queries = 48 queries
      expect(getResourceCount(template, 'AWS::Logs::QueryDefinition')).toBe(48);
    });

    test('creates multiple query types per operation', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      for (const [operation, queries] of Object.entries(logQueryStack.serverQueries)) {
        const { requests, highLatencyRequests, faults } = queries.regional;
        for (const q of [requests, highLatencyRequests, faults]) expect(text(q)).toContain(`Operation = "${operation}"`);
      }
    });

    test('creates queries with different filter types', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      const { requests, highLatencyRequests, faults } = logQueryStack.serverQueries.Pay.regional;
      expect(text(requests)).not.toContain('SuccessLatency >');
      expect(text(highLatencyRequests)).toContain('SuccessLatency >');
      expect(text(faults)).toContain('Fault = 1 or Failure = 1');
    });

    test('creates per-AZ queries with AZ-ID filters', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      for (const queries of Object.values(logQueryStack.serverQueries)) {
        expect(Object.keys(queries.perAvailabilityZone)).toEqual(availabilityZoneIds);
        for (const [azId, set] of Object.entries(queries.perAvailabilityZone)) {
          for (const q of [set.requests, set.highLatencyRequests, set.faults]) expect(text(q)).toContain(`\`AZ-ID\` = "${azId}"`);
        }
      }
    });
  });

  describe('log group integration', () => {
    test('associates queries with server log group', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);

      const queries = queriesOf(logQueryStack.serverQueries);
      expect(queries).toHaveLength(48);
      for (const query of queries) {
        expect(resourceOf(template, logQueryStack, query).Properties.LogGroupNames).toHaveLength(1);
      }
    });

    test('associates canary queries with canary log group when provided', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        canaryLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);

      // With canary log group, should have double the queries (48 server + 48 canary = 96)
      expect(getResourceCount(template, 'AWS::Logs::QueryDefinition')).toBe(96);

      // The server and the canary queries read different log groups
      const serverGroups = resourceOf(template, logQueryStack, queriesOf(logQueryStack.serverQueries)[0]).Properties.LogGroupNames;
      const canaryQueries = queriesOf(logQueryStack.canaryQueries);
      expect(canaryQueries).toHaveLength(48);
      for (const query of canaryQueries) {
        const groups = resourceOf(template, logQueryStack, query).Properties.LogGroupNames;
        expect(groups).toHaveLength(1);
        expect(groups).not.toEqual(serverGroups);
      }
    });
  });

  describe('stack parameters', () => {
    test('accepts required parameters', () => {
      expect(() => {
        new LogQueryStack(parentStack, 'LogQueryStack', {
          serverSideLogGroup: serverLogGroup,
          service,
          availabilityZoneIds,
        });
      }).not.toThrow();
    });

    test('accepts optional canary log group parameter', () => {
      expect(() => {
        new LogQueryStack(parentStack, 'LogQueryStack', {
          serverSideLogGroup: serverLogGroup,
          canaryLogGroup,
          service,
          availabilityZoneIds,
        });
      }).not.toThrow();
    });
  });

  describe('query definitions', () => {
    test('query definitions have correct structure', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);

      // Verify each query has required properties
      for (const query of queriesOf(logQueryStack.serverQueries)) {
        const properties = resourceOf(template, logQueryStack, query).Properties;
        expect(properties.QueryString).toBeDefined();
        expect(properties.LogGroupNames).toBeDefined();
      }
    });

    test('query strings contain operation filters', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      for (const [operation, queries] of Object.entries(logQueryStack.serverQueries)) {
        const all = queriesOf({ [operation]: queries });
        expect(all).toHaveLength(3 + 3 * availabilityZoneIds.length);
        for (const q of all) expect(text(q)).toContain(`Operation = "${operation}"`);
      }
    });

    test('high latency queries include latency threshold filter', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      for (const queries of Object.values(logQueryStack.serverQueries)) {
        for (const set of [queries.regional, ...Object.values(queries.perAvailabilityZone)]) {
          expect(text(set.highLatencyRequests)).toContain('SuccessLatency >');
        }
      }
    });

    test('fault queries include fault filter', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      for (const queries of Object.values(logQueryStack.serverQueries)) {
        for (const set of [queries.regional, ...Object.values(queries.perAvailabilityZone)]) {
          expect(text(set.faults)).toContain('Fault = 1 or Failure = 1');
        }
      }
    });

    test('per-AZ queries include AZ-ID filter', () => {
      const logQueryStack = new LogQueryStack(parentStack, 'LogQueryStack', {
        serverSideLogGroup: serverLogGroup,
        service,
        availabilityZoneIds,
      });
      const template = Template.fromStack(logQueryStack);
      const text = (q: logs.QueryDefinition): string => resourceOf(template, logQueryStack, q).Properties.QueryString;

      for (const azId of availabilityZoneIds) {
        for (const queries of Object.values(logQueryStack.serverQueries)) {
          const set = queries.perAvailabilityZone[azId];
          for (const q of [set.requests, set.highLatencyRequests, set.faults]) expect(text(q)).toContain(`\`AZ-ID\` = "${azId}"`);
        }
      }
    });
  });
});
