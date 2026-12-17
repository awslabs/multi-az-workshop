// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { CreEcrImport } from '@cre/constructs';
import * as cdk from 'aws-cdk-lib';
import * as eks_legacy from 'aws-cdk-lib/aws-eks';
import * as eks from 'aws-cdk-lib/aws-eks-v2';
import * as elbv2 from 'aws-cdk-lib/aws-elasticloadbalancingv2';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as rds from 'aws-cdk-lib/aws-rds';
import * as s3_assets from 'aws-cdk-lib/aws-s3-assets';
import { Construct } from 'constructs';
import * as path from 'path';
import { ecrImportFiles } from '../asset-files';
import { builtAsset } from '../built-asset';

/** The Amazon CloudWatch Observability add-on's agent Service (the add-on's fixed names) */
const CLOUDWATCH_AGENT_SERVICE = 'cloudwatch-agent.amazon-cloudwatch';

/**
 * Properties for EKS Application construct
 */
export interface EKSApplicationProps {
  /**
   * The EKS cluster to deploy the application to
   */
  readonly cluster: eks.ICluster;

  /**
   * Loads the app's images (S3 assets the build makes) into ECR
   */
  readonly ecrImport: CreEcrImport;

  /**
   * Database cluster for the application
   */
  readonly databaseCluster: rds.IDatabaseCluster;

  /**
   * Namespace for the application
   */
  readonly namespace: string;

  /**
   * The Istio proxy image the sidecars are injected with (e.g. `1.29.10-distroless`). Written into
   * the pod template, so a new proxy rolls the pods: a sidecar is injected only when a pod is
   * created, and otherwise the running pods keep the old proxy (and its CVEs).
   */
  readonly istioProxyVersion: string;
}

/**
 * Construct that deploys an application to EKS with Istio service mesh
 */
export class EKSApplication extends Construct {
  /**
   * Application target group for load balancer integration
   */
  public readonly appTargetGroup: elbv2.IApplicationTargetGroup;

  /**
   * The app's namespace
   */
  public readonly namespace: eks.KubernetesManifest;

  /** The pods' IAM role (EKS Pod Identity): the app's and the CloudWatch agent's AWS access */
  public readonly podRole: iam.Role;

  /**
   * The app's Helm release (src/cdk/charts/multi-az-workshop-app): its Deployment, Service, Istio
   * VirtualService and target group binding. Installed with `helm --wait`, so the stack fails
   * when the pods don't become Ready, instead of reporting success for objects the API server
   * merely accepted (as a KubernetesManifest does)
   */
  public readonly chart: eks.HelmChart;

