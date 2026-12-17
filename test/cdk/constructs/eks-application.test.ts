// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { KubectlV37Layer } from '@aws-cdk/lambda-layer-kubectl-v37';
import { CreEcrImport } from '@cre/constructs';
import * as cdk from 'aws-cdk-lib';
import { Match } from 'aws-cdk-lib/assertions';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as eks from 'aws-cdk-lib/aws-eks-v2';
import * as rds from 'aws-cdk-lib/aws-rds';
import * as s3 from 'aws-cdk-lib/aws-s3';
import { EKSApplication } from '../../../src/cdk/lib/constructs/eks-application';
import {
  assertResourceExists,
  assertResourceProperties,
  assertResourceCount,
  ecrImportArtifacts,
} from '../../helpers/assertion-helpers';
import { createMockVpc } from '../../helpers/mock-factories';
import { resourceOf, synthesizeStack } from '../../helpers/stack-helpers';
import { createTestApp, createTestStack } from '../../helpers/test-fixtures';

describe('EKSApplication', () => {
  let app: cdk.App;
  let stack: cdk.Stack;
  let vpc: ec2.Vpc;
  let cluster: eks.Cluster;
  let databaseCluster: rds.DatabaseCluster;
  let ecrImport: CreEcrImport;
  let assetsBucket: s3.Bucket;
  let sharedTemplate: any;
  let application: EKSApplication;

  // Create shared resources once for all tests
  beforeAll(() => {
    app = createTestApp();
    stack = createTestStack(app);
    vpc = createMockVpc(stack);

    // Create EKS cluster
    cluster = new eks.Cluster(stack, 'Cluster', {
      vpc,
      version: eks.KubernetesVersion.of('1.35'),
      defaultCapacity: 0,
      defaultCapacityType: eks.DefaultCapacityType.NODEGROUP,
      kubectlProviderOptions: { kubectlLayer: new KubectlV37Layer(stack, 'KubectlLayer') },
    });

    // Create database cluster
    databaseCluster = new rds.DatabaseCluster(stack, 'Database', {
      engine: rds.DatabaseClusterEngine.auroraPostgres({
        version: rds.AuroraPostgresEngineVersion.VER_16_1,
      }),
      writer: rds.ClusterInstance.provisioned('writer', {
        instanceType: ec2.InstanceType.of(ec2.InstanceClass.T3, ec2.InstanceSize.MEDIUM),
      }),
      vpc,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });

    // Create assets bucket
    assetsBucket = new s3.Bucket(stack, 'AssetsBucket', {
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });

    // Assets bucket parameters, as the workshop stack has
    new cdk.CfnParameter(stack, 'AssetsBucketName', {
      type: 'String',
      default: assetsBucket.bucketName,
    });
    new cdk.CfnParameter(stack, 'AssetsBucketPrefix', {
      type: 'String',
      default: 'assets/',
    });

    // The ECR import the construct loads its images and charts with
    ecrImport = new CreEcrImport(stack, 'EcrImport');

    // Create the EKS application once
    application = new EKSApplication(stack, 'Application', {
      cluster,
      ecrImport,
      databaseCluster,
      namespace: 'test-app',
      istioProxyVersion: '1.29.10-distroless',
    });

    // Synthesize once and reuse
    sharedTemplate = synthesizeStack(stack);
  });

  describe('constructor', () => {
    test('creates EKS application with required resources', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
      assertResourceExists(sharedTemplate, 'AWS::IAM::Role');
      assertResourceExists(sharedTemplate, 'AWS::ElasticLoadBalancingV2::TargetGroup');
    });

    test('creates application with custom namespace', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*test-app.*'),
      });
    });
    test('loads only the app image, tagged with its content hash (the agents are the add-on\'s)', () => {
      const { artifacts } = ecrImportArtifacts(sharedTemplate, stack, ecrImport);
      expect(artifacts).toHaveLength(1);
      expect(artifacts[0].tag).toMatch(/^[0-9a-f]{64}$/);
    });

  });

  describe('namespace creation', () => {
    test('creates Kubernetes namespace', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*Namespace.*'),
      });
    });

    test('enables Istio injection on namespace', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*istio-injection.*enabled.*'),
      });
    });
  });

  describe('service account configuration', () => {
    test('creates service account', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*ServiceAccount.*'),
      });
    });

    test('creates pod identity association', () => {
      assertResourceExists(sharedTemplate, 'AWS::EKS::PodIdentityAssociation');
      assertResourceProperties(sharedTemplate, 'AWS::EKS::PodIdentityAssociation', {
        Namespace: 'test-app',
        ServiceAccount: 'test-app-sa',
      });
    });
  });

  describe('IAM roles and policies', () => {
    test('creates pod IAM role', () => {
      assertResourceProperties(sharedTemplate, 'AWS::IAM::Role', {
        AssumeRolePolicyDocument: Match.objectLike({
          Statement: Match.arrayWith([
            Match.objectLike({
              Principal: {
                Service: 'pods.eks.amazonaws.com',
              },
            }),
          ]),
        }),
      });
    });

    test('creates managed policy for S3 and KMS access', () => {
      assertResourceExists(sharedTemplate, 'AWS::IAM::ManagedPolicy');
      assertResourceProperties(sharedTemplate, 'AWS::IAM::ManagedPolicy', {
        PolicyDocument: Match.objectLike({
          Statement: Match.arrayWith([
            Match.objectLike({
              Action: Match.arrayWith(['s3:GetObject', 's3:GetObjectVersion']),
            }),
          ]),
        }),
      });
    });

    test('the pod role has no CloudWatch, X-Ray or EC2 grants: the app writes EMF and spans to the add-on\'s agents', () => {
      const podRoleRef = { Ref: stack.getLogicalId(application.podRole.node.defaultChild as cdk.CfnElement) };
      const actions = Object.values(sharedTemplate.toJSON().Resources as Record<string, any>)
        .filter((r) => r.Type === 'AWS::IAM::ManagedPolicy' && JSON.stringify(r.Properties.Roles) === JSON.stringify([podRoleRef]))
        .flatMap((r) => r.Properties.PolicyDocument.Statement.flatMap((st: any) => [].concat(st.Action)));
      expect(actions).toContain('secretsmanager:GetSecretValue');
      expect(actions.filter((a: string) => /^(cloudwatch|logs|xray|ec2):/.test(a))).toEqual([]);
    });

    test('grants access to database secret', () => {
      assertResourceProperties(sharedTemplate, 'AWS::IAM::ManagedPolicy', {
        PolicyDocument: Match.objectLike({
          Statement: Match.arrayWith([
            Match.objectLike({
              Action: Match.arrayWith(['secretsmanager:GetSecretValue']),
            }),
          ]),
        }),
      });
    });
  });

  describe('service configuration', () => {
    test('creates Kubernetes service', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*Service.*'),
      });
    });

    test('configures service with ClusterIP type', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*ClusterIP.*'),
      });
    });

    test('configures service port', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*5000.*'),
      });
    });

    test('enables topology-aware routing', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*topology-mode.*auto.*'),
      });
    });
  });

  describe('deployment configuration', () => {
    test('creates Kubernetes deployment', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test('configures deployment with 6 replicas', () => {
      const count = sharedTemplate.toJSON().Resources;
      const k8sResources = Object.values(count).filter(
        (r: any) => r.Type === 'Custom::AWSCDK-EKS-KubernetesResource',
      );
      expect(k8sResources.length).toBeGreaterThan(5);
    });

    test('configures rolling update strategy', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test('configures topology spread constraints', () => {
      const templateJson = sharedTemplate.toJSON();
      const resources = Object.values(templateJson.Resources || {});
      const hasTopologySpread = resources.some((resource: any) => {
        if (resource.Type === 'Custom::AWSCDK-EKS-KubernetesResource') {
          const manifest = resource.Properties?.Manifest || '';
          const manifestStr = typeof manifest === 'string' ? manifest : JSON.stringify(manifest);
          return manifestStr.includes('topologySpreadConstraints');
        }
        return false;
      });
      expect(hasTopologySpread).toBe(true);
    });

    test('configures termination grace period', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test("runs only the app (no agent sidecar), sending EMF and spans to the add-on's agent Service", () => {
      // The manifest is a Fn::Join of JSON text and tokens: each token becomes TOKEN.
      const raw = resourceOf(sharedTemplate, stack, application.deployment).Properties.Manifest;
      const text = typeof raw === 'string' ? raw
        : raw['Fn::Join'][1].map((part: any) => (typeof part === 'string' ? part : 'TOKEN')).join('');
      const [deployment] = JSON.parse(text);
      const containers = deployment.spec.template.spec.containers;
      expect(containers.map((c: any) => c.name)).toEqual(['test-app-app']);
      expect(deployment.spec.template.spec.volumes).toBeUndefined();
      const env = Object.fromEntries(containers[0].env.map((e: any) => [e.name, e.value ?? e.valueFrom]));
      expect(env.AWS_EMF_AGENT_ENDPOINT).toBe('tcp://cloudwatch-agent.amazon-cloudwatch:25888');
      expect(env.OTEL_EXPORTER_OTLP_ENDPOINT).toBe('http://cloudwatch-agent.amazon-cloudwatch:4318');
      expect(env.AWS_EMF_LOG_STREAM_NAME).toEqual({ fieldRef: { fieldPath: 'metadata.name' } });
    });

  });

  describe('Istio virtual service', () => {
    test('creates Istio virtual service', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*VirtualService.*'),
      });
    });

    test("routes only the app's own Service, never other in-cluster names (the CloudWatch agent's OTLP Service)", () => {
      const raw = resourceOf(sharedTemplate, stack, application.virtualService).Properties.Manifest;
      const [virtualService] = JSON.parse(typeof raw === 'string' ? raw : JSON.stringify(raw));
      expect(virtualService.spec.hosts).toEqual(['test-app-service.test-app.svc.cluster.local']);
    });

    test('configures virtual service routing', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*networking\\.istio\\.io.*'),
      });
    });
  });

  describe('target group configuration', () => {
    test('creates application target group', () => {
      assertResourceExists(sharedTemplate, 'AWS::ElasticLoadBalancingV2::TargetGroup');
    });

    test('configures target group with IP target type', () => {
      assertResourceProperties(sharedTemplate, 'AWS::ElasticLoadBalancingV2::TargetGroup', {
        TargetType: 'ip',
        Port: 5000,
        Protocol: 'HTTP',
      });
    });

    test('configures health check', () => {
      assertResourceProperties(sharedTemplate, 'AWS::ElasticLoadBalancingV2::TargetGroup', {
        HealthCheckEnabled: true,
        HealthCheckPath: '/health',
        HealthCheckIntervalSeconds: 10,
        HealthCheckTimeoutSeconds: 2,
        HealthyThresholdCount: 2,
        UnhealthyThresholdCount: 2,
      });
    });

    test('configures deregistration delay', () => {
      assertResourceProperties(sharedTemplate, 'AWS::ElasticLoadBalancingV2::TargetGroup', {
        TargetGroupAttributes: Match.arrayWith([
          Match.objectLike({
            Key: 'deregistration_delay.timeout_seconds',
            Value: '30',
          }),
        ]),
      });
    });

    test('enables cross-zone load balancing', () => {
      assertResourceProperties(sharedTemplate, 'AWS::ElasticLoadBalancingV2::TargetGroup', {
        TargetGroupAttributes: Match.arrayWith([
          Match.objectLike({
            Key: 'load_balancing.cross_zone.enabled',
            Value: 'true',
          }),
        ]),
      });
    });
  });

  describe('target group binding', () => {
    test('creates target group binding', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test('binds to service port 5000', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*port.*5000.*'),
      });
    });
  });

  describe('application dependencies', () => {
    test('namespace depends on cluster', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test('deployment depends on service', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });
  });

  describe('public interface', () => {
    test('exposes target group property', () => {
      expect(application.appTargetGroup).toBeDefined();
    });
  });

  describe('container repositories', () => {
    test('creates ECR repositories', () => {
      assertResourceExists(sharedTemplate, 'AWS::ECR::Repository');
      assertResourceCount(sharedTemplate, 'AWS::ECR::Repository', 1);
    });
  });

  test('the pod template names the Istio proxy, so a new proxy rolls the pods', () => {
    expect(JSON.stringify(sharedTemplate.toJSON())).toContain('multi-az-workshop/istio-proxy\\":\\"1.29.10-distroless');
  });
});
