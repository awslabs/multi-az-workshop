// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import * as cdk from 'aws-cdk-lib';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as elbv2 from 'aws-cdk-lib/aws-elasticloadbalancingv2';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as rds from 'aws-cdk-lib/aws-rds';
import { AwsLoadBalancerController } from '../constructs/aws-load-balancer-controller';
import { EKSApplication } from '../constructs/eks-application';
import { EKSCluster, InstanceArchitecture } from '../constructs/eks-cluster';
import { Istio } from '../constructs/istio';
import { NestedStackWithSource } from '../constructs/nested-stack-with-source';
import { KubernetesVersion } from 'aws-cdk-lib/aws-eks';
import { CreVersions } from '@cre/constructs';
import { CreEcrImport } from '@cre/constructs';

/**
 * Props for EKS Stack
 */
export interface EKSStackProps extends cdk.NestedStackProps {
  /**
   * VPC where the EKS cluster will be deployed
   */
  readonly vpc: ec2.IVpc;

  /**
   * CPU architecture for nodes
   * @default ARM_64
   */
  readonly cpuArch?: InstanceArchitecture;

  /**
   * Database cluster
   */
  readonly database: rds.DatabaseCluster;

  /**
   * Load balancer security group
   */
  readonly loadBalancerSecurityGroup: ec2.ISecurityGroup;

  /**
   * IAM resource path
   * @default "/front-end/eks-fleet/"
   */
  readonly iamResourcePath?: string;

  /**
   * Admin role name for EKS cluster access
   */
  readonly adminRoleName: string;

   /**
   * The cluster version to deploy
   */
  readonly eksVersion: KubernetesVersion;

  /**
   * Istio version to install
   */
  readonly istioVersion: string;

  /**
   * The version of the AWS Load Balancer Controller
   */
  readonly awsLoadBalancerControllerVersion: string;

  /**
   * The workshop's versions (build/versions.json): the cluster's add-ons and node AMI.
   * @default CreVersions.of(this), build/versions.json
   */
  readonly versions?: CreVersions;
}

/**
 * Nested stack that creates an EKS cluster with Istio and application
 */
export class EKSStack extends NestedStackWithSource {
  /**
   * Target group for the EKS application
   */
  public readonly eksAppTargetGroup: elbv2.IApplicationTargetGroup;

  /** The cluster, its node group and add-ons */
  public readonly cluster: EKSCluster;

  /** Istio (base, istiod, the CNI) */
  public readonly istio: Istio;

  /** The AWS Load Balancer Controller */
  public readonly loadBalancerController: AwsLoadBalancerController;

  /** The app's Deployment, Service, namespace and agent configuration */
  public readonly app: EKSApplication;

  constructor(scope: cdk.Stack, id: string, props: EKSStackProps) {
    super(scope, id, props);

    const cpuArch = props.cpuArch ?? InstanceArchitecture.ARM_64;

    // Loads the cluster's images and Helm charts into this account's ECR (no registry of ours in a team account)
    const ecrImport = new CreEcrImport(this, 'ecr-import');

    // Create EKS cluster
    const adminRole = iam.Role.fromRoleName(this, 'AdminRole', props.adminRoleName);

    const cluster = this.cluster = new EKSCluster(this, 'Cluster', {
      adminRole,
      cpuArch,
      vpc: props.vpc,
      loadBalancerSecurityGroup: props.loadBalancerSecurityGroup,
      clusterName: 'multi-az-workshop-eks-cluster-v2',
      version: props.eksVersion,
      versions: props.versions,
      userRoleKubernetesGroups: [ "istio-admins" ]
    });

    // Fix up nested stacks for kubectl and cluster resource providers
    this.fixUpNestedStacks();

    // Install Istio service mesh
    const istio = this.istio = new Istio(this, 'Istio', {
      cluster: cluster.cluster,
      ecrImport,
      version: props.istioVersion,
      adminsGroupName: "istio-admins",
    });

    // Install AWS Load Balancer Controller
    const lbController = this.loadBalancerController = new AwsLoadBalancerController(this, 'AwsLoadBalancerController', {
      cluster: cluster.cluster,
      ecrImport,
      version: props.awsLoadBalancerControllerVersion,
      workloadCapacity: cluster.workloadCapacity,
    });
    lbController.node.addDependency(istio.waitableNode);

    // Deploy application
    const app = this.app = new EKSApplication(this, 'EKSApp', {
      cluster: cluster.cluster,
      ecrImport,
      databaseCluster: props.database,
      namespace: 'multi-az-workshop',
      istioProxyVersion: `${props.istioVersion}-distroless`,
    });
    app.node.addDependency(istio);
    app.node.addDependency(lbController.waitableNode);
    // The pods' EMF records and spans go to the add-on's agents: they exist before the pods start.
    app.node.addDependency(cluster.observability);

    this.eksAppTargetGroup = app.appTargetGroup;
  }

  /**
   * Fix up nested stacks created by CDK for EKS cluster and kubectl provider
   * Adds AssetsBucketName and AssetsBucketPrefix parameters and sets regional STS endpoints
   */
  private fixUpNestedStacks(): void {
    this.fixUpResourceProvider('@aws-cdk--aws-eks.ClusterResourceProvider');
    this.fixUpResourceProvider('@aws-cdk--aws-eks.KubectlProvider');
    this.fixUpLambdaFunctions('@aws-cdk--aws-eks.KubectlProvider');
  }

  /**
   * Fix up Lambda functions in nested stacks to use regional STS endpoints
   */
  private fixUpLambdaFunctions(name: string): void {
    const resourceProviderNestedStack = this.node.tryFindChild(name);

    if (resourceProviderNestedStack) {
      const nestedStack = resourceProviderNestedStack as cdk.NestedStack;

      if (nestedStack) {
        const lambda = nestedStack.node.tryFindChild('Handler');
        if (lambda) {
          (lambda as any).addEnvironment('AWS_STS_REGIONAL_ENDPOINTS', 'regional');
        }

        const provider = nestedStack.node.tryFindChild('Provider');
        if (provider) {
          const onEvent = provider.node.tryFindChild('framework-onEvent');
          if (onEvent) {
            (onEvent as any).addEnvironment('AWS_STS_REGIONAL_ENDPOINTS', 'regional');
          }
        }
      }
    }
  }

  /**
   * Fix up resource provider nested stacks to include AssetsBucketName and AssetsBucketPrefix parameters
   */
  private fixUpResourceProvider(name: string): void {
    const resourceProviderNestedStack = this.node.tryFindChild(name);

    if (resourceProviderNestedStack) {
      const nestedStack = resourceProviderNestedStack as cdk.NestedStack;

      if (nestedStack) {
        // Add parameters to the nested stack
        new cdk.CfnParameter(nestedStack, 'AssetsBucketName', {
          type: 'String',
        });

        new cdk.CfnParameter(nestedStack, 'AssetsBucketPrefix', {
          type: 'String',
        });
      }
    }
  }
}
