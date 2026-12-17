// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { KubectlV37Layer as KubectlLayer } from '@aws-cdk/lambda-layer-kubectl-v37';
import * as cdk from 'aws-cdk-lib';
import { Aws } from 'aws-cdk-lib';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as eks from 'aws-cdk-lib/aws-eks-v2';
import * as eks_legacy from 'aws-cdk-lib/aws-eks';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as ssm from 'aws-cdk-lib/aws-ssm';
import { Construct, DependencyGroup, IDependable } from 'constructs';
import { CreVersions } from '@cre/constructs';

/**
 * Instance architecture for EKS nodes
 */
export enum InstanceArchitecture {
  ARM_64 = 'ARM_64',
  X86_64 = 'X86_64',
}

/**
 * Properties for EKS Cluster construct
 */
export interface EKSClusterProps {
  /**
   * VPC to deploy the cluster in
   */
  readonly vpc: ec2.IVpc;

  /**
   * CPU architecture for the worker nodes
   */
  readonly cpuArch: InstanceArchitecture;

  /**
   * IAM role for cluster administration
   */
  readonly adminRole: iam.IRole;

  /**
   * Security group for the load balancer
   */
  readonly loadBalancerSecurityGroup: ec2.ISecurityGroup;

  /**
   * Name of the EKS cluster
   */
  readonly clusterName: string;

  /**
   * Kubernetes version
   */
  readonly version: eks.KubernetesVersion;

  /**
   * The workshop's versions (build/versions.json): the add-ons (VPC_CNI, KUBE_PROXY, COREDNS,
   * POD_IDENTITY_AGENT) and the node group's AMI release (EKS_NODE_AMI).
   * @default CreVersions.of(this), build/versions.json
   */
  readonly versions?: CreVersions;

  /**
   * Groups to add to the access entry of the user role
   */
  readonly userRoleKubernetesGroups?: string[];
}

/**
 * Construct that creates an EKS cluster with managed node group
 */
export class EKSCluster extends Construct {
  /**
   * The EKS cluster
   */
  public readonly cluster: eks.ICluster;

  /**
   * What a pod needs in order to run on this cluster and call AWS: the
   * managed node group and the add-ons (networking, DNS, the EKS Pod Identity
   * agent). Anything whose
   * delete needs a running controller (e.g. the AWS Load Balancer Controller
   * removing a TargetGroupBinding's finalizer) must depend on this, so that
   * CloudFormation deletes it before the nodes and the agent.
   */
  public readonly workloadCapacity: IDependable;

  /**
   * The worker nodes' ingress from each other (pod to pod across nodes)
   */
  public readonly workerPeerIngress: ec2.CfnSecurityGroupIngress;

  /**
   * The worker nodes' ingress from the cluster security group: the control plane's (and the
   * kubectl Lambda's) calls to the nodes, the AWS Load Balancer Controller's webhook among them
   */
  public readonly controlPlaneIngress: ec2.CfnSecurityGroupIngress;

  /**
   * The managed node group
   */
  public readonly nodegroup: eks.Nodegroup;

  /**
   * The EKS Pod Identity agent add-on (the controllers' and the app's AWS credentials)
   */
  public readonly podIdentityAgent: eks.Addon;

  /**
   * The Amazon CloudWatch Observability add-on: the CloudWatch agent on every node, which takes
   * the pods' EMF records and their OTLP spans at the `cloudwatch-agent` Service in the
   * `amazon-cloudwatch` namespace (routed to the agent on the sender's node)
   */
  public readonly observability: eks.Addon;

  /** The IAM role the add-on's agents run as (EKS Pod Identity) */
  public readonly observabilityRole: iam.Role;

