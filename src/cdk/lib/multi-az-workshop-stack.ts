// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import {
  AvailabilityZoneMapper,
  IService,
  InstrumentedServiceMultiAZObservability,
  BasicServiceMultiAZObservability,
} from '@cdklabs/multi-az-observability';
import { CreCfnParameter, CreStack, CreStackProps, CreVersions, WorkshopStudioMagic } from '@cre/constructs';
import * as cdk from 'aws-cdk-lib';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import { KubernetesVersion } from 'aws-cdk-lib/aws-eks';
import * as elbv2 from 'aws-cdk-lib/aws-elasticloadbalancingv2';
import * as logs from 'aws-cdk-lib/aws-logs';
import { AuroraPostgresEngineVersion } from 'aws-cdk-lib/aws-rds';
import * as ssm from 'aws-cdk-lib/aws-ssm';
import { Construct } from 'constructs';
import { assetFiles } from './asset-files';
import { InstanceArchitecture } from './constructs/eks-cluster';
import { EnhancedApplicationLoadBalancer } from './constructs/enhanced-load-balancer';
import { NestedStackWithSource } from './constructs/nested-stack-with-source';
import { TransactionSearch } from './constructs/transaction-search';
import { ApplicationRecoveryControllerStack } from './nested-stacks/application-recovery-controller-stack';
import { CodeDeployApplicationStack } from './nested-stacks/code-deploy-application-stack';
import { DatabaseStack } from './nested-stacks/database-stack';
import { EC2FleetStack } from './nested-stacks/ec2-fleet-stack';
import { EKSStack } from './nested-stacks/eks-stack';
import { FaultInjectionStack } from './nested-stacks/fault-injection-stack';
import { IpV6NetworkStack } from './nested-stacks/ipv6-network-stack';
import { LogQueryStack } from './nested-stacks/log-query-stack';
import { Route53HealthChecksStack } from './nested-stacks/route53-health-checks-stack';
import { Route53ZonalDnsStack } from './nested-stacks/route53-zonal-dns-stack';
import { SelfManagedHttpEndpointApigStack } from './nested-stacks/self-managed-http-endpoint-apig-stack';
import { SelfManagedHttpEndpointS3Stack } from './nested-stacks/self-managed-http-endpoint-s3-stack';
import { EvacuationMethod } from './types';
import { createService } from './utils/service-factory';

/**
 * Properties for the MultiAZWorkshopStack
 */
export interface MultiAZWorkshopStackProps extends CreStackProps {
  // Additional props can be added here if needed
}

/**
 * The Multi-AZ Workshop's stack: the one template Workshop Studio deploys into each team's account
 */
export class MultiAZWorkshopStack extends CreStack {

  // Configuration constants
  private readonly evacuationMethod: EvacuationMethod;
  private readonly domain: string = 'example.com';
  private readonly frontEndLogGroupName: string = '/multi-az-workshop/frontend';
  private readonly arch: InstanceArchitecture = InstanceArchitecture.ARM_64;
  private readonly ec2Arch: ec2.InstanceArchitecture = ec2.InstanceArchitecture.ARM_64;

  // Nested stacks and resources
  /** The VPC, its subnets and endpoints */
  public readonly networkStack: IpV6NetworkStack;
  /** The Aurora PostgreSQL cluster */
  public readonly databaseStack: DatabaseStack;
  /** The EC2 fleet (Auto Scaling group, launch template, target group) */
  public readonly ec2Stack: EC2FleetStack;
  /** The EKS cluster and the app on it */
  public readonly eksStack: EKSStack;
  /** The fleet's CodeDeploy application and deployment groups */
  public readonly codeDeployStack: CodeDeployApplicationStack;
  /** The FIS experiment templates and the addLatency document */
  public readonly faultInjectionStack: FaultInjectionStack;
  /** The zonal DNS records (every evacuation method but zonal shift) */
  public readonly zonalDnsStack?: Route53ZonalDnsStack;
  /** What the evacuation method flips (ARC, API Gateway or S3; none for zonal shift) */
  public readonly evacuationStack?: ApplicationRecoveryControllerStack | SelfManagedHttpEndpointApigStack | SelfManagedHttpEndpointS3Stack;
  /** The Route 53 health checks that read the evacuation stack (none for zonal shift) */
  public readonly healthChecksStack?: Route53HealthChecksStack;
  private loadBalancer: EnhancedApplicationLoadBalancer;

  /**
   * The load balancer's security group: port 80 from the VPC (the canaries), IPv4 and, when the
   * VPC has IPv6, IPv6
   */
  public readonly loadBalancerSecurityGroup: ec2.SecurityGroup;

