// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as cdk from 'aws-cdk-lib';
import { App, Stack } from 'aws-cdk-lib';
import { Template } from 'aws-cdk-lib/assertions';
import { IpV6NetworkStack } from '../../../src/cdk/lib/nested-stacks/ipv6-network-stack';
import { synthesizeStack, getResourceCount, resourceOf } from '../../helpers/stack-helpers';

describe('IpV6NetworkStack', () => {
  let app: App;
  let parentStack: Stack;
  const testAzs = ['us-east-1a', 'us-east-1b', 'us-east-1c'];

  beforeEach(() => {
    app = new App();
    parentStack = new Stack(app, 'ParentStack', {
      env: { region: 'us-east-1', account: '123456789012' },
    });

    // Create required parameters for NestedStackWithSource
    new cdk.CfnParameter(parentStack, 'AssetsBucketName', {
      type: 'String',
      default: 'test-assets-bucket',
    });
    new cdk.CfnParameter(parentStack, 'AssetsBucketPrefix', {
      type: 'String',
      default: 'test-prefix/',
    });
  });

  describe('stack creation', () => {
    test('synthesizes without errors', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });
      expect(() => synthesizeStack(networkStack)).not.toThrow();
    });

    test('creates nested stack resource', () => {
      new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });
      const template = Template.fromStack(parentStack);
      template.resourceCountIs('AWS::CloudFormation::Stack', 1);
    });

    test('extends NestedStackWithSource', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });
      expect(networkStack).toBeInstanceOf(Stack);
    });
  });

  describe('VPC creation with IPv6 support', () => {
    test('creates VPC with correct AZ configuration', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      template.resourceCountIs('AWS::EC2::VPC', 1);
    });

    test('configures VPC with correct CIDR block', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      template.hasResourceProperties('AWS::EC2::VPC', {
        CidrBlock: '192.168.0.0/16',
        EnableDnsHostnames: true,
        EnableDnsSupport: true,
      });
    });

    test('does not create internet gateway', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      template.resourceCountIs('AWS::EC2::InternetGateway', 0);
    });

    test('exposes VPC as public property', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      expect(networkStack.vpc).toBeDefined();
      expect(networkStack.vpc.vpcId).toBeDefined();
    });
  });

  describe('subnet configuration', () => {
    test('creates isolated subnets', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      const subnetCount = getResourceCount(template, 'AWS::EC2::Subnet');
      expect(subnetCount).toBe(testAzs.length);
    });

    test('configures subnets with correct CIDR mask', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      expect(networkStack.vpc.isolatedSubnets).toHaveLength(testAzs.length);
      for (const subnet of networkStack.vpc.isolatedSubnets) {
        expect(resourceOf(template, networkStack, subnet).Properties.CidrBlock).toMatch(/^192\.168\.\d+\.0\/24$/);
      }
    });

    test('creates subnets in specified availability zones', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      const zones = networkStack.vpc.isolatedSubnets.map((subnet) => resourceOf(template, networkStack, subnet).Properties.AvailabilityZone);
      expect(zones).toEqual(testAzs);
    });

    test('creates route tables for subnets', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      const routeTableCount = getResourceCount(template, 'AWS::EC2::RouteTable');
      expect(routeTableCount).toBeGreaterThan(0);
    });
  });

  describe('availability zone configuration', () => {
    test('stores availability zone names', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      expect(networkStack.availabilityZoneNames).toEqual(testAzs);
    });

    test('handles different number of availability zones', () => {
      const twoAzs = ['us-west-2a', 'us-west-2b'];
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: twoAzs,
      });

      expect(networkStack.availabilityZoneNames).toEqual(twoAzs);

      const template = Template.fromStack(networkStack);
      const subnetCount = getResourceCount(template, 'AWS::EC2::Subnet');
      expect(subnetCount).toBe(twoAzs.length);
    });
  });

  describe('VPC endpoints', () => {
    test('creates the S3 gateway endpoint', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      const s3 = resourceOf(template, networkStack, networkStack.s3Endpoint);
      expect(s3.Properties.VpcEndpointType).toBe('Gateway');
      expect(JSON.stringify(s3.Properties.ServiceName)).toContain('.s3');
    });

    // What the isolated subnets reach AWS through: the agents (logs, monitoring, X-Ray's OTLP
    // traces), the app (Secrets Manager, STS), SSM, CodeDeploy, ECR and EKS.
    test.each([
      'ssm', 'ssmmessages', 'ec2messages', 'logs', 'monitoring', 'xray', 'secretsmanager', 'sts',
      'codedeploy', 'codedeploy-commands-secure', 'ecr.api', 'ecr.dkr', 'eks', 'eks-auth',
    ])('creates the %s interface endpoint, private DNS on', (shortName) => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      const endpoint = networkStack.interfaceEndpoints[shortName];
      expect(endpoint).toBeDefined();
      const resource = resourceOf(template, networkStack, endpoint);
      expect(resource.Properties.VpcEndpointType).toBe('Interface');
      expect(resource.Properties.PrivateDnsEnabled).toBe(true);
    });

    test('creates a security group for each interface endpoint', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      for (const endpoint of Object.values(networkStack.interfaceEndpoints)) {
        expect(resourceOf(template, networkStack, endpoint).Properties.SecurityGroupIds).toHaveLength(1);
      }
    });
  });

  describe('stack parameters', () => {
    test('accepts availability zone names as parameter', () => {
      const customAzs = ['eu-west-1a', 'eu-west-1b'];
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: customAzs,
      });

      expect(networkStack.availabilityZoneNames).toEqual(customAzs);
    });
  });

  describe('VPC properties', () => {
    test('VPC has correct properties exposed', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      expect(networkStack.vpc.vpcId).toBeDefined();
      expect(networkStack.vpc.vpcCidrBlock).toBeDefined();

      // Verify the VPC CIDR in the template
      const template = Template.fromStack(networkStack);
      template.hasResourceProperties('AWS::EC2::VPC', {
        CidrBlock: '192.168.0.0/16',
      });
    });

    test('VPC has isolated subnets', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      expect(networkStack.vpc.isolatedSubnets).toBeDefined();
      expect(networkStack.vpc.isolatedSubnets.length).toBe(testAzs.length);
    });

    test('VPC does not restrict default security group', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);
      expect(resourceOf(template, networkStack, networkStack.vpc).Type).toBe('AWS::EC2::VPC');
      // When restrictDefaultSecurityGroup is false, no custom resource is created
      expect(getResourceCount(template, 'Custom::VpcRestrictDefaultSG')).toBe(0);
    });
  });

  describe('CloudFormation resources', () => {
    test('creates all required resource types', () => {
      const networkStack = new IpV6NetworkStack(parentStack, 'NetworkStack', {
        availabilityZoneNames: testAzs,
      });

      const template = Template.fromStack(networkStack);

      template.resourceCountIs('AWS::EC2::VPC', 1);
      expect(getResourceCount(template, 'AWS::EC2::Subnet')).toBeGreaterThan(0);
      expect(getResourceCount(template, 'AWS::EC2::RouteTable')).toBeGreaterThan(0);
      expect(getResourceCount(template, 'AWS::EC2::VPCEndpoint')).toBeGreaterThan(0);
      expect(getResourceCount(template, 'AWS::EC2::SecurityGroup')).toBeGreaterThan(0);
    });
  });
});
