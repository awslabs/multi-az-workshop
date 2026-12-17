// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { Aws } from 'aws-cdk-lib';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as xray from 'aws-cdk-lib/aws-xray';
import { Construct } from 'constructs';

export interface TransactionSearchProps {
  /**
   * The share of spans X-Ray indexes as trace summaries (all of them are kept in aws/spans).
   * @default 100: a workshop's traffic is small, and every request should be findable
   */
  readonly indexingPercentage?: number;
}

/**
 * Turns on X-Ray Transaction Search in the account and region: the app's spans reach X-Ray only
 * through its OTLP endpoint (the CloudWatch agent's OpenTelemetry section), which takes spans only
 * once Transaction Search is on. The setting is the account's, not the stack's, as the workshop's
 * deploys showed (us-east-2, Dec 2026): a create where it is already on succeeds, and deleting the
 * stack leaves it on (`aws xray get-trace-segment-destination` still says XRay, ACTIVE). The
 * stack's Logs resource policy does go with the stack, so X-Ray can write spans to aws/spans again
 * only once a stack creates it again. See "Using Transaction Search with CloudFormation" in the
 * CloudWatch user guide.
 */
export class TransactionSearch extends Construct {
  public readonly config: xray.CfnTransactionSearchConfig;

  /** The CloudWatch Logs resource policy that lets X-Ray write the spans */
  public readonly resourcePolicy: logs.CfnResourcePolicy;

  constructor(scope: Construct, id: string, props: TransactionSearchProps = {}) {
    super(scope, id);

    // X-Ray writes the spans to CloudWatch Logs: aws/spans, and Application Signals' data group.
    const access = this.resourcePolicy = new logs.CfnResourcePolicy(this, 'XRayLogsAccess', {
      // Account-wide names: the stack's own, so another stack's policy is never replaced.
      policyName: `${Aws.STACK_NAME}-TransactionSearchAccess`,
      policyDocument: JSON.stringify({
        Version: '2012-10-17',
        Statement: [
          {
            Sid: 'TransactionSearchXRayAccess',
            Effect: 'Allow',
            Principal: { Service: 'xray.amazonaws.com' },
            Action: 'logs:PutLogEvents',
            Resource: [
              `arn:${Aws.PARTITION}:logs:${Aws.REGION}:${Aws.ACCOUNT_ID}:log-group:aws/spans:*`,
              `arn:${Aws.PARTITION}:logs:${Aws.REGION}:${Aws.ACCOUNT_ID}:log-group:/aws/application-signals/data:*`,
            ],
            Condition: {
              ArnLike: { 'aws:SourceArn': `arn:${Aws.PARTITION}:xray:${Aws.REGION}:${Aws.ACCOUNT_ID}:*` },
              StringEquals: { 'aws:SourceAccount': Aws.ACCOUNT_ID },
            },
          },
        ],
      }),
    });

    this.config = new xray.CfnTransactionSearchConfig(this, 'Config', {
      indexingPercentage: props.indexingPercentage ?? 100,
    });
    this.config.addDependency(access);
  }
}