  constructor(scope: Construct, id: string, props: EKSApplicationProps) {
    super(scope, id);

    const app = `${props.namespace}-app`;
    const svc = `${props.namespace}-service`;
    const sa = `${props.namespace}-sa`;
    const shutdownDelay = cdk.Duration.seconds(30);

    // The app's image, loaded into ECR from the build's tarball (build:assets), tagged with its
    // content hash: a changed image is a new tag, so it is pushed and the pods roll to it (a tag
    // already in ECR is never pushed again).
    const appContainer = props.ecrImport.addImage('app-image', {
      tarball: builtAsset(this, 'app-image-asset', ecrImportFiles.appImage),
      repositoryName: props.namespace,
    });

    // Create IAM role for pods
    const podRole = this.podRole = new iam.Role(this, 'PodRole', {
      description: 'The IAM role used by the front-end EKS fleet',
      assumedBy: new iam.ServicePrincipal('pods.eks.amazonaws.com').withSessionTags(),
    });

    // Policy is attached to role via roles parameter
    new iam.ManagedPolicy(this, 'PodManagedPolicy', {
      description: 'Allows the EKS pod front end to perform standard operational actions',
      statements: [
        new iam.PolicyStatement({
          actions: ['s3:GetObject', 's3:GetObjectVersion'],
          effect: iam.Effect.ALLOW,
          resources: [cdk.Fn.sub('arn:${AWS::Partition}:s3:::*')],
        }),
        new iam.PolicyStatement({
          actions: ['kms:Decrypt'],
          effect: iam.Effect.ALLOW,
          resources: [cdk.Fn.sub('arn:${AWS::Partition}:kms:*:${AWS::AccountId}:key/*')],
        }),
        new iam.PolicyStatement({
          actions: ['secretsmanager:GetSecretValue', 'secretsmanager:DescribeSecret'],
          effect: iam.Effect.ALLOW,
          resources: [(props.databaseCluster as rds.DatabaseCluster).secret!.secretFullArn!],
        }),
      ],
      roles: [podRole],
    });

    // Create namespace
    const appNamespace = this.namespace = new eks.KubernetesManifest(this, 'AppNamespace', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'v1',
          kind: 'Namespace',
          metadata: {
            labels: {
              'name': props.namespace,
              'istio-injection': 'enabled',
            },
            name: props.namespace,
          },
        },
      ],
    });

    (appNamespace.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );

    // Create service account
    const appServiceAccount = new eks.KubernetesManifest(this, 'AppServiceAccount', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'v1',
          kind: 'ServiceAccount',
          metadata: {
            name: sa,
            namespace: props.namespace,
          },
        },
      ],
    });

    (appServiceAccount.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );

    appServiceAccount.node.addDependency(appNamespace);

    // Create pod identity association
    const podIdentity = new eks_legacy.CfnPodIdentityAssociation(this, 'PodIdentityAssociation', {
      clusterName: props.cluster.clusterName,
      namespace: props.namespace,
      serviceAccount: sa,
      roleArn: podRole.roleArn,
    });

    podIdentity.node.addDependency(appServiceAccount);

    // Create target group
    const tgp = new elbv2.ApplicationTargetGroup(this, 'AppTargetGroup', {
      healthCheck: {
        enabled: true,
        port: 'traffic-port',
        interval: cdk.Duration.seconds(10),
        protocol: elbv2.Protocol.HTTP,
        timeout: cdk.Duration.seconds(2),
        healthyThresholdCount: 2,
        unhealthyThresholdCount: 2,
        path: '/health',
      },
      port: 5000,
      protocol: elbv2.ApplicationProtocol.HTTP,
      targetType: elbv2.TargetType.IP,
      loadBalancingAlgorithmType: elbv2.TargetGroupLoadBalancingAlgorithmType.ROUND_ROBIN,
      deregistrationDelay: shutdownDelay,
      vpc: props.cluster.vpc,
      protocolVersion: elbv2.ApplicationProtocolVersion.HTTP1,
    });

    tgp.setAttribute('load_balancing.cross_zone.enabled', 'true');
    this.appTargetGroup = tgp;

    // The app's Kubernetes objects, as a Helm release installed with --wait: the stack (and so the
    // deploy, and the release after it) fails when the pods don't become Ready within the timeout.
    // In this construct's scope (not cluster.addHelmChart's, the cluster's), so what the app
    // depends on (the CloudWatch agents, Istio, the load balancer controller) the chart does too.
    const chart = this.chart = new eks.HelmChart(this, 'AppChart', {
      cluster: props.cluster,
      chartAsset: new s3_assets.Asset(this, 'AppChartAsset', {
        path: path.join(__dirname, '..', '..', 'charts', 'multi-az-workshop-app'),
      }),
      release: app,
      namespace: props.namespace,
      createNamespace: false,
      wait: true,
      timeout: cdk.Duration.minutes(10),
      values: {
        app,
        service: svc,
        serviceAccount: sa,
        image: appContainer.uri,
        replicas: 6,
        port: 5000,
        shutdownSeconds: shutdownDelay.toSeconds(),
        dbSecret: (props.databaseCluster as rds.DatabaseCluster).secret!.secretName,
        cloudWatchAgentService: CLOUDWATCH_AGENT_SERVICE,
        targetGroupArn: tgp.targetGroupArn,
        podAnnotations: {
          'version': cdk.Fn.select(2, cdk.Fn.split('/', cdk.Aws.STACK_ID)), // Using stack ID fragment as nonce
          'multi-az-workshop/istio-proxy': props.istioProxyVersion,
        },
      },
    });
    chart.node.addDependency(appNamespace, appServiceAccount, podIdentity, appContainer.ready);
  }
}
