// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { App, Stack } from 'aws-cdk-lib';
import { Template } from 'aws-cdk-lib/assertions';
import { TransactionSearch } from '../../../src/cdk/lib/constructs/transaction-search';

describe('TransactionSearch', () => {
  const stack = new Stack(new App(), 'Test');
  new TransactionSearch(stack, 'TransactionSearch');
  const template = Template.fromStack(stack);

  test('indexes every span by default', () => {
    template.hasResourceProperties('AWS::XRay::TransactionSearchConfig', { IndexingPercentage: 100 });
  });

  test('lets X-Ray write only the spans log groups, from this account', () => {
    const policies = template.findResources('AWS::Logs::ResourcePolicy');
    const [policy] = Object.values(policies);
    const document = JSON.parse(JSON.stringify(policy.Properties.PolicyDocument));
    const text = JSON.stringify(document);
    expect(text).toContain('xray.amazonaws.com');
    expect(text).toContain('logs:PutLogEvents');
    expect(text).toContain('log-group:aws/spans:*');
    expect(text).toContain('aws:SourceAccount');
  });

  test('creates the resource policy before turning Transaction Search on', () => {
    const [config] = Object.values(template.findResources('AWS::XRay::TransactionSearchConfig'));
    const [policyId] = Object.keys(template.findResources('AWS::Logs::ResourcePolicy'));
    expect(config.DependsOn).toContain(policyId);
  });
});
