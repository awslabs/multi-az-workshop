// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as fs from 'fs';
import * as path from 'path';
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
import { logicalIdOf, resourceOf, synthesizeStack } from '../../helpers/stack-helpers';
import { createTestApp, createTestStack } from '../../helpers/test-fixtures';

const CHART = path.join(__dirname, '..', '..', '..', 'src', 'cdk', 'charts', 'multi-az-workshop-app');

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

  describe('the app chart (Helm, installed with --wait)', () => {
    // The chart's Values: JSON text joined with tokens (the image, the secret, the target group), each token as TOKEN
    const values = () => {
      const raw = resourceOf(sharedTemplate, stack, application.chart).Properties.Values;
      const text = typeof raw === 'string' ? raw
        : raw['Fn::Join'][1].map((part: any) => (typeof part === 'string' ? part : 'TOKEN')).join('');
      return JSON.parse(text);
    };
    const template = (name: string) => fs.readFileSync(path.join(CHART, 'templates', name), 'utf-8');

    test('waits for the pods to be Ready (up to 10 minutes), so a failed rollout fails the stack', () => {
      const chart = resourceOf(sharedTemplate, stack, application.chart);
      expect(chart.Type).toBe('Custom::AWSCDK-EKS-HelmChart');
      expect(chart.Properties.Wait).toBe(true);
      expect(chart.Properties.Timeout).toBe('600s');
      expect(chart.Properties.Namespace).toBe('test-app');
      expect(chart.Properties.Release).toBe('test-app-app');
      expect(chart.Properties.CreateNamespace).toBeUndefined(); // the namespace is the construct's own (Istio's injection label)
      expect(chart.Properties.ChartAssetURL).toBeDefined();
    });

    test("gives the chart every value it uses, from the construct's own objects", () => {
      expect(values()).toEqual({
        app: 'test-app-app',
        service: 'test-app-service',
        serviceAccount: 'test-app-sa',
        image: expect.stringMatching(/^TOKEN\.dkr\.ecr\.TOKEN\.TOKEN\/TOKEN:[0-9a-f]{64}$/),
        replicas: 6,
        port: 5000,
        shutdownSeconds: 30,
        dbSecret: 'TOKEN',
        cloudWatchAgentService: 'cloudwatch-agent.amazon-cloudwatch',
        targetGroupArn: 'TOKEN',
        podAnnotations: { 'version': 'TOKEN', 'multi-az-workshop/istio-proxy': '1.29.10-distroless' },
      });
      // Each value the templates read is one the construct sets
      const used = new Set(fs.readdirSync(path.join(CHART, 'templates'))
        .flatMap((f) => [...template(f).matchAll(/\.Values\.(\w+)/g)].map((m) => m[1])));
      expect([...used].filter((v) => !(v in values()))).toEqual([]);
    });

    test('is installed after the namespace, the service account, its Pod Identity association and the image', () => {
      const dependsOn: string[] = resourceOf(sharedTemplate, stack, application.chart).DependsOn;
      expect(dependsOn).toContain(logicalIdOf(stack, application.namespace));
      expect(dependsOn.some((id) => /PodIdentityAssociation/.test(id))).toBe(true);
    });

    test('the Deployment is Ready only once /health answers, and runs only the app', () => {
      const deployment = template('deployment.yaml');
      expect(deployment).toMatch(/readinessProbe:\s+httpGet:\s+path: \/health\s+port: \{\{ \.Values\.port \}\}/);
      // One container: the app (the CloudWatch agent is the add-on's, on each node)
      expect(deployment.match(/^\s+image: /gm)).toHaveLength(1);
      expect(deployment).toContain('value: tcp://{{ .Values.cloudWatchAgentService }}:25888');
      expect(deployment).toContain('value: http://{{ .Values.cloudWatchAgentService }}:4318');
      expect(deployment).toMatch(/AWS_EMF_LOG_STREAM_NAME\s+valueFrom:\s+fieldRef:\s+fieldPath: metadata.name/);
    });

    test("the VirtualService routes only the app's own Service (not the CloudWatch agent's OTLP Service)", () => {
      expect(template('virtualservice.yaml')).toMatch(/hosts:\s+- \{\{ \.Values\.service \}\}\.\{\{ \.Release\.Namespace \}\}\.svc\.cluster\.local\s+http:/);
    });

    test('the Service keeps topology-aware routing and the TargetGroupBinding binds it to the target group', () => {
      expect(template('service.yaml')).toContain('service.kubernetes.io/topology-mode: auto');
      expect(template('targetgroupbinding.yaml')).toContain('targetGroupARN: {{ .Values.targetGroupArn | quote }}');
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

});
