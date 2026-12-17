// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { IOperation } from '@cdklabs/multi-az-observability';
import * as cdk from 'aws-cdk-lib';
import * as logs from 'aws-cdk-lib/aws-logs';
import { Construct } from 'constructs';

/**
 * Props for OperationLogQueries
 */
export interface OperationLogQueriesProps {
  /**
   * Log groups to query
   */
  readonly logGroups: logs.ILogGroup[];

  /**
   * Operation to create queries for
   */
  readonly operation: IOperation;

  /**
   * Suffix to add to query names
   */
  readonly nameSuffix: string;

  /**
   * Availability zone IDs
   */
  readonly availabilityZoneIds: string[];
}

/**
 * Creates CloudWatch Insights query definitions for an operation
 */
/** One scope's three queries: every request, the high-latency ones, the faults. */
export interface LogQuerySet {
  readonly requests: logs.QueryDefinition;
  readonly highLatencyRequests: logs.QueryDefinition;
  readonly faults: logs.QueryDefinition;
}

export class OperationLogQueries extends Construct {
  /** The queries across the region */
  public readonly regional: LogQuerySet;

  /** The queries for each availability zone, by its ID (`use2-az1`) */
  public readonly perAvailabilityZone: Readonly<Record<string, LogQuerySet>>;

  constructor(scope: Construct, id: string, props: OperationLogQueriesProps) {
    super(scope, id);

    // Regional request log query
    const regionalRequests = new logs.QueryDefinition(this, props.operation.operationName + 'RequestsLogQuery', {
      logGroups: props.logGroups,
      queryDefinitionName:
        cdk.Fn.ref('AWS::Region') + '-' + props.operation.operationName.toLowerCase() + '-requests' + props.nameSuffix,
      queryString: new logs.QueryString({
        fields: ['RequestId', 'SuccessLatency', '`AZ-ID`'],
        filterStatements: [`Operation = "${props.operation.operationName}"`],
        limit: 1000,
        sort: '@timestamp',
      }),
    });

    // Regional high latency log query
    const regionalHighLatency = new logs.QueryDefinition(this, props.operation.operationName + 'HighLatencyRequestsLogQuery', {
      logGroups: props.logGroups,
      queryDefinitionName:
        cdk.Fn.ref('AWS::Region') +
        '-' +
        props.operation.operationName +
        '-high-latency-requests' +
        props.nameSuffix,
      queryString: new logs.QueryString({
        fields: ['RequestId', 'SuccessLatency', '`AZ-ID`'],
        filterStatements: [
          `Operation = "${props.operation.operationName}"`,
          `SuccessLatency > ${props.operation.serverSideLatencyMetricDetails.successAlarmThreshold}`,
        ],
        limit: 1000,
        sort: '@timestamp',
      }),
    });

    // Regional fault log query
    const regionalFaults = new logs.QueryDefinition(this, props.operation.operationName + 'FaultLogQuery', {
      logGroups: props.logGroups,
      queryDefinitionName:
        cdk.Fn.ref('AWS::Region') + '-' + props.operation.operationName + '-faults' + props.nameSuffix,
      queryString: new logs.QueryString({
        fields: ['RequestId', 'SuccessLatency', '`AZ-ID`'],
        filterStatements: [`Operation = "${props.operation.operationName}"`, 'Fault = 1 or Failure = 1'],
        limit: 1000,
        sort: '@timestamp',
      }),
    });

    this.regional = { requests: regionalRequests, highLatencyRequests: regionalHighLatency, faults: regionalFaults };

    // Per-AZ queries
    const perAvailabilityZone: Record<string, LogQuerySet> = {};
    for (let i = 0; i < props.availabilityZoneIds.length; i++) {
      const azId = props.availabilityZoneIds[i];

      // AZ request log query
      const requests = new logs.QueryDefinition(this, props.operation.operationName + 'az' + i + 'AZRequestsLogQuery', {
        logGroups: props.logGroups,
        queryDefinitionName: azId + '-' + props.operation.operationName + '-requests' + props.nameSuffix,
        queryString: new logs.QueryString({
          fields: ['RequestId', 'SuccessLatency', '`AZ-ID`'],
          filterStatements: [`\`AZ-ID\` = "${azId}"`, `Operation = "${props.operation.operationName}"`],
          limit: 1000,
          sort: '@timestamp',
        }),
      });

      // AZ high latency log query
      const highLatencyRequests = new logs.QueryDefinition(this, props.operation.operationName + 'az' + i + 'HighLatencyLogQuery', {
        logGroups: props.logGroups,
        queryDefinitionName: azId + '-' + props.operation.operationName + '-high-latency-requests' + props.nameSuffix,
        queryString: new logs.QueryString({
          fields: ['RequestId', 'SuccessLatency', '`AZ-ID`'],
          filterStatements: [
            `\`AZ-ID\` = "${azId}"`,
            `Operation = "${props.operation.operationName}"`,
            `SuccessLatency > ${props.operation.serverSideLatencyMetricDetails.successAlarmThreshold}`,
          ],
          limit: 1000,
          sort: '@timestamp',
        }),
      });

      // AZ fault log query
      const faults = new logs.QueryDefinition(this, props.operation.operationName + 'az' + i + 'FaultLogQuery', {
        logGroups: props.logGroups,
        queryDefinitionName: azId + '-' + props.operation.operationName + '-faults' + props.nameSuffix,
        queryString: new logs.QueryString({
          fields: ['RequestId', 'SuccessLatency', '`AZ-ID`'],
          filterStatements: [
            `\`AZ-ID\` = "${azId}"`,
            `Operation = "${props.operation.operationName}"`,
            'Fault = 1 or Failure = 1',
          ],
          limit: 1000,
          sort: '@timestamp',
        }),
      });
      perAvailabilityZone[azId] = { requests, highLatencyRequests, faults };
    }
    this.perAvailabilityZone = perAvailabilityZone;
  }
}