  constructor(scope: Construct, id: string, props: MultiAZWorkshopStackProps) {
    super(scope, id, props);

    // Read evacuation method from context, default to ZonalShift
    this.evacuationMethod = this.node.tryGetContext('evacuationMethod') || EvacuationMethod.ZonalShift;

    // AssetsBucketName and AssetsBucketPrefix are CreStack's (this.assetsBucketName, this.assetsBucketPrefix).
    // The participant role's name comes from Workshop Studio (our test deploy: WS_PARTICIPANT_ROLE_NAME).
    const participantRoleName = new CreCfnParameter(this, 'ParticipantRoleName', {
      fromMagic: WorkshopStudioMagic.PARTICIPANT_ROLE_NAME,
    });

    // Constants
    const availabilityZoneNames: string[] = [
      `${cdk.Aws.REGION}a`,
      `${cdk.Aws.REGION}b`,
      `${cdk.Aws.REGION}c`,
    ];

    const fleetSize: number = availabilityZoneNames.length * 2;

    // SSM Parameters for asset locations
    new ssm.StringParameter(this, 'bucket-ssm-parameter', {
      parameterName: 'BucketPath',
      stringValue: cdk.Fn.sub('s3://${AssetsBucketName}/${AssetsBucketPrefix}'),
    });

    new ssm.StringParameter(this, 'region-parameter', {
      parameterName: 'Region',
      stringValue: cdk.Aws.REGION,
    });

    new ssm.StringParameter(this, 'failing-deployment-asset', {
      parameterName: 'DeploymentAsset',
      stringValue: cdk.Fn.sub('s3://${AssetsBucketName}/${AssetsBucketPrefix}' + assetFiles.failingAppBundle),
    });

    // Create availability zone mapper
    const azMapper = new AvailabilityZoneMapper(this, 'az-mapper', {
      availabilityZoneNames,
    });

    // Create availability zone configuration
    const availabilityZoneMap: Record<string, string> = {};
    const availabilityZoneIds: string[] = availabilityZoneNames.map((x) => {
      const azId = azMapper.availabilityZoneIdFromAvailabilityZoneLetter(x.slice(-1));
      availabilityZoneMap[x] = azId;
      return azId;
    });

    // Create Network Stack
    this.networkStack = new IpV6NetworkStack(this, 'network', {
      availabilityZoneNames,
    });

    // Every externally sourced version, from build/versions.json (the weekly upgrade moves them).
    const versions = CreVersions.of(this);

    // Create Database Stack
    this.databaseStack = new DatabaseStack(this, 'database', {
      vpc: this.networkStack.vpc,
      version: AuroraPostgresEngineVersion.of(versions.version('POSTGRES', 'rds-engine'),
        versions.version('POSTGRES', 'rds-engine').split('.')[0]),
    });

    // Create log group for front-end
    const frontEndLogGroup = new logs.LogGroup(this, 'front-end-log-group', {
      logGroupName: this.frontEndLogGroupName,
      retention: logs.RetentionDays.ONE_WEEK,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });

    // Create security group for ALB
    const albSecurityGroup = this.loadBalancerSecurityGroup = new ec2.SecurityGroup(this, 'alb-security-group', {
      vpc: this.networkStack.vpc,
      allowAllOutbound: true,
      allowAllIpv6Outbound: this.networkStack.vpc.ipV6Enabled ? true : false,
    });

    // Allow inbound port 80 connections from the VPC for Lambda canary tests
    albSecurityGroup.addIngressRule(
      ec2.Peer.ipv4(this.networkStack.vpc.vpcCidrBlock),
      ec2.Port.tcp(80),
    );

    if (this.networkStack.vpc.ipV6Enabled) {
      albSecurityGroup.addIngressRule(
        ec2.Peer.ipv6(cdk.Fn.select(0, this.networkStack.vpc.vpcIpv6CidrBlocks)),
        ec2.Port.tcp(80),
      );
    }

    // Create EC2 Fleet Stack
    this.ec2Stack = new EC2FleetStack(this, 'ec2', {
      vpc: this.networkStack.vpc,
      instanceSize: ec2.InstanceSize.NANO,
      logGroup: frontEndLogGroup,
      fleetSize,
      cpuArch: this.ec2Arch,
      versions,
      iamResourcePath: '/front-end/ec2-fleet/',
      database: this.databaseStack.database,
      loadBalancerSecurityGroup: albSecurityGroup,
      subnets: { subnetType: ec2.SubnetType.PRIVATE_ISOLATED },
      assetsBucketName: this.assetsBucketName.valueAsString,
      assetsBucketPrefix: this.assetsBucketPrefix.valueAsString,
    });

    // Create EKS Stack
    this.eksStack = new EKSStack(this, 'eks', {
      cpuArch: this.arch,
      vpc: this.networkStack.vpc,
      database: this.databaseStack.database,
      loadBalancerSecurityGroup: albSecurityGroup,
      adminRoleName: participantRoleName.valueAsString,
      iamResourcePath: '/front-end/eks-fleet/',
      eksVersion: KubernetesVersion.of(versions.version('EKS', 'eks-kubernetes')),
      istioVersion: versions.version('ISTIO', 'helm-chart'),
      awsLoadBalancerControllerVersion: versions.version('AWS_LOAD_BALANCER_CONTROLLER', 'helm-chart'),
      versions,
    });

    this.eksStack.node.addDependency(frontEndLogGroup);

    // Create target groups array
    const targetGroups: elbv2.IApplicationTargetGroup[] = [
      this.ec2Stack.targetGroup,
      ...(this.eksStack?.eksAppTargetGroup ? [this.eksStack.eksAppTargetGroup] : []),
    ];

    // Create Enhanced Application Load Balancer
    this.loadBalancer = new EnhancedApplicationLoadBalancer(this, 'alb', {
      internetFacing: false,
      vpc: this.networkStack.vpc,
      vpcSubnets: { subnetType: ec2.SubnetType.PRIVATE_ISOLATED },
      http2Enabled: true,
      securityGroup: albSecurityGroup,
    });

    // Enable zonal shift attribute
    this.loadBalancer.setAttribute('zonal_shift.config.enabled', 'true');

    // Create Route53 Zonal DNS Stack (conditional)
    if (this.evacuationMethod !== EvacuationMethod.ZonalShift) {
      this.zonalDnsStack = new Route53ZonalDnsStack(this, 'route-53-', {
        loadBalancer: this.loadBalancer,
        vpc: this.networkStack.vpc,
        domain: this.domain,
        availabilityZoneMap,
      });
    }

    // Create resources/stack for AZ evacuation based on evacuation method
    switch (this.evacuationMethod) {
      case EvacuationMethod.SelfManagedHttpEndpoint_APIG: {
        const apigStack = this.evacuationStack = new SelfManagedHttpEndpointApigStack(this, 'apig-', {
          availabilityZoneIds,
          failOpen: true,
        });

        this.healthChecksStack = new Route53HealthChecksStack(this, 'health-checks-', {
          domainName: cdk.Fn.join('.', [
            apigStack.api.restApiId,
            'execute-api',
            cdk.Fn.sub('${AWS::Region}'),
            cdk.Fn.sub('${AWS::URLSuffix}'),
          ]),
          resourcePath: apigStack.resourcePath,
          evacuationMethod: this.evacuationMethod,
          availabilityZoneIdToRoutingControlArns: Object.fromEntries(
            availabilityZoneIds.map((x) => [x, undefined as any]),
          ),
        });
        break;
      }
      case EvacuationMethod.ARC: {
        const arcStack = this.evacuationStack = new ApplicationRecoveryControllerStack(this, 'ARC', {
          availabilityZoneIds,
        });

        this.healthChecksStack = new Route53HealthChecksStack(this, 'health-checks-', {
          evacuationMethod: this.evacuationMethod,
          domainName: '',
          resourcePath: '',
          availabilityZoneIdToRoutingControlArns: arcStack.routingControlsPerAvailabilityZoneId,
        });
        break;
      }
      case EvacuationMethod.SelfManagedHttpEndpoint_S3: {
        const s3Stack = this.evacuationStack = new SelfManagedHttpEndpointS3Stack(this, 's3-', {
          availabilityZoneIds,
        });

        this.healthChecksStack = new Route53HealthChecksStack(this, 'health-checks-', {
          domainName: s3Stack.bucket.bucketRegionalDomainName,
          resourcePath: s3Stack.resourcePath,
          evacuationMethod: this.evacuationMethod,
          inverted: true,
          availabilityZoneIdToRoutingControlArns: Object.fromEntries(
            availabilityZoneIds.map((x) => [x, undefined as any]),
          ),
        });
        break;
      }
      default:
      case EvacuationMethod.ZonalShift: {
        // No resources to deploy for zonal shift
        break;
      }
    }

    // Create service using service factory
    const wildRydesService: IService = createService({
      loadBalancer: this.loadBalancer,
      vpc: this.networkStack.vpc,
      serverLogGroups: [frontEndLogGroup],
      targetGroups: targetGroups,
    });

    // Create multi-AZ observability nested stack
    const mazNestedStack = new NestedStackWithSource(this, 'multi-az-observability-');
    const multiAvailabilityZoneObservability = new InstrumentedServiceMultiAZObservability(
      mazNestedStack,
      'instrumented-service-',
      {
        service: wildRydesService,
        createDashboards: true,
        interval: cdk.Duration.minutes(60),
        assetsBucketParameterName: 'AssetsBucketName',
        assetsBucketPrefixParameterName: 'AssetsBucketPrefix',
      },
    );

    // Create basic service multi-AZ observability
    new BasicServiceMultiAZObservability(this, 'basic-service-', {
      applicationLoadBalancerProps: {
        albTargetGroupMap: [
          {
            applicationLoadBalancer: this.loadBalancer,
            targetGroups,
          },
        ],
        latencyStatistic: 'p99',
        faultCountPercentThreshold: 1,
        latencyThreshold: cdk.Duration.millis(500),
      },
      createDashboard: true,
      datapointsToAlarm: 2,
      evaluationPeriods: 3,
      serviceName: 'WildRydes',
      period: cdk.Duration.seconds(60),
      interval: cdk.Duration.minutes(60),
    });

    // Add HTTP listener on port 80
    const listener = this.loadBalancer.addListener('http-listener', {
      port: 80,
      protocol: elbv2.ApplicationProtocol.HTTP,
      defaultAction: elbv2.ListenerAction.forward([this.ec2Stack.targetGroup]),
    });

    // Make sure the alarms used for CodeDeploy are created before creating the listener
    listener.node.addDependency(mazNestedStack);

    // Create EKS routing rules for /home and /signin paths
    if (this.eksStack && this.eksStack.eksAppTargetGroup) {
      new elbv2.ApplicationListenerRule(this, 'eks-alb-routes', {
        action: elbv2.ListenerAction.forward([this.eksStack.eksAppTargetGroup]),
        conditions: [elbv2.ListenerCondition.pathPatterns(['/home', '/signin'])],
        priority: 1,
        listener,
      });
    }

    // Create Fault Injection Stack
    this.faultInjectionStack = new FaultInjectionStack(this, 'fault-injection', {
      azCount: availabilityZoneNames.length,
      azNames: this.networkStack.vpc.availabilityZones,
      database: this.databaseStack.database,
      logGroupName: '/fis/experiments',
      logGroupRetention: logs.RetentionDays.ONE_WEEK,
      autoScalingGroup: this.ec2Stack.autoScalingGroup,
      delayMilliseconds: cdk.Duration.millis(150),
      packetLossPercent: 30,
    });

    // The app's traces reach X-Ray through its OTLP endpoint, which needs Transaction Search.
    new TransactionSearch(this, 'transaction-search');

    // Create Log Query Stack
    new LogQueryStack(this, 'log-query-', {
      canaryLogGroup: multiAvailabilityZoneObservability.canaryLogGroup,
      serverSideLogGroup: frontEndLogGroup,
      service: wildRydesService,
      availabilityZoneIds,
    });

    // Create CodeDeploy Application Stack
    this.codeDeployStack = new CodeDeployApplicationStack(this, 'codedeploy', {
      ec2Fleet: this.ec2Stack,
      applicationKey: this.assetsBucketPrefix.valueAsString + assetFiles.appBundle,
      availabilityZoneCount: availabilityZoneIds.length,
      totalEC2InstancesInFleet: fleetSize,
      applicationName: 'multi-az-workshop',
      minimumHealthyHostsPerZone: 1,
      alarms: [
        multiAvailabilityZoneObservability.perOperationAlarmsAndRules.Ride?.canaryRegionalAlarmsAndRules
          ?.availabilityOrLatencyAlarm,
        multiAvailabilityZoneObservability.perOperationAlarmsAndRules.Pay?.canaryRegionalAlarmsAndRules
          ?.availabilityOrLatencyAlarm,
        multiAvailabilityZoneObservability.perOperationAlarmsAndRules.Signin?.canaryRegionalAlarmsAndRules
          ?.availabilityOrLatencyAlarm,
        multiAvailabilityZoneObservability.perOperationAlarmsAndRules.Home?.canaryRegionalAlarmsAndRules
          ?.availabilityOrLatencyAlarm,
      ].filter((alarm): alarm is cdk.aws_cloudwatch.IAlarm => alarm !== undefined),
    });

    this.codeDeployStack.node.addDependency(listener);
  }
}
