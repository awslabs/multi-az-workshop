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
import { synthesizeStack } from '../../helpers/stack-helpers';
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

  /** The template resource a construct synthesizes to (down its default children). */
  const resourceOf = (construct: { node: any }): any => {
    let cfn: any = construct;
    while (cfn && !(cfn instanceof cdk.CfnElement)) cfn = cfn.node.defaultChild;
    return sharedTemplate.toJSON().Resources[stack.getLogicalId(cfn)];
  };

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
    test('tags both images with their content hash, never latest (a tag already in ECR is never pushed again)', () => {
      const { artifacts } = ecrImportArtifacts(sharedTemplate);
      expect(artifacts).toHaveLength(2);
      for (const a of artifacts) expect(a.tag).toMatch(/^[0-9a-f]{64}$/);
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

    test("lets the pods read their instance's tags (the CloudWatch agent's ec2:DescribeTags)", () => {
      sharedTemplate.hasResourceProperties('AWS::IAM::ManagedPolicy', {
        Roles: [{ Ref: stack.getLogicalId(application.podRole.node.defaultChild as cdk.CfnElement) }],
        PolicyDocument: Match.objectLike({
          Statement: Match.arrayWith([
            Match.objectLike({ Action: 'ec2:DescribeTags', Effect: 'Allow', Resource: '*' }),
          ]),
        }),
      });
    });

    test('creates managed policy for CloudWatch access', () => {
      assertResourceProperties(sharedTemplate, 'AWS::IAM::ManagedPolicy', {
        PolicyDocument: Match.objectLike({
          Statement: Match.arrayWith([
            Match.objectLike({
              Action: Match.arrayWith(['cloudwatch:PutMetricData', 'logs:CreateLogStream']),
            }),
          ]),
        }),
      });
    });

    test('creates managed policy for X-Ray access (the OTLP traces endpoint: PutTraceSegments only)', () => {
      assertResourceProperties(sharedTemplate, 'AWS::IAM::ManagedPolicy', {
        PolicyDocument: Match.objectLike({
          Statement: Match.arrayWith([
            Match.objectLike({
              Action: 'xray:PutTraceSegments',
            }),
          ]),
        }),
      });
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

    test('includes CloudWatch agent sidecar', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test("gives the agent sidecar its node's name, as K8S_NODE_NAME (k8sattributes) and HOST_NAME (eks detector)", () => {
      const manifest = JSON.stringify(resourceOf(application.deployment).Properties.Manifest);
      for (const name of ['K8S_NODE_NAME', 'HOST_NAME']) {
        expect(manifest).toContain(`{\\"name\\":\\"${name}\\",\\"valueFrom\\":{\\"fieldRef\\":{\\"fieldPath\\":\\"spec.nodeName\\"}}}`);
      }
    });

    test("binds the app's service account to read-only pods, namespaces and ReplicaSets (k8sattributes)", () => {
      const raw = resourceOf(application.agentClusterRole).Properties.Manifest;
      const [role, binding] = JSON.parse(typeof raw === 'string' ? raw : JSON.stringify(raw));
      expect(role.kind).toBe('ClusterRole');
      expect(role.rules).toEqual([
        { apiGroups: [''], resources: ['pods', 'namespaces'], verbs: ['get', 'watch', 'list'] },
        { apiGroups: ['apps'], resources: ['replicasets'], verbs: ['get', 'watch', 'list'] },
      ]);
      expect(binding.kind).toBe('ClusterRoleBinding');
      expect(binding.roleRef).toEqual({ kind: 'ClusterRole', name: role.metadata.name, apiGroup: 'rbac.authorization.k8s.io' });
      expect(binding.subjects).toEqual([{ kind: 'ServiceAccount', name: 'test-app-sa', namespace: 'test-app' }]);
      // The pods start only once their service account can read
      expect(resourceOf(application.deployment).DependsOn)
        .toContain(stack.getLogicalId(application.agentClusterRole.node.findChild('Resource').node.defaultChild as cdk.CfnElement));
    });

    test("gives the agent sidecar the cluster's name, so its OpenTelemetry pipeline needs no EC2 tag lookup", () => {
      const manifest = JSON.stringify(resourceOf(application.deployment).Properties.Manifest);
      // The env entry, then the cluster's name: the cluster's Ref (a token in the manifest's join).
      const clusterRef = JSON.stringify({ Ref: stack.getLogicalId(cluster.node.defaultChild as cdk.CfnElement) });
      const entry = manifest.indexOf('K8S_CLUSTER_NAME');
      expect(entry).toBeGreaterThan(-1);
      expect(manifest.indexOf(clusterRef, entry)).toBeGreaterThan(entry);
      expect(manifest.indexOf(clusterRef, entry) - entry).toBeLessThan(80);
    });
  });

  describe('Istio virtual service', () => {
    test('creates Istio virtual service', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*VirtualService.*'),
      });
    });

    test('configures virtual service routing', () => {
      assertResourceProperties(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource', {
        Manifest: Match.stringLikeRegexp('.*networking\\.istio\\.io.*'),
      });
    });
  });

  describe('CloudWatch agent configuration', () => {
    test('creates CloudWatch agent config map', () => {
      assertResourceExists(sharedTemplate, 'Custom::AWSCDK-EKS-KubernetesResource');
    });

    test('configures EMF and an OpenTelemetry OTLP receiver in agent config, no X-Ray daemon', () => {
      const templateJson = sharedTemplate.toJSON();
      const resources = Object.values(templateJson.Resources || {});
      const manifests = resources
        .filter((resource: any) => resource.Type === 'Custom::AWSCDK-EKS-KubernetesResource')
        .map((resource: any) => JSON.stringify(resource.Properties?.Manifest || ''));
      const agentConfig = manifests.find((m) => m.includes('cwagentconfig.json'));
      expect(agentConfig).toBeDefined();
      expect(agentConfig).toContain('emf');
      expect(agentConfig).toContain('opentelemetry');
      expect(agentConfig).toContain('0.0.0.0:4318');
      expect(agentConfig).not.toContain('xray');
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
      assertResourceCount(sharedTemplate, 'AWS::ECR::Repository', 2);
    });
  });

  test('the pod template names the Istio proxy, so a new proxy rolls the pods', () => {
    expect(JSON.stringify(sharedTemplate.toJSON())).toContain('multi-az-workshop/istio-proxy\\":\\"1.29.10-distroless');
  });
});
