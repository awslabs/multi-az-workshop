// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { IService } from '@cdklabs/multi-az-observability';
import * as cdk from 'aws-cdk-lib';
import * as logs from 'aws-cdk-lib/aws-logs';
import { OperationLogQueries } from '../constructs/operation-log-queries';

/**
 * Props for Log Query Stack
 */
export interface LogQueryStackProps extends cdk.NestedStackProps {
  /**
   * Log group for server-side logs
   */
  readonly serverSideLogGroup: logs.ILogGroup;

  /**
   * Log group for canary logs (optional)
   */
  readonly canaryLogGroup?: logs.ILogGroup;

  /**
   * Service definition containing operations
   */
  readonly service: IService;

  /**
   * Availability zone IDs
   */
  readonly availabilityZoneIds: string[];
}

/**
 * Nested stack that creates CloudWatch Insights queries for service operations
 */
export class LogQueryStack extends cdk.NestedStack {
  /** The server-side log's queries, by operation name */
  public readonly serverQueries: Readonly<Record<string, OperationLogQueries>>;

  /** The canary log's queries, by operation name (none without a canary log group) */
  public readonly canaryQueries: Readonly<Record<string, OperationLogQueries>>;

  constructor(scope: cdk.Stack, id: string, props: LogQueryStackProps) {
    super(scope, id, props);
    const serverQueries: Record<string, OperationLogQueries> = {};
    const canaryQueries: Record<string, OperationLogQueries> = {};

    // Create log queries for each operation in the service
    for (const operation of props.service.operations) {
      // Create server-side log queries
      serverQueries[operation.operationName] = new OperationLogQueries(this, `${operation.operationName}ServerLogQueries`, {
        logGroups: [props.serverSideLogGroup],
        operation: operation,
        nameSuffix: '-server',
        availabilityZoneIds: props.availabilityZoneIds,
      });

      // Create canary log queries if canary log group is provided
      if (props.canaryLogGroup) {
        canaryQueries[operation.operationName] = new OperationLogQueries(this, `${operation.operationName}CanaryLogQueries`, {
          logGroups: [props.canaryLogGroup],
          operation: operation,
          nameSuffix: '-canary',
          availabilityZoneIds: props.availabilityZoneIds,
        });
      }
    }
    this.serverQueries = serverQueries;
    this.canaryQueries = canaryQueries;
  }
}
