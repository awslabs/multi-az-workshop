// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as fs from 'fs';
import { CreApp as App } from '@cre/constructs';
import { Template, Match } from 'aws-cdk-lib/assertions';
import { MultiAZWorkshopStack } from '../../src/cdk/lib/multi-az-workshop-stack';
import { ApplicationRecoveryControllerStack } from '../../src/cdk/lib/nested-stacks/application-recovery-controller-stack';
import {
  synthesizeStack,
  getParameters,
  getOutputs,
  assertResourceExists,
  assertParameterExists,
  assertResourceCount,
  getResourceCount,
  resourceOf,
} from '../helpers';

// Mock the file system to provide versions.json for EKS stack
jest.mock('fs', () => {
  const actual = jest.requireActual('fs');
  const originalReadFileSync = actual.readFileSync;

  return {
    ...actual,
    readFileSync: jest.fn((path: any, options?: any) => {
      // A fixed copy, so the weekly version update never changes what these tests see.
      if (path.toString().endsWith('build/versions.json')) {
        return originalReadFileSync(`${process.cwd()}/test/fixtures/versions.json`, 'utf-8');
      }
      return originalReadFileSync(path, options);
    }),
  };
});

describe('MultiAZWorkshopStack', () => {
  // Create a shared stack instance for most tests to avoid repeated synthesis
  let sharedApp: App;
  let sharedStack: MultiAZWorkshopStack;
  let sharedTemplate: Template;

  beforeAll(() => {
    sharedApp = new App();
    sharedStack = new MultiAZWorkshopStack(sharedApp, 'TestStack', {
      region: 'us-east-1',
    });
    sharedTemplate = Template.fromStack(sharedStack);
  });

  describe('synthesis', () => {
    test('synthesizes without errors', () => {
      expect(() => {
        sharedApp.synth();
      }).not.toThrow();
    });

    test('synthesizes with different regions', () => {
      const regions = ['us-west-2', 'eu-west-1'];

      regions.forEach((region) => {
        const app = new App();
        expect(() => {
          new MultiAZWorkshopStack(app, `TestStack-${region}`, {
            region,
          });
          app.synth();
        }).not.toThrow();
      });
    });

    test('stack can be synthesized and template extracted', () => {
      expect(() => synthesizeStack(sharedStack)).not.toThrow();
      const template = synthesizeStack(sharedStack);
      expect(template).toBeDefined();
    });
  });

  describe('parameters', () => {
    let template: Template;

    beforeAll(() => {
      template = sharedTemplate;
    });

    test('creates all required CloudFormation parameters', () => {
      assertParameterExists(template, 'AssetsBucketName');
      assertParameterExists(template, 'AssetsBucketPrefix');
      assertParameterExists(template, 'ParticipantRoleName');
    });

    test('AssetsBucketName and AssetsBucketPrefix are CreStack\'s, with no default (contentspec.yaml passes them)', () => {
      template.hasParameter('AssetsBucketName', { Type: 'String', Default: Match.absent() });
      template.hasParameter('AssetsBucketPrefix', { Type: 'String', Default: Match.absent() });
    });

    test('ParticipantRoleName comes from Workshop Studio (its magic value), with no default', () => {
      template.hasParameter('ParticipantRoleName', { Type: 'String', Default: Match.absent() });
      expect(sharedStack.parameterSources.get('ParticipantRoleName')).toEqual({
        kind: 'env', variable: 'WS_PARTICIPANT_ROLE_NAME', optional: false, magic: 'ParticipantRoleName',
      });
    });

    test('all parameters have valid types', () => {
      const parameters = getParameters(template);
      const paramValues = Object.values(parameters);
      expect(paramValues.length).toBeGreaterThan(0);
      paramValues.forEach((param: any) => {
        // Parameters can be String or AWS::SSM::Parameter::Value<String>
        expect(param.Type).toMatch(/String/);
      });
    });

    test('no other parameter needs a value: the stack takes only the assets bucket, prefix and the participant role', () => {
      expect(Object.keys(getParameters(template)).sort()).toEqual(['AssetsBucketName', 'AssetsBucketPrefix', 'ParticipantRoleName']);
    });
  });

  describe('nested stacks', () => {
    let template: Template;

    beforeAll(() => {
      template = sharedTemplate;
    });

    test('creates multiple nested stacks', () => {
      // Should have at least 5 nested stacks (network, database, ec2, eks, etc.)
      expect(getResourceCount(template, 'AWS::CloudFormation::Stack')).toBeGreaterThanOrEqual(5);
    });

    test('nested stacks include network, database, EC2, and EKS stacks', () => {
      for (const nested of [sharedStack.networkStack, sharedStack.databaseStack, sharedStack.ec2Stack, sharedStack.eksStack]) {
        expect(resourceOf(template, sharedStack, nested.nestedStackResource!).Type).toBe('AWS::CloudFormation::Stack');
      }
    });

    test('nested stacks receive parameters from parent stack', () => {
      // The database stack takes the VPC from the network stack
      const database = resourceOf(template, sharedStack, sharedStack.databaseStack.nestedStackResource!);
      expect(Object.keys(database.Properties.Parameters).length).toBeGreaterThan(0);
    });

    test('nested stacks have template URLs', () => {
      for (const nested of [sharedStack.networkStack, sharedStack.databaseStack, sharedStack.ec2Stack, sharedStack.eksStack,
        sharedStack.codeDeployStack, sharedStack.faultInjectionStack]) {
        expect(resourceOf(template, sharedStack, nested.nestedStackResource!).Properties.TemplateURL).toBeDefined();
      }
    });
  });

  describe('outputs', () => {
    let template: Template;

    beforeAll(() => {
      template = sharedTemplate;
    });

    test('template has outputs section', () => {
      const outputs = getOutputs(template);
      expect(outputs).toBeDefined();
    });

    test('outputs are properly formatted', () => {
      const outputs = getOutputs(template);
      Object.entries(outputs).forEach(([key, output]: [string, any]) => {
        expect(output).toHaveProperty('Value');
        expect(key).toBeTruthy();
      });
    });
  });

  describe('core resources', () => {
    let template: Template;

    beforeAll(() => {
      template = sharedTemplate;
    });

    test('creates VPC in nested stack', () => {
      Template.fromStack(sharedStack.networkStack).resourceCountIs('AWS::EC2::VPC', 1);
    });

    test('creates database cluster in nested stack', () => {
      Template.fromStack(sharedStack.databaseStack).resourceCountIs('AWS::RDS::DBCluster', 1);
    });

    test('creates load balancer', () => {
      assertResourceCount(template, 'AWS::ElasticLoadBalancingV2::LoadBalancer', 1);
    });

    test('creates load balancer with zonal shift enabled', () => {
      template.hasResourceProperties(
        'AWS::ElasticLoadBalancingV2::LoadBalancer',
        {
          LoadBalancerAttributes: Match.arrayWith([
            Match.objectLike({
              Key: 'zonal_shift.config.enabled',
              Value: 'true',
            }),
          ]),
        },
      );
    });

    test('creates SSM parameters for asset locations', () => {
      assertResourceCount(template, 'AWS::SSM::Parameter', 3);
    });

    test('creates BucketPath SSM parameter', () => {
      template.hasResourceProperties('AWS::SSM::Parameter', {
        Name: 'BucketPath',
        Type: 'String',
      });
    });

    test('creates Region SSM parameter', () => {
      template.hasResourceProperties('AWS::SSM::Parameter', {
        Name: 'Region',
        Type: 'String',
      });
    });

    test('creates DeploymentAsset SSM parameter', () => {
      template.hasResourceProperties('AWS::SSM::Parameter', {
        Name: 'DeploymentAsset',
        Type: 'String',
      });
    });

    test('creates log group with correct configuration', () => {
      template.hasResourceProperties('AWS::Logs::LogGroup', {
        LogGroupName: '/multi-az-workshop/frontend',
        RetentionInDays: 7,
      });
    });

    test('creates security group for ALB', () => {
      assertResourceExists(template, 'AWS::EC2::SecurityGroup');
    });

    test('creates ALB listener on port 80', () => {
      template.hasResourceProperties(
        'AWS::ElasticLoadBalancingV2::Listener',
        {
          Port: 80,
          Protocol: 'HTTP',
        },
      );
    });

    test('creates target groups in nested stacks', () => {
      Template.fromStack(sharedStack.ec2Stack).resourceCountIs('AWS::ElasticLoadBalancingV2::TargetGroup', 1);
    });

    test('creates auto scaling group in nested stack', () => {
      Template.fromStack(sharedStack.ec2Stack).resourceCountIs('AWS::AutoScaling::AutoScalingGroup', 1);
    });

    test('creates launch template in nested stack', () => {
      Template.fromStack(sharedStack.ec2Stack).resourceCountIs('AWS::EC2::LaunchTemplate', 1);
    });
  });

  describe('conditional logic', () => {
    test('creates EKS resources in nested stack', () => {
      const template = sharedTemplate;

      // EKS cluster is created in the EKS nested stack
      expect(resourceOf(template, sharedStack, sharedStack.eksStack.nestedStackResource!).Type).toBe('AWS::CloudFormation::Stack');
    });

    test('creates EKS listener rule for specific paths', () => {
      const template = sharedTemplate;

      // Should have listener rule for EKS paths
      template.hasResourceProperties(
        'AWS::ElasticLoadBalancingV2::ListenerRule',
        {
          Conditions: Match.arrayWith([
            Match.objectLike({
              Field: 'path-pattern',
              PathPatternConfig: {
                Values: ['/home', '/signin'],
              },
            }),
          ]),
          Priority: 1,
        },
      );
    });

    test('stack synthesizes successfully in different regions', () => {
      const regions = ['us-east-1', 'us-west-2', 'eu-west-1', 'ap-southeast-1'];

      regions.forEach((region) => {
        const app = new App();
        expect(() => {
          new MultiAZWorkshopStack(app, `TestStack-${region}`, {
            region,
          });
          app.synth();
        }).not.toThrow();
      });
    });

    test('creates availability zone mapper custom resources', () => {
      const template = sharedTemplate;

      // Availability zone mapper creates Lambda functions
      assertResourceExists(template, 'AWS::Lambda::Function');
    });

    test('configures resources for three availability zones in nested stacks', () => {
      const template = sharedTemplate;

      // Subnets are in the nested network stack: one per AZ for each subnet type
      expect(sharedStack.networkStack.vpc.isolatedSubnets).toHaveLength(3);
      expect(resourceOf(template, sharedStack, sharedStack.networkStack.nestedStackResource!).Type)
        .toBe('AWS::CloudFormation::Stack');
    });

    test('creates CodeDeploy resources in nested stack', () => {
      const template = sharedTemplate;

      // CodeDeploy resources are in their nested stack
      expect(resourceOf(template, sharedStack, sharedStack.codeDeployStack.nestedStackResource!).Type)
        .toBe('AWS::CloudFormation::Stack');
    });

    test('creates observability resources', () => {
      const template = sharedTemplate;

      // Should have CloudWatch alarms
      assertResourceExists(template, 'AWS::CloudWatch::Alarm');
    });

    test('creates fault injection and SSM resources in nested stacks', () => {
      const template = sharedTemplate;

      // FIS and SSM resources are in the fault injection nested stack
      expect(resourceOf(template, sharedStack, sharedStack.faultInjectionStack.nestedStackResource!).Type)
        .toBe('AWS::CloudFormation::Stack');
    });
  });

  describe('integration', () => {
    test('no template names a partition (arn:aws:): every ARN takes AWS::Partition, so it deploys in any partition', () => {
      const dir = sharedApp.synth().directory;
      const templates = fs.readdirSync(dir).filter((f: string) => f.endsWith('.template.json'));
      expect(templates.length).toBeGreaterThan(5);
      const offenders = templates.filter((f: string) => fs.readFileSync(`${dir}/${f}`, 'utf-8').includes('arn:aws:'));
      expect(offenders).toEqual([]);
    });

    test('all major components are created together', () => {
      const template = sharedTemplate;

      // Verify major resource types exist in main stack
      // Note: Some resources like VPC, RDS, ASG are in nested stacks
      const expectedResources = [
        'AWS::Logs::LogGroup',
        'AWS::SSM::Parameter',
        'AWS::CloudFormation::Stack',
        'AWS::EC2::SecurityGroup',
      ];

      expectedResources.forEach((resourceType) => {
        assertResourceExists(template, resourceType);
      });
    });

    test('nested stacks are properly integrated', () => {
      const template = sharedTemplate;

      // Should have multiple nested stacks
      expect(getResourceCount(template, 'AWS::CloudFormation::Stack')).toBeGreaterThan(5);
    });

    test('stack has proper resource dependencies', () => {
      // Stack should synthesize without circular dependencies
      expect(() => sharedApp.synth()).not.toThrow();
    });
  });

  describe('evacuation methods', () => {
    // Create stacks for each evacuation method once
    let arcStack: MultiAZWorkshopStack;
    let arcTemplate: Template;

    beforeAll(() => {
      const arcApp = new App({
        context: {
          evacuationMethod: 'ARC',
        },
      });
      arcStack = new MultiAZWorkshopStack(arcApp, 'ARCStack', {
        region: 'us-east-1',
      });
      arcTemplate = Template.fromStack(arcStack);
    });

    test('creates stack with ARC evacuation method', () => {
      expect(arcStack).toBeDefined();
      expect(arcTemplate).toBeDefined();
    });

    test('creates stack with different evacuation methods', () => {
      const evacuationMethods = [
        { method: 'SelfManagedHttpEndpoint_APIG', stackName: 'TestStack-APIG' },
        { method: 'SelfManagedHttpEndpoint_S3', stackName: 'TestStack-S3' },
      ];

      evacuationMethods.forEach(({ method, stackName }) => {
        const app = new App({
          context: {
            evacuationMethod: method,
          },
        });

        expect(() => {
          new MultiAZWorkshopStack(app, stackName, {
            region: 'us-east-1',
          });
          app.synth();
        }).not.toThrow();
      });
    });

    test('creates stack with ZonalShift evacuation method (default)', () => {
      // Default stack already uses ZonalShift
      expect(sharedStack).toBeDefined();
      expect(sharedTemplate).toBeDefined();
    });

    test('ARC evacuation method creates nested stacks', () => {
      // ARC: the ARC cluster, the health checks that read its routing controls, and zonal DNS
      expect(arcStack.evacuationStack).toBeInstanceOf(ApplicationRecoveryControllerStack);
      for (const nested of [arcStack.evacuationStack!, arcStack.healthChecksStack!, arcStack.zonalDnsStack!]) {
        expect(resourceOf(arcTemplate, arcStack, nested.nestedStackResource!).Type).toBe('AWS::CloudFormation::Stack');
      }
    });

    test('ZonalShift evacuation method creates nested stacks', () => {
      // Zonal shift needs no evacuation, health check or zonal DNS stack
      expect(sharedStack.evacuationStack).toBeUndefined();
      expect(sharedStack.healthChecksStack).toBeUndefined();
      expect(sharedStack.zonalDnsStack).toBeUndefined();
    });
  });

  describe('IPv6 support', () => {
    let ipv6Stack: MultiAZWorkshopStack;
    let ipv6Template: Template;

    beforeAll(() => {
      const ipv6App = new App({
        context: {
          ipV6Enabled: true,
        },
      });
      ipv6Stack = new MultiAZWorkshopStack(ipv6App, 'IPv6Stack', {
        region: 'us-east-1',
      });
      ipv6Template = Template.fromStack(ipv6Stack);
    });

    test('creates stack with IPv6 enabled', () => {
      expect(ipv6Stack).toBeDefined();
      expect(ipv6Template).toBeDefined();
    });

    test('IPv6 enabled creates stack successfully', () => {
      // Verify the stack was created with IPv6 context
      expect(ipv6Stack).toBeDefined();

      // Verify security groups exist (ALB security group is created)
      assertResourceExists(ipv6Template, 'AWS::EC2::SecurityGroup');

      // Verify the network stack is created with IPv6
      expect(ipv6Stack.networkStack.vpc.ipV6Enabled).toBe(true);
    });

    test('IPv6 enabled adds IPv6 ingress rule to ALB security group', () => {
      const group = resourceOf(ipv6Template, ipv6Stack, ipv6Stack.loadBalancerSecurityGroup);
      const rules: any[] = group.Properties.SecurityGroupIngress;
      expect(rules).toEqual(expect.arrayContaining([
        expect.objectContaining({ IpProtocol: 'tcp', FromPort: 80, ToPort: 80, CidrIp: expect.anything() }),
        expect.objectContaining({ IpProtocol: 'tcp', FromPort: 80, ToPort: 80, CidrIpv6: expect.anything() }),
      ]));
    });
  });
});


