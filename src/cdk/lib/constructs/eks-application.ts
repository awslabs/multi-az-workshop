// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

import { CreEcrImport } from '@cre/constructs';
import * as cdk from 'aws-cdk-lib';
import * as eks_legacy from 'aws-cdk-lib/aws-eks';
import * as eks from 'aws-cdk-lib/aws-eks-v2';
import * as elbv2 from 'aws-cdk-lib/aws-elasticloadbalancingv2';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as rds from 'aws-cdk-lib/aws-rds';
import { Construct } from 'constructs';
import { ecrImportFiles } from '../asset-files';
import { builtAsset } from '../built-asset';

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
   * The ConfigMap with the CloudWatch agent's configuration (the app pod's sidecar mounts it)
   */
  public readonly agentConfigMap: eks.KubernetesManifest;

  /**
   * The app's namespace
   */
  public readonly namespace: eks.KubernetesManifest;

  /** The pods' IAM role (EKS Pod Identity): the app's and the CloudWatch agent's AWS access */
  public readonly podRole: iam.Role;

  /** The app's Deployment: the app and its CloudWatch agent sidecar */
  public readonly deployment: eks.KubernetesManifest;

  /**
   * The read access the agent sidecar's Kubernetes metadata lookup needs (a ClusterRole and its
   * binding to the app's service account)
   */
  public readonly agentClusterRole: eks.KubernetesManifest;

  constructor(scope: Construct, id: string, props: EKSApplicationProps) {
    super(scope, id);

    const app = `${props.namespace}-app`;
    const svc = `${props.namespace}-service`;
    const sa = `${props.namespace}-sa`;
    const shutdownDelay = cdk.Duration.seconds(30);

    // The app's and the CloudWatch agent's images, loaded into ECR from the build's tarballs
    // (build:assets), each tagged with its content hash: a changed image is a new tag, so it is
    // pushed and the pods roll to it (a tag already in ECR is never pushed again).
    const appContainer = props.ecrImport.addImage('app-image', {
      tarball: builtAsset(this, 'app-image-asset', ecrImportFiles.appImage),
      repositoryName: props.namespace,
    });
    const cwAgentContainer = props.ecrImport.addImage('cloudwatch-agent-image', {
      tarball: builtAsset(this, 'cloudwatch-agent-image-asset', ecrImportFiles.cloudwatchAgentImage),
      repositoryName: 'cloudwatch-agent/cloudwatch-agent',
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

    // Policy is attached to role via roles parameter
    new iam.ManagedPolicy(this, 'PodCloudWatchManagedPolicy', {
      description: 'Allows the EKS pod front ends to write CWL and put metrics',
      statements: [
        new iam.PolicyStatement({
          actions: [
            'cloudwatch:PutMetricData',
            'logs:CreateLogStream',
            'logs:PutLogEvents',
            'logs:DescribeLogGroups',
            'logs:DescribeLogStreams',
          ],
          effect: iam.Effect.ALLOW,
          resources: ['*'],
        }),
        // The agent reads its instance's tags (CloudWatchAgentServerPolicy grants the same; the
        // action takes no resource ARN). Its OpenTelemetry pipeline in Kubernetes looks the cluster
        // name up there when K8S_CLUSTER_NAME is unset; refused, the agent's config translator
        // failed after a minute of retries and the sidecar crash-looped (Dec 2026).
        new iam.PolicyStatement({
          actions: ['ec2:DescribeTags'],
          effect: iam.Effect.ALLOW,
          resources: ['*'],
        }),
      ],
      roles: [podRole],
    });

    // Policy is attached to role via roles parameter
    new iam.ManagedPolicy(this, 'xrayManagedPolicy', {
      statements: [
        new iam.PolicyStatement({
          // X-Ray's OTLP traces endpoint authorizes as PutTraceSegments.
          actions: ['xray:PutTraceSegments'],
          effect: iam.Effect.ALLOW,
          resources: ['*'],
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

    // In a pod that can reach the Kubernetes API, the agent's `opentelemetry` section runs in
    // Kubernetes mode: its pipelines add the k8sattributes processor, which tags each span with its
    // pod, namespace and workload. That processor watches pods and namespaces across the cluster,
    // and ReplicaSets for the deployment name (the agent's watch_replicaset defaults to true): the
    // processor's documented RBAC for cluster-scoped use, read-only (opentelemetry-collector-contrib
    // processor/k8sattributesprocessor README, "Role-based access control"; the agent's
    // translator/translate/otel/processor/k8sattributesprocessor). The classic `traces` section the
    // agent ran before had no such processor.
    const agentClusterRole = this.agentClusterRole = new eks.KubernetesManifest(this, 'AgentClusterRole', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'rbac.authorization.k8s.io/v1',
          kind: 'ClusterRole',
          metadata: { name: `${props.namespace}-cloudwatch-agent` },
          rules: [
            { apiGroups: [''], resources: ['pods', 'namespaces'], verbs: ['get', 'watch', 'list'] },
            { apiGroups: ['apps'], resources: ['replicasets'], verbs: ['get', 'watch', 'list'] },
          ],
        },
        {
          apiVersion: 'rbac.authorization.k8s.io/v1',
          kind: 'ClusterRoleBinding',
          metadata: { name: `${props.namespace}-cloudwatch-agent` },
          subjects: [{ kind: 'ServiceAccount', name: sa, namespace: props.namespace }],
          roleRef: { kind: 'ClusterRole', name: `${props.namespace}-cloudwatch-agent`, apiGroup: 'rbac.authorization.k8s.io' },
        },
      ],
    });
    agentClusterRole.node.addDependency(appServiceAccount);

    // Create service
    const appService = new eks.KubernetesManifest(this, 'AppService', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'v1',
          kind: 'Service',
          metadata: {
            labels: {
              app: app,
            },
            name: svc,
            namespace: props.namespace,
            annotations: {
              'service.kubernetes.io/topology-mode': 'auto',
            },
          },
          spec: {
            type: 'ClusterIP',
            ports: [
              {
                port: 5000,
                targetPort: 5000,
                protocol: 'TCP',
                name: 'http',
              },
            ],
            selector: {
              app: app,
            },
          },
        },
      ],
    });

    appService.node.addDependency(appNamespace);
    (appService.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );

    // Create Istio virtual service
    const istioVirtualService = new eks.KubernetesManifest(this, 'IstioVirtualService', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'networking.istio.io/v1alpha3',
          kind: 'VirtualService',
          metadata: {
            name: `${props.namespace}-virtual-service`,
            namespace: props.namespace,
          },
          spec: {
            hosts: ['*.local'],
            http: [
              {
                match: [
                  {
                    uri: {
                      prefix: '/',
                    },
                  },
                ],
                route: [
                  {
                    destination: {
                      host: svc,
                      port: {
                        number: 5000,
                      },
                    },
                  },
                ],
              },
            ],
          },
        },
      ],
    });

    istioVirtualService.node.addDependency(appService);
    (istioVirtualService.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );

    // Create CloudWatch agent config map
    const agentConfigMap = this.agentConfigMap = props.cluster.addManifest('CloudWatchAgentConfigMap', {
      apiVersion: 'v1',
      kind: 'ConfigMap',
      metadata: {
        name: 'cwagentemfconfig',
        namespace: props.namespace,
      },
      data: {
        'cwagentconfig.json': JSON.stringify({
          agent: { omit_hostname: true, region: cdk.Aws.REGION },
          // EMF records (TCP 25888) to CloudWatch Logs.
          logs: { metrics_collected: { emf: {} } },
          // The app's spans over OTLP, through the agent's OpenTelemetry section to X-Ray's OTLP
          // endpoint (Transaction Search).
          opentelemetry: { collect: { otlp: { http_endpoint: '0.0.0.0:4318', grpc_endpoint: '0.0.0.0:4317' } } },
        }),
      },
    });
    agentConfigMap.node.addDependency(appNamespace);
    (agentConfigMap.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );

    // Create deployment
    const appDeployment = this.deployment = new eks.KubernetesManifest(this, 'AppDeployment', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'apps/v1',
          kind: 'Deployment',
          metadata: {
            name: app,
            namespace: props.namespace,
            labels: {
              app: app,
            },
          },
          spec: {
            replicas: 6,
            selector: {
              matchLabels: {
                app: app,
              },
            },
            strategy: {
              type: 'RollingUpdate',
              rollingUpdate: {
                maxUnavailable: 0,
                maxSurge: 2,
              },
            },
            template: {
              metadata: {
                labels: {
                  app: app,
                },
                annotations: {
                  'version': cdk.Fn.select(2, cdk.Fn.split('/', cdk.Aws.STACK_ID)), // Using stack ID fragment as nonce
                  'multi-az-workshop/istio-proxy': props.istioProxyVersion,
                },
              },
              spec: {
                topologySpreadConstraints: [
                  {
                    labelSelector: {
                      matchLabels: {
                        app: app,
                      },
                    },
                    maxSkew: 1,
                    topologyKey: 'topology.kubernetes.io/zone',
                    whenUnsatisfiable: 'ScheduleAnyway',
                  },
                  {
                    labelSelector: {
                      matchLabels: {
                        app: app,
                      },
                    },
                    maxSkew: 1,
                    topologyKey: 'kubernetes.io/hostname',
                    whenUnsatisfiable: 'ScheduleAnyway',
                  },
                ],
                terminationGracePeriodSeconds: shutdownDelay.toSeconds(),
                serviceAccountName: sa,
                volumes: [
                  {
                    name: 'cwagentconfig',
                    configMap: {
                      name: 'cwagentemfconfig',
                    },
                  },
                ],
                containers: [
                  {
                    image: appContainer.uri,
                    imagePullPolicy: 'Always',
                    name: app,
                    ports: [
                      {
                        containerPort: 5000,
                      },
                    ],
                    env: [
                      {
                        name: 'DB_SECRET',
                        value: (props.databaseCluster as rds.DatabaseCluster).secret!.secretName,
                      },
                    ],
                  },
                  {
                    image: cwAgentContainer.uri,
                    imagePullPolicy: 'IfNotPresent',
                    name: 'cloudwatch-agent',
                    env: [
                      {
                        name: 'RUN_WITH_IRSA',
                        value: 'True',
                      },
                      {
                        // The cluster the spans' k8s.cluster.name names: the agent's OpenTelemetry
                        // pipeline needs it in Kubernetes, and takes it from here before the
                        // instance's EC2 tags.
                        name: 'K8S_CLUSTER_NAME',
                        value: props.cluster.clusterName,
                      },
                      {
                        // The node the k8sattributes processor watches pods on: its filter is
                        // `node_from_env_var: K8S_NODE_NAME`, and the agent's config translator
                        // refuses the config when the variable is unset.
                        name: 'K8S_NODE_NAME',
                        valueFrom: { fieldRef: { fieldPath: 'spec.nodeName' } },
                      },
                      {
                        // The node the eks resource detector reads (`node_from_env_var: HOST_NAME`
                        // in the agent's resourcedetection config), as the CloudWatch Observability
                        // add-on sets it.
                        name: 'HOST_NAME',
                        valueFrom: { fieldRef: { fieldPath: 'spec.nodeName' } },
                      },
                    ],
                    resources: {
                      limits: {
                        cpu: '200m',
                        memory: '100Mi',
                      },
                      requests: {
                        cpu: '200m',
                        memory: '100Mi',
                      },
                    },
                    volumeMounts: [
                      {
                        name: 'cwagentconfig',
                        mountPath: '/etc/cwagentconfig',
                      },
                    ],
                    ports: [
                      {
                        containerPort: 25888, // cloudwatch agent
                        protocol: 'TCP',
                      },
                      {
                        containerPort: 4317, // otlp grpc
                        protocol: 'TCP',
                      },
                      {
                        containerPort: 4318, // otlp http
                        protocol: 'TCP',
                      },
                    ],
                  },
                ],
              },
            },
          },
        },
      ],
    });

    appDeployment.node.addDependency(appService);
    appDeployment.node.addDependency(istioVirtualService);
    appDeployment.node.addDependency(podIdentity);
    appDeployment.node.addDependency(agentConfigMap);
    appDeployment.node.addDependency(agentClusterRole);
    appDeployment.node.addDependency(appContainer.ready);
    appDeployment.node.addDependency(cwAgentContainer.ready);
    (appDeployment.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );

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

    // Create target group binding
    const targetGroupBinding = new eks.KubernetesManifest(this, 'TargetGroupBinding', {
      cluster: props.cluster,
      manifest: [
        {
          apiVersion: 'elbv2.k8s.aws/v1beta1',
          kind: 'TargetGroupBinding',
          metadata: {
            name: `${props.namespace}-target-group-binding`,
            namespace: props.namespace,
          },
          spec: {
            serviceRef: {
              name: svc,
              port: 5000,
            },
            targetGroupARN: tgp.targetGroupArn,
            targetType: 'ip',
          },
        },
      ],
    });

    targetGroupBinding.node.addDependency(appService);
    (targetGroupBinding.node.findChild('Resource').node.defaultChild as cdk.CfnResource).addPropertyOverride(
      'ServiceTimeout',
      '300',
    );
  }
}