  constructor(scope: Construct, id: string, props: EKSClusterProps) {
    super(scope, id);
    const versions = props.versions ?? CreVersions.of(this);

    // Worker node security group
    const workerSecurityGroup: ec2.ISecurityGroup = new ec2.SecurityGroup(this, "WorkerNodeSecurityGroup", {
        description: "Allows inbound access from the load balancer",
        vpc: props.vpc
    });

    workerSecurityGroup.addIngressRule(
      ec2.Peer.securityGroupId(props.loadBalancerSecurityGroup.securityGroupId),
      ec2.Port.tcp(5000)
    );

    const workerPeerIngress = this.workerPeerIngress = new ec2.CfnSecurityGroupIngress(
      this,
      "WorkerPeerSecurityGroupIngress",
      {
        groupId: workerSecurityGroup.securityGroupId,
        ipProtocol: ec2.Protocol.ALL,
        sourceSecurityGroupId: workerSecurityGroup.securityGroupId
      }
    );

    // "Additional" security group for cluster
    const controlPlaneSecondarySecurityGroup: ec2.ISecurityGroup = new ec2.SecurityGroup(this, "SecondaryControlPlaneSecurityGroup", {
      description: "Security group assigned to EKS control plane ENIs. Trusts worker node security group for control plane communication.",
      vpc: props.vpc
    });

    controlPlaneSecondarySecurityGroup.addIngressRule(
      ec2.Peer.securityGroupId(workerSecurityGroup.securityGroupId),
      ec2.Port.HTTPS
    );

    // Create IAM role for EKS worker nodes
    const eksWorkerRole = new iam.Role(this, 'EKSWorkerRole', {
      assumedBy: new iam.ServicePrincipal('ec2.amazonaws.com'),
    });

    const userKubectlRole: iam.IRole = new iam.Role(this, "UserKubectlRole", {
      assumedBy: new iam.PrincipalWithConditions(
        new iam.AccountPrincipal(cdk.Aws.ACCOUNT_ID),
        {
          ArnLike: {
            "aws:PrincipalArn": cdk.Arn.format(
              {
                service: "iam",
                resource: "role",
                resourceName: "multi-az-workshop-eksNest-ClusterEKSWorkerRole*",
                partition: cdk.Aws.PARTITION,
                account: cdk.Aws.ACCOUNT_ID,
                region: ""
              }
            )
          }
        }
      )    
    });

    new ssm.StringParameter(this, 'KubectlRoleParameter', {
      parameterName: 'RoleArn',
      stringValue: userKubectlRole.roleArn
    });

    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('AmazonEKSVPCResourceController'));
    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('AmazonEKSWorkerNodePolicy'));
    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('AmazonSSMManagedEC2InstanceDefaultPolicy'));
    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('AmazonEC2ContainerRegistryReadOnly'));
    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('AmazonEKS_CNI_Policy'));
    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('CloudWatchAgentServerPolicy'));
    eksWorkerRole.addManagedPolicy(iam.ManagedPolicy.fromAwsManagedPolicyName('AWSSecretsManagerClientReadOnlyAccess'));

    // Allow support for IPv6 if needed
    // Allow the worker nodes to pull down the istio destination rules file from S3
    // Get parameters used in the workshop, i.e. cluster name and s3 bucket
    // Allow user to assume the kubectl role
    eksWorkerRole.addManagedPolicy(
      new iam.ManagedPolicy(this, 'EKSWorkerManagedPolicy', {
        statements: [
          new iam.PolicyStatement({
            effect: iam.Effect.ALLOW,
            actions: ['ec2:AssignIpv6Addresses'],
            resources: ['*'],
          }),
          new iam.PolicyStatement({
            effect: iam.Effect.ALLOW,
            actions: ['s3:GetObject', 's3:ListBucket'],
            resources: ['*'],
          }),
          new iam.PolicyStatement({
            effect: iam.Effect.ALLOW,
            actions: ['ssm:GetParameter'],
            resources: ['*'],
          }),
          new iam.PolicyStatement({
            effect: iam.Effect.ALLOW,
            actions: ['sts:AssumeRole'],
            resources: [
              userKubectlRole.roleArn
            ],
          }),
        ],
      }),
    );

    eksWorkerRole.addManagedPolicy(
      new iam.ManagedPolicy(this, "SSMPatchingPolicy", {
        statements: [
          new iam.PolicyStatement({
            actions: [
              'ssm:DescribeAssociation',
              'ssm:GetDeployablePatchSnapshotForInstance',
              'ssm:GetDocument',
              'ssm:ListAssociations',
              'ssm:ListInstanceAssociations',        
              'ssm:PutInventory',
              'ssm:UpdateAssociationStatus',
              'ssm:UpdateInstanceAssociationStatus',
              'ssm:UpdateInstanceInformation',
            ],
            effect: iam.Effect.ALLOW,
            resources: ['*'],
          }),
          new iam.PolicyStatement({
            actions: [
              'ssm:DescribeDocument',
              'ssm:PutComplianceItems',
            ],
            effect: iam.Effect.ALLOW,
            resources: ['*'],
          }),
          new iam.PolicyStatement({
            actions: [
              'ec2messages:AcknowledgeMessage',
              'ec2messages:DeleteMessage',
              'ec2messages:FailMessage',
              'ec2messages:GetEndpoint',
              'ec2messages:GetMessages',
              'ec2messages:SendReply',
            ],
            effect: iam.Effect.ALLOW,
            resources: ['*'],
          }),
        ],
      }),
    );

    // Create log group for cluster logs
    const clusterLogGroup = new logs.LogGroup(this, 'cluster-log-group', {
      logGroupName: `/aws/eks/${props.clusterName}/cluster`,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
      retention: logs.RetentionDays.ONE_WEEK,
    });

    const cluster = new eks.Cluster(this, 'EKSCluster', {
        vpc: props.vpc,
        vpcSubnets: [{ subnetType: ec2.SubnetType.PRIVATE_ISOLATED }],
        endpointAccess: eks.EndpointAccess.PRIVATE,
        version: props.version,
        defaultCapacity: 0,
        defaultCapacityType: eks.DefaultCapacityType.NODEGROUP,
        clusterName: props.clusterName,

        kubectlProviderOptions: {
            kubectlLayer: new KubectlLayer(this, "KubectlLayer"),
            privateSubnets: props.vpc.selectSubnets({ subnetType: ec2.SubnetType.PRIVATE_ISOLATED }).subnets,
        },

        // This defines the first "additional" security group for the cluster
        // It is not added to the launch template by default. It is not the security
        // group that is referenced by cluster.clusterSecurityGroup. It is assigned 
        // to the EKS control plane ENIs. Use this SG to just trust the security
        // group used in the launch template. This prevents adding ingress rules to
        // the cluster kubectl lambda security groups that aren't needed.
        securityGroup: controlPlaneSecondarySecurityGroup,

        clusterLogging: [
          eks.ClusterLoggingTypes.CONTROLLER_MANAGER,
          eks.ClusterLoggingTypes.AUTHENTICATOR,
          eks.ClusterLoggingTypes.API,
          eks.ClusterLoggingTypes.AUDIT,
          eks.ClusterLoggingTypes.SCHEDULER,
        ],
    });

    cluster.node.addDependency(clusterLogGroup);

    // Workers need to allow ingress from the Lambda kubectl function
    // to configure AWS load balancer controller and target groups
    const controlPlaneIngress = this.controlPlaneIngress = new ec2.CfnSecurityGroupIngress(this,
      "LambdaKubectlIngressRule",
      {
        sourceSecurityGroupId: cluster.clusterSecurityGroupId,
        ipProtocol: ec2.Protocol.ALL,
        groupId: workerSecurityGroup.securityGroupId,
      }
    );

    // Create SSM parameter for cluster name
    new ssm.StringParameter(this, 'ClusterParameter', {
      parameterName: 'ClusterName',
      stringValue: cluster.clusterName,
    });

    // Create launch template for node group so that we can specify
    // IMDSv2 settings directly and specify disk encryption
    const lt = new ec2.LaunchTemplate(this, 'NodeGroupLaunchTemplate', {
      httpPutResponseHopLimit: 2,
      httpTokens: ec2.LaunchTemplateHttpTokens.REQUIRED,
      securityGroup: workerSecurityGroup,
      blockDevices: [
        {
          deviceName: '/dev/xvda',
          volume: ec2.BlockDeviceVolume.ebs(20, {
            encrypted: true,
          }),
        },
      ],
    });

    // Create managed node group
    const nodegroup = this.nodegroup = cluster.addNodegroupCapacity('ManagedNodeGroup', {
      amiType:
        props.cpuArch === InstanceArchitecture.ARM_64
          ? eks.NodegroupAmiType.AL2023_ARM_64_STANDARD
          : eks.NodegroupAmiType.AL2023_X86_64_STANDARD,
      capacityType: eks.CapacityType.ON_DEMAND,
      // EKS's AMI release, from build/versions.json: unset, the nodes never move off the AMI they were created with.
      releaseVersion: versions.version('EKS_NODE_AMI', 'eks-node-ami'),
      enableNodeAutoRepair: true,   
      minSize: 3,
      maxSize: 3,
      instanceTypes: [
        ec2.InstanceType.of(
          props.cpuArch === InstanceArchitecture.ARM_64 ? ec2.InstanceClass.T4G : ec2.InstanceClass.T3,
          ec2.InstanceSize.LARGE,
        ),
      ],
      nodeRole: eksWorkerRole,
      launchTemplateSpec: {
        id: lt.launchTemplateId!,
        version: lt.latestVersionNumber,
      },
    });

    // The add-ons, each at its build/versions.json version. EKS installs vpc-cni, kube-proxy and
    // coredns itself as unmanaged DaemonSets, which nothing upgrades: as managed add-ons they move
    // with the file. OVERWRITE lets each take over the objects EKS made. One at a time: replacing
    // the CNI, kube-proxy and CoreDNS together leaves pods without addressing, routing and DNS at
    // once. Never rename these constructs: an add-on's physical id is cluster/addonName.
    const addon = (id: string, name: string, after: IDependable[]) => {
      const a = new eks.Addon(this, id, { cluster, ...versions.addon(name) });
      (a.node.defaultChild as eks_legacy.CfnAddon).resolveConflicts = 'OVERWRITE';
      after.forEach((d) => a.node.addDependency(d));
      return a;
    };
    const vpcCni = addon('VpcCniAddOn', 'VPC_CNI', []);
    const kubeProxy = addon('KubeProxyAddOn', 'KUBE_PROXY', [vpcCni]);
    // CoreDNS's pods need nodes to schedule on.
    const coreDns = addon('CoreDnsAddOn', 'COREDNS', [kubeProxy, nodegroup]);
    const podIdentityAgent = this.podIdentityAgent = addon('PodIdentityAgentAddOn', 'POD_IDENTITY_AGENT', []);

    // The CloudWatch agent, as AWS runs it on EKS: the add-on owns its Kubernetes settings and
    // access (the node name, the cluster name, the RBAC its OpenTelemetry pipeline's Kubernetes
    // enrichment needs), which a hand-run sidecar had to get right itself. Its agents use EKS Pod
    // Identity with the policy the add-on recommends (describe-addon-configuration:
    // CloudWatchAgentServerPolicy for the cloudwatch-agent service account).
    const observabilityRole = this.observabilityRole = new iam.Role(this, 'CloudWatchObservabilityRole', {
      description: 'The CloudWatch agents of the Amazon CloudWatch Observability add-on',
      assumedBy: new iam.ServicePrincipal('pods.eks.amazonaws.com').withSessionTags(),
      managedPolicies: [iam.ManagedPolicy.fromAwsManagedPolicyName('CloudWatchAgentServerPolicy')],
    });
    const observability = this.observability = new eks.Addon(this, 'CloudWatchObservabilityAddOn', {
      cluster,
      ...versions.addon('CLOUDWATCH_OBSERVABILITY'),
      // Only what the workshop uses: EMF (the agent config below) and the OTLP endpoint (on by
      // default from 8.0.0). Everything else the add-on turns on by default is off: Container
      // Insights (Classic), Fluent Bit container logs, Application Signals (it would inject
      // auto-instrumentation into the pods), the ServiceMonitor/PodMonitor scraping, the GPU and
      // Neuron exporters, and span metrics (metrics computed from the spans: the app's metrics
      // are its EMF). See "Features that are on by default" in the add-on's install guide.
      configurationValues: {
        containerInsights: { enabled: false },
        containerLogs: { enabled: false },
        applicationSignals: { enabled: false },
        otelPrometheusMonitor: { enabled: false },
        dcgmExporter: { enabled: false },
        neuronMonitor: { enabled: false },
        otlp: { spanMetrics: { enabled: false } },
        // Replaces the add-on's own JSON config (it builds one from the features above, none of
        // which take EMF): the EMF listener, TCP and UDP 25888, which the agent Service then serves.
        agent: { config: { logs: { metrics_collected: { emf: {} } } } },
      },
    });
    (observability.node.defaultChild as eks_legacy.CfnAddon).podIdentityAssociations = [
      { serviceAccount: 'cloudwatch-agent', roleArn: observabilityRole.roleArn },
    ];
    // Its agents need nodes, and EKS Pod Identity for their credentials.
    observability.node.addDependency(nodegroup, podIdentityAgent);

    // The rules that let the control plane and the kubectl Lambda reach the nodes too: nothing else
    // depends on them, so CloudFormation deleted them first in a teardown, and the API server could
    // no longer call the load balancer controller's webhook (on the nodes) to drop the
    // TargetGroupBinding's finalizer, which held its delete until the custom resource timed out.
    this.workloadCapacity = new DependencyGroup(nodegroup, vpcCni, kubeProxy, coreDns, podIdentityAgent, workerPeerIngress, controlPlaneIngress);

    cluster.grantAccess(
      "ParticipantRoleReadOnlyAccess", 
      props.adminRole.roleArn, 
      [
        eks.AccessPolicy.fromAccessPolicyName('AmazonEKSAdminViewPolicy', {
          accessScopeType: eks.AccessScopeType.CLUSTER
        }),
      ], 
      { 
        accessEntryType: eks.AccessEntryType.STANDARD 
      }
    );

    new eks_legacy.CfnAccessEntry(this, "UserKubetclRoleAccessEntry", {
      clusterName: cluster.clusterName,
      principalArn: userKubectlRole.roleArn,
      accessPolicies: [
        {
          policyArn: `arn:${Aws.PARTITION}:eks::aws:cluster-access-policy/AmazonEKSEditPolicy`,
          accessScope: {
            type: "cluster"
          }
        },
        {
          policyArn: `arn:${Aws.PARTITION}:eks::aws:cluster-access-policy/AmazonEKSAdminViewPolicy`,
          accessScope: {
            type: "cluster"
          }
        },
      ],
      type: eks.AccessEntryType.STANDARD,
      kubernetesGroups: props.userRoleKubernetesGroups
    });

    /*cluster.grantAccess(
      "UserKubetclRoleAccessEntry",
      userKubectlRole.roleArn,
      [
        eks.AccessPolicy.fromAccessPolicyName('AmazonEKSEditPolicy', {
          accessScopeType: eks.AccessScopeType.CLUSTER
        }),
        eks.AccessPolicy.fromAccessPolicyName('AmazonEKSAdminViewPolicy', {
          accessScopeType: eks.AccessScopeType.CLUSTER
        }),
      ],
      {
        accessEntryType: eks.AccessEntryType.STANDARD
      }
    );*/

    this.cluster = cluster;
  }
}