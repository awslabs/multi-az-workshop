// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { App, Stack } from 'aws-cdk-lib';
import { Template } from 'aws-cdk-lib/assertions';
import { TransactionSearch } from '../../../src/cdk/lib/constructs/transaction-search';
import { logicalIdOf, resourceOf } from '../../helpers/stack-helpers';

describe('TransactionSearch', () => {
  const stack = new Stack(new App(), 'Test');
  const search = new TransactionSearch(stack, 'TransactionSearch');
  const template = Template.fromStack(stack);

  test('indexes every span by default', () => {
    template.hasResourceProperties('AWS::XRay::TransactionSearchConfig', { IndexingPercentage: 100 });
  });

  test('lets X-Ray write only the spans log groups, from this account', () => {
    const text = JSON.stringify(resourceOf(template, stack, search.resourcePolicy).Properties.PolicyDocument);
    expect(text).toContain('xray.amazonaws.com');
    expect(text).toContain('logs:PutLogEvents');
    expect(text).toContain('log-group:aws/spans:*');
    expect(text).toContain('aws:SourceAccount');
  });

  test('creates the resource policy before turning Transaction Search on', () => {
    const config = resourceOf(template, stack, search.config);
    expect(config.DependsOn).toContain(logicalIdOf(stack, search.resourcePolicy));
  });
});
