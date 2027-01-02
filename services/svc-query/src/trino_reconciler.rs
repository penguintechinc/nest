//! Analytics reconciler for `svc-query` covering `warehouse/trino`,
//! `warehouse/duckdb`, `lakehouse/iceberg`, `clickhouse`, and `search`.
//! Fixes both Go `trino_reconciler.go` defects: PQ-TLS native S3 wiring with
//! Secret-mounted credentials (zero plaintext secrets in ConfigMaps) and
//! `readOnlyRootFilesystem: true` with `emptyDir` at `/tmp` and `/var/trino/data`.

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, ConfigMap, ConfigMapVolumeSource, Container, ContainerPort, EmptyDirVolumeSource,
    EnvVar, EnvVarSource, HTTPGetAction, PodSecurityContext, PodSpec, PodTemplateSpec, Probe,
    ResourceRequirements, SeccompProfile, SecretKeySelector, SecretVolumeSource, SecurityContext,
    Service, ServicePort, ServiceSpec, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, OwnerReference};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{Api, Patch, PatchParams};
use kube::Client;

use crate::config::Config;
use crate::crd::{ConsumptionMode, DataResource, ResourceEndpoints};
use crate::error::{Error, Result};

/// Server-Side Apply field manager name owned exclusively by `svc-query`.
pub const FIELD_MANAGER: &str = "nest-svc-query";

/// Rendered Kubernetes manifests for a `warehouse/trino` `DataResource`.
#[derive(Debug, Clone, PartialEq)]
pub struct TrinoManifestBundle {
    /// Coordinator `ConfigMap` (dedicated) or shared tenant access-control `ConfigMap`.
    pub coordinator_config_map: ConfigMap,
    /// Worker `ConfigMap` (present in `dedicated` mode).
    pub worker_config_map: Option<ConfigMap>,
    /// Coordinator `Deployment` (present in `dedicated` mode).
    pub coordinator_deployment: Option<Deployment>,
    /// Worker `Deployment` (present in `dedicated` mode).
    pub worker_deployment: Option<Deployment>,
    /// Internal `ClusterIP` `Service` (present in `dedicated` mode).
    pub service: Option<Service>,
    /// Advertised connection endpoints for `DataResource.status.endpoints`.
    pub endpoints: ResourceEndpoints,
}

/// Sanitizes a tenant UUID string into a safe lowercase hexadecimal catalog
/// identifier (`t_<tenant_uuid_hex>`), rejecting empty or non-hex inputs.
pub fn tenant_catalog_name(tenant_uuid: &str) -> Result<String> {
    let hex: String = tenant_uuid
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::InvalidSpec(format!(
            "tenant {tenant_uuid:?} must be a valid UUID or hex identifier"
        )));
    }
    Ok(format!("t_{hex}"))
}

/// Builds the hardened `catalog/iceberg.properties` payload for Trino with
/// native S3 enabled, PQ-TLS endpoint, path-style access, and PKCS12 trust store.
/// Never embeds plaintext credentials; credentials are injected via Secret env vars.
pub fn render_iceberg_catalog_properties(iceberg_rest_uri: &str, cfg: &Config) -> Result<String> {
    if !cfg.s3_endpoint.starts_with("https://") {
        return Err(Error::InvalidSpec(
            "s3.endpoint must use https:// for PQ-TLS transport".to_string(),
        ));
    }
    Ok(format!(
        "connector.name=iceberg\n\
         iceberg.catalog.type=rest\n\
         iceberg.rest-catalog.uri={iceberg_rest_uri}\n\
         fs.native-s3.enabled=true\n\
         s3.endpoint={}\n\
         s3.path-style-access=true\n\
         s3.ssl.trust-store-path={}\n\
         s3.aws-access-key=${{ENV:AWS_ACCESS_KEY_ID}}\n\
         s3.aws-secret-key=${{ENV:AWS_SECRET_ACCESS_KEY}}\n",
        cfg.s3_endpoint, cfg.tls_truststore_path
    ))
}

/// Builds Trino `etc/access-control.properties` and tenant-scoped `rules.json`
/// for `mode: shared` clusters so each tenant principal can access only
/// `catalog = t_<tenant_uuid_hex>`.
pub fn render_shared_access_control(tenant_uuid: &str) -> Result<(String, String)> {
    let catalog = tenant_catalog_name(tenant_uuid)?;
    let props = "access-control.name=file\n\
                 security.config-file=/etc/trino/rules.json\n\
                 security.refresh-period=30s\n"
        .to_string();
    let rules = serde_json::json!({
        "catalogs": [
            {
                "user": format!("spiffe://penguintech.io/tenant/{tenant_uuid}|tenant:{tenant_uuid}"),
                "catalog": catalog,
                "allow": "all"
            },
            {
                "catalog": "system",
                "allow": "read-only"
            },
            {
                "catalog": ".*",
                "allow": "none"
            }
        ]
    });
    let rules_json = serde_json::to_string_pretty(&rules)?;
    Ok((props, rules_json))
}

/// Validates that a `DataResource` carries required metadata and returns
/// `(name, namespace, owner_ref)`.
fn extract_meta(dr: &DataResource) -> Result<(String, String, OwnerReference)> {
    let name = dr.metadata.name.clone().ok_or(Error::MissingName)?;
    let namespace = dr
        .metadata
        .namespace
        .clone()
        .ok_or(Error::MissingNamespace)?;
    let uid = dr.metadata.uid.clone().unwrap_or_default();
    let owner_ref = OwnerReference {
        api_version: "nest.penguintech.io/v1".to_string(),
        kind: "DataResource".to_string(),
        name: name.clone(),
        uid,
        controller: Some(true),
        block_owner_deletion: Some(true),
    };
    Ok((name, namespace, owner_ref))
}

fn base_labels(dr: &DataResource, name: &str, component: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("app.kubernetes.io/name".to_string(), "trino".to_string()),
        (
            "app.kubernetes.io/component".to_string(),
            component.to_string(),
        ),
        (
            "app.kubernetes.io/managed-by".to_string(),
            FIELD_MANAGER.to_string(),
        ),
        (
            "nest.penguintech.io/tenant".to_string(),
            dr.spec.tenant.clone(),
        ),
        (
            "nest.penguintech.io/dataresource".to_string(),
            name.to_string(),
        ),
    ])
}

/// Builds a hardened rootless Trino pod `Deployment` with
/// `readOnlyRootFilesystem: true`, `emptyDir` at `/tmp` and `/var/trino/data`,
/// Secret-mounted S3 credentials, and mounted PQ-TLS trust-store volume.
fn build_trino_deployment(
    dr: &DataResource,
    cfg: &Config,
    deploy_name: &str,
    cm_name: &str,
    component: &str,
    replicas: i32,
    owner_ref: OwnerReference,
) -> Result<Deployment> {
    let (res_name, namespace, _) = extract_meta(dr)?;
    let cred_secret = dr
        .spec
        .credential_secret
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{res_name}-s3-credentials"));

    let labels = base_labels(dr, &res_name, component);
    let selector_labels = BTreeMap::from([
        (
            "nest.penguintech.io/dataresource".to_string(),
            res_name.clone(),
        ),
        ("app.kubernetes.io/name".to_string(), "trino".to_string()),
        (
            "app.kubernetes.io/component".to_string(),
            component.to_string(),
        ),
    ]);

    let probe = |initial_delay: i32, period: i32| Probe {
        http_get: Some(HTTPGetAction {
            path: Some("/v1/info".to_string()),
            port: IntOrString::Int(8080),
            scheme: Some("HTTP".to_string()),
            ..Default::default()
        }),
        initial_delay_seconds: Some(initial_delay),
        period_seconds: Some(period),
        timeout_seconds: Some(5),
        success_threshold: Some(1),
        failure_threshold: Some(3),
        ..Default::default()
    };

    let container = Container {
        name: "trino".to_string(),
        image: Some(cfg.trino_image.clone()),
        ports: Some(vec![ContainerPort {
            name: Some("trino-internal".to_string()),
            container_port: 8080,
            protocol: Some("TCP".to_string()),
            ..Default::default()
        }]),
        env: Some(vec![
            EnvVar {
                name: "AWS_ACCESS_KEY_ID".to_string(),
                value_from: Some(EnvVarSource {
                    secret_key_ref: Some(SecretKeySelector {
                        name: cred_secret.clone(),
                        key: "access-key-id".to_string(),
                        optional: Some(false),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            EnvVar {
                name: "AWS_SECRET_ACCESS_KEY".to_string(),
                value_from: Some(EnvVarSource {
                    secret_key_ref: Some(SecretKeySelector {
                        name: cred_secret,
                        key: "secret-access-key".to_string(),
                        optional: Some(false),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ]),
        volume_mounts: Some(vec![
            VolumeMount {
                name: "config".to_string(),
                mount_path: "/etc/trino".to_string(),
                read_only: Some(true),
                ..Default::default()
            },
            VolumeMount {
                name: "tls-truststore".to_string(),
                mount_path: "/etc/nest-tls".to_string(),
                read_only: Some(true),
                ..Default::default()
            },
            VolumeMount {
                name: "tmp".to_string(),
                mount_path: "/tmp".to_string(),
                ..Default::default()
            },
            VolumeMount {
                name: "trino-data".to_string(),
                mount_path: "/var/trino/data".to_string(),
                ..Default::default()
            },
        ]),
        readiness_probe: Some(probe(30, 10)),
        liveness_probe: Some(probe(60, 30)),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("500m".to_string())),
                ("memory".to_string(), Quantity("2Gi".to_string())),
            ])),
            limits: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("2000m".to_string())),
                ("memory".to_string(), Quantity("4Gi".to_string())),
            ])),
            ..Default::default()
        }),
        security_context: Some(SecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(1000),
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };

    Ok(Deployment {
        metadata: ObjectMeta {
            name: Some(deploy_name.to_string()),
            namespace: Some(namespace),
            labels: Some(labels.clone()),
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(replicas),
            selector: LabelSelector {
                match_labels: Some(selector_labels),
                ..Default::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    security_context: Some(PodSecurityContext {
                        run_as_non_root: Some(true),
                        run_as_user: Some(1000),
                        seccomp_profile: Some(SeccompProfile {
                            type_: "RuntimeDefault".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    containers: vec![container],
                    volumes: Some(vec![
                        Volume {
                            name: "config".to_string(),
                            config_map: Some(ConfigMapVolumeSource {
                                name: cm_name.to_string(),
                                default_mode: Some(0o644),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Volume {
                            name: "tls-truststore".to_string(),
                            secret: Some(SecretVolumeSource {
                                secret_name: Some("nest-ca-truststore".to_string()),
                                default_mode: Some(0o440),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Volume {
                            name: "tmp".to_string(),
                            empty_dir: Some(EmptyDirVolumeSource::default()),
                            ..Default::default()
                        },
                        Volume {
                            name: "trino-data".to_string(),
                            empty_dir: Some(EmptyDirVolumeSource::default()),
                            ..Default::default()
                        },
                    ]),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Builds the full manifest bundle for a `warehouse/trino` `DataResource` in
/// either `mode: shared` (tenant catalog + `access-control.properties` bound to
/// `DataPool(trino)`) or `mode: dedicated` (per-tenant coordinator + workers).
pub fn build_trino_manifests(dr: &DataResource, cfg: &Config) -> Result<TrinoManifestBundle> {
    let (res_name, namespace, owner_ref) = extract_meta(dr)?;
    let catalog_name = tenant_catalog_name(&dr.spec.tenant)?;
    let iceberg_uri = dr
        .spec
        .annotations
        .get("nest.penguintech.io/iceberg-endpoint")
        .cloned()
        .unwrap_or_else(|| "https://nest-db-proxy.nest.svc.cluster.local:8181".to_string());
    let iceberg_props = render_iceberg_catalog_properties(&iceberg_uri, cfg)?;

    match dr.spec.effective_mode() {
        ConsumptionMode::Shared => {
            let pool = dr
                .spec
                .pool_ref
                .clone()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| "nest-trino-shared".to_string());
            let (acl_props, rules_json) = render_shared_access_control(&dr.spec.tenant)?;
            let cm = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(format!("{res_name}-trino-shared-catalog")),
                    namespace: Some(namespace.clone()),
                    labels: Some(base_labels(dr, &res_name, "shared-catalog")),
                    owner_references: Some(vec![owner_ref]),
                    ..Default::default()
                },
                data: Some(BTreeMap::from([
                    (format!("catalog/{catalog_name}.properties"), iceberg_props),
                    ("etc/access-control.properties".to_string(), acl_props),
                    ("rules.json".to_string(), rules_json),
                ])),
                ..Default::default()
            };
            Ok(TrinoManifestBundle {
                coordinator_config_map: cm,
                worker_config_map: None,
                coordinator_deployment: None,
                worker_deployment: None,
                service: None,
                endpoints: ResourceEndpoints {
                    native: Some(format!(
                        "https://{pool}.{}.svc.cluster.local:8443/{catalog_name}",
                        cfg.namespace
                    )),
                    grpc: Some(cfg.db_proxy_grpc_endpoint.clone()),
                    rest: None,
                },
            })
        }
        ConsumptionMode::Dedicated => {
            let coord_name = format!("{res_name}-trino-coordinator");
            let worker_name = format!("{res_name}-trino-worker");
            let coord_cm_name = format!("{res_name}-trino-coordinator-config");
            let worker_cm_name = format!("{res_name}-trino-worker-config");
            let svc_name = format!("{res_name}-trino");

            let coord_cm = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(coord_cm_name.clone()),
                    namespace: Some(namespace.clone()),
                    labels: Some(base_labels(dr, &res_name, "coordinator")),
                    owner_references: Some(vec![owner_ref.clone()]),
                    ..Default::default()
                },
                data: Some(BTreeMap::from([
                    (
                        "config.properties".to_string(),
                        "coordinator=true\n\
                         node-scheduler.include-coordinator=false\n\
                         http-server.http.port=8080\n\
                         discovery.uri=http://localhost:8080\n"
                            .to_string(),
                    ),
                    (
                        "jvm.config".to_string(),
                        "-server\n-Xmx2G\n-XX:+UseG1GC\n-XX:G1HeapRegionSize=32M\n".to_string(),
                    ),
                    ("log.properties".to_string(), "io.trino=INFO\n".to_string()),
                    (
                        "catalog/iceberg.properties".to_string(),
                        iceberg_props.clone(),
                    ),
                ])),
                ..Default::default()
            };

            let worker_cm = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(worker_cm_name.clone()),
                    namespace: Some(namespace.clone()),
                    labels: Some(base_labels(dr, &res_name, "worker")),
                    owner_references: Some(vec![owner_ref.clone()]),
                    ..Default::default()
                },
                data: Some(BTreeMap::from([
                    (
                        "config.properties".to_string(),
                        format!(
                            "coordinator=false\n\
                             http-server.http.port=8080\n\
                             discovery.uri=http://{svc_name}.{namespace}.svc.cluster.local:8080\n"
                        ),
                    ),
                    (
                        "jvm.config".to_string(),
                        "-server\n-Xmx2G\n-XX:+UseG1GC\n-XX:G1HeapRegionSize=32M\n".to_string(),
                    ),
                    ("log.properties".to_string(), "io.trino=INFO\n".to_string()),
                    ("catalog/iceberg.properties".to_string(), iceberg_props),
                ])),
                ..Default::default()
            };

            let coord_deploy = build_trino_deployment(
                dr,
                cfg,
                &coord_name,
                &coord_cm_name,
                "coordinator",
                1,
                owner_ref.clone(),
            )?;
            let worker_deploy = build_trino_deployment(
                dr,
                cfg,
                &worker_name,
                &worker_cm_name,
                "worker",
                dr.spec.worker_replicas(),
                owner_ref.clone(),
            )?;

            let service = Service {
                metadata: ObjectMeta {
                    name: Some(svc_name.clone()),
                    namespace: Some(namespace.clone()),
                    labels: Some(base_labels(dr, &res_name, "coordinator")),
                    owner_references: Some(vec![owner_ref]),
                    ..Default::default()
                },
                spec: Some(ServiceSpec {
                    type_: Some("ClusterIP".to_string()),
                    selector: Some(BTreeMap::from([
                        ("nest.penguintech.io/dataresource".to_string(), res_name),
                        ("app.kubernetes.io/name".to_string(), "trino".to_string()),
                        (
                            "app.kubernetes.io/component".to_string(),
                            "coordinator".to_string(),
                        ),
                    ])),
                    ports: Some(vec![ServicePort {
                        name: Some("trino-internal".to_string()),
                        port: 8080,
                        target_port: Some(IntOrString::Int(8080)),
                        protocol: Some("TCP".to_string()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            Ok(TrinoManifestBundle {
                coordinator_config_map: coord_cm,
                worker_config_map: Some(worker_cm),
                coordinator_deployment: Some(coord_deploy),
                worker_deployment: Some(worker_deploy),
                service: Some(service),
                endpoints: ResourceEndpoints {
                    native: Some(format!(
                        "http://{svc_name}.{namespace}.svc.cluster.local:8080"
                    )),
                    grpc: Some(cfg.db_proxy_grpc_endpoint.clone()),
                    rest: None,
                },
            })
        }
    }
}

/// Builds a lightweight ConfigMap and advertised endpoints for non-Trino
/// analytics resources (`warehouse/duckdb`, `lakehouse/iceberg`, `clickhouse`,
/// `search`) reconciled by `svc-query`.
pub fn build_analytics_slice_config(
    dr: &DataResource,
    cfg: &Config,
) -> Result<(ConfigMap, ResourceEndpoints)> {
    let (res_name, namespace, owner_ref) = extract_meta(dr)?;
    let catalog = tenant_catalog_name(&dr.spec.tenant)?;
    let mode_str = match dr.spec.effective_mode() {
        ConsumptionMode::Shared => "shared",
        ConsumptionMode::Dedicated => "dedicated",
    };

    let (cm_suffix, data, endpoints) = match dr.spec.r#type.as_str() {
        "warehouse/duckdb" => (
            "duckdb-slice",
            BTreeMap::from([
                ("mode".to_string(), mode_str.to_string()),
                ("s3_endpoint".to_string(), cfg.s3_endpoint.clone()),
                (
                    "s3_scope".to_string(),
                    format!("s3://nest-lake-{}/", dr.spec.tenant),
                ),
                ("max_scan_bytes".to_string(), "107374182400".to_string()),
            ]),
            ResourceEndpoints {
                native: Some(format!(
                    "flight+tls://nest-db-proxy.{}.svc.cluster.local:32010",
                    cfg.namespace
                )),
                grpc: Some(cfg.db_proxy_grpc_endpoint.clone()),
                rest: None,
            },
        ),
        "lakehouse/iceberg" => (
            "iceberg-catalog",
            BTreeMap::from([
                ("mode".to_string(), mode_str.to_string()),
                ("catalog".to_string(), catalog),
                ("s3_endpoint".to_string(), cfg.s3_endpoint.clone()),
                (
                    "warehouse".to_string(),
                    format!("s3://nest-lake-{}/{res_name}/", dr.spec.tenant),
                ),
                (
                    "tls_truststore".to_string(),
                    cfg.tls_truststore_path.clone(),
                ),
            ]),
            ResourceEndpoints {
                native: Some(format!(
                    "https://nest-db-proxy.{}.svc.cluster.local:8181/v1",
                    cfg.namespace
                )),
                grpc: Some(cfg.db_proxy_grpc_endpoint.clone()),
                rest: Some(format!(
                    "https://nest-db-proxy.{}.svc.cluster.local:8181/v1",
                    cfg.namespace
                )),
            },
        ),
        "clickhouse" => (
            "clickhouse-config",
            BTreeMap::from([
                ("mode".to_string(), mode_str.to_string()),
                ("tenant_database".to_string(), catalog),
                ("s3_endpoint".to_string(), cfg.s3_endpoint.clone()),
            ]),
            ResourceEndpoints {
                native: Some(format!(
                    "clickhouse://{res_name}-clickhouse.{namespace}.svc.cluster.local:9440"
                )),
                grpc: Some(cfg.db_proxy_grpc_endpoint.clone()),
                rest: None,
            },
        ),
        "search" => (
            "search-config",
            BTreeMap::from([
                ("mode".to_string(), mode_str.to_string()),
                ("tenant_index_prefix".to_string(), catalog),
            ]),
            ResourceEndpoints {
                native: Some(format!(
                    "https://{res_name}-search.{namespace}.svc.cluster.local:9200"
                )),
                grpc: Some(cfg.db_proxy_grpc_endpoint.clone()),
                rest: None,
            },
        ),
        other => {
            return Err(Error::InvalidSpec(format!(
                "unsupported analytics slice type {other:?}"
            )));
        }
    };

    let cm = ConfigMap {
        metadata: ObjectMeta {
            name: Some(format!("{res_name}-{cm_suffix}")),
            namespace: Some(namespace),
            labels: Some(base_labels(dr, &res_name, cm_suffix)),
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        data: Some(data),
        ..Default::default()
    };
    Ok((cm, endpoints))
}

/// Applies all manifests for an analytics `DataResource` via Kubernetes
/// Server-Side Apply (`Patch::Apply`, `fieldManager = "nest-svc-query"`).
pub async fn reconcile_analytics(
    client: &Client,
    dr: &DataResource,
    cfg: &Config,
) -> Result<ResourceEndpoints> {
    let (_, namespace, _) = extract_meta(dr)?;
    let params = PatchParams::apply(FIELD_MANAGER).force();
    let cm_api: Api<ConfigMap> = Api::namespaced(client.clone(), &namespace);

    if dr.spec.r#type == "warehouse/trino" {
        let bundle = build_trino_manifests(dr, cfg)?;
        let cm_name = bundle
            .coordinator_config_map
            .metadata
            .name
            .clone()
            .ok_or(Error::MissingName)?;
        cm_api
            .patch(
                &cm_name,
                &params,
                &Patch::Apply(&bundle.coordinator_config_map),
            )
            .await?;

        if let Some(worker_cm) = &bundle.worker_config_map {
            let name = worker_cm.metadata.name.clone().ok_or(Error::MissingName)?;
            cm_api
                .patch(&name, &params, &Patch::Apply(worker_cm))
                .await?;
        }
        let deploy_api: Api<Deployment> = Api::namespaced(client.clone(), &namespace);
        if let Some(coord_deploy) = &bundle.coordinator_deployment {
            let name = coord_deploy
                .metadata
                .name
                .clone()
                .ok_or(Error::MissingName)?;
            deploy_api
                .patch(&name, &params, &Patch::Apply(coord_deploy))
                .await?;
        }
        if let Some(worker_deploy) = &bundle.worker_deployment {
            let name = worker_deploy
                .metadata
                .name
                .clone()
                .ok_or(Error::MissingName)?;
            deploy_api
                .patch(&name, &params, &Patch::Apply(worker_deploy))
                .await?;
        }
        if let Some(svc) = &bundle.service {
            let svc_api: Api<Service> = Api::namespaced(client.clone(), &namespace);
            let name = svc.metadata.name.clone().ok_or(Error::MissingName)?;
            svc_api.patch(&name, &params, &Patch::Apply(svc)).await?;
        }
        return Ok(bundle.endpoints);
    }

    let (cm, endpoints) = build_analytics_slice_config(dr, cfg)?;
    let cm_name = cm.metadata.name.clone().ok_or(Error::MissingName)?;
    cm_api.patch(&cm_name, &params, &Patch::Apply(&cm)).await?;
    Ok(endpoints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::fixtures;

    fn cfg() -> Config {
        Config::from_lookup(|_| None).expect("default config")
    }

    #[test]
    fn trino_dedicated_fixes_both_go_defects() {
        let dr = fixtures::dr(
            "warehouse/trino",
            "0193f8a2-7c11-7000-8000-4a91c0ffee01",
            Some(ConsumptionMode::Dedicated),
        );
        let bundle = build_trino_manifests(&dr, &cfg()).expect("bundle");

        // Defect 1: catalog/iceberg.properties PQ-TLS native S3 + zero plaintext secrets.
        let props = bundle
            .coordinator_config_map
            .data
            .as_ref()
            .expect("data")
            .get("catalog/iceberg.properties")
            .expect("iceberg.properties");
        assert!(props.contains("fs.native-s3.enabled=true"));
        assert!(props.contains("s3.endpoint=https://nest-db-proxy.nest.svc.cluster.local:9000"));
        assert!(props.contains("s3.path-style-access=true"));
        assert!(props.contains("s3.ssl.trust-store-path=/etc/nest-tls/ca.p12"));
        assert!(props.contains("${ENV:AWS_ACCESS_KEY_ID}"));
        assert!(!props.contains("iceberg:iceberg"));
        assert!(!props.contains("rook-ceph-rgw-nest"));

        // Defect 2: readOnlyRootFilesystem = true + emptyDir at /tmp & /var/trino/data.
        for deploy in [
            bundle.coordinator_deployment.as_ref().expect("coord"),
            bundle.worker_deployment.as_ref().expect("worker"),
        ] {
            let pod_spec = deploy
                .spec
                .as_ref()
                .expect("spec")
                .template
                .spec
                .as_ref()
                .expect("pod spec");
            let container = &pod_spec.containers[0];
            let sc = container.security_context.as_ref().expect("sc");
            assert_eq!(sc.read_only_root_filesystem, Some(true));
            assert_eq!(sc.run_as_non_root, Some(true));
            assert_eq!(sc.run_as_user, Some(1000));
            assert_eq!(sc.allow_privilege_escalation, Some(false));

            let mounts: Vec<&str> = container
                .volume_mounts
                .as_ref()
                .expect("mounts")
                .iter()
                .map(|m| m.mount_path.as_str())
                .collect();
            assert!(mounts.contains(&"/tmp"));
            assert!(mounts.contains(&"/var/trino/data"));
            assert!(mounts.contains(&"/etc/nest-tls"));

            // Credentials come strictly from SecretKeyRef, never plaintext values.
            for env in container.env.as_ref().expect("env") {
                assert!(env.value.is_none(), "secret env must not be plaintext");
                assert!(
                    env.value_from
                        .as_ref()
                        .and_then(|v| v.secret_key_ref.as_ref())
                        .is_some(),
                    "secret env must use secretKeyRef"
                );
            }
        }
        assert!(bundle.service.is_some());
    }

    #[test]
    fn trino_shared_isolates_tenant_catalog_with_access_control() {
        let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee01";
        let dr = fixtures::dr("warehouse/trino", tenant, Some(ConsumptionMode::Shared));
        let bundle = build_trino_manifests(&dr, &cfg()).expect("shared bundle");

        assert!(bundle.coordinator_deployment.is_none());
        assert!(bundle.worker_deployment.is_none());
        assert!(bundle.service.is_none());

        let data = bundle.coordinator_config_map.data.as_ref().expect("data");
        assert!(data.contains_key("catalog/t_0193f8a27c11700080004a91c0ffee01.properties"));
        let acl = data
            .get("etc/access-control.properties")
            .expect("access-control.properties");
        assert!(acl.contains("access-control.name=file"));
        let rules = data.get("rules.json").expect("rules.json");
        assert!(rules.contains("t_0193f8a27c11700080004a91c0ffee01"));
        assert!(rules.contains("\"allow\": \"none\""));
    }

    #[test]
    fn builds_slices_for_duckdb_iceberg_clickhouse_and_search() {
        let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee01";
        for ty in [
            "warehouse/duckdb",
            "lakehouse/iceberg",
            "clickhouse",
            "search",
        ] {
            let dr = fixtures::dr(ty, tenant, Some(ConsumptionMode::Shared));
            let (cm, eps) = build_analytics_slice_config(&dr, &cfg()).expect("slice");
            assert!(cm.metadata.name.is_some());
            assert!(eps.grpc.is_some());
        }

        let bad = fixtures::dr("postgres", tenant, None);
        assert!(build_analytics_slice_config(&bad, &cfg()).is_err());
        assert!(tenant_catalog_name("not-valid-hex!").is_err());
    }

    #[tokio::test]
    async fn reconcile_analytics_applies_via_ssa_field_manager() {
        use http::{Request, Response, StatusCode};
        use kube::client::Body;
        use std::sync::{Arc, Mutex};

        let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen_paths.clone();
        let svc = tower::service_fn(move |req: Request<Body>| {
            let path_and_query = req
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_default();
            seen_clone.lock().unwrap().push(path_and_query.clone());
            let (api_version, kind) = if path_and_query.contains("/deployments/") {
                ("apps/v1", "Deployment")
            } else if path_and_query.contains("/services/") {
                ("v1", "Service")
            } else {
                ("v1", "ConfigMap")
            };
            async move {
                let body = Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "apiVersion": api_version,
                        "kind": kind,
                        "metadata": { "name": "ok", "namespace": "tenant-a" }
                    }))
                    .unwrap(),
                );
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(body)
                        .unwrap(),
                )
            }
        });
        let client = Client::new(svc, "tenant-a");

        // Shared Trino applies 1 ConfigMap via SSA with fieldManager=nest-svc-query.
        let dr_shared = fixtures::dr(
            "warehouse/trino",
            "0193f8a2-7c11-7000-8000-4a91c0ffee01",
            Some(ConsumptionMode::Shared),
        );
        let eps = reconcile_analytics(&client, &dr_shared, &cfg())
            .await
            .expect("shared reconcile");
        assert!(eps
            .native
            .as_deref()
            .unwrap()
            .contains("t_0193f8a27c11700080004a91c0ffee01"));

        // Dedicated Trino applies 2 ConfigMaps + 2 Deployments + 1 Service.
        let dr_ded = fixtures::dr(
            "warehouse/trino",
            "0193f8a2-7c11-7000-8000-4a91c0ffee01",
            Some(ConsumptionMode::Dedicated),
        );
        let _ = reconcile_analytics(&client, &dr_ded, &cfg())
            .await
            .expect("dedicated reconcile");

        // DuckDB slice applies 1 ConfigMap.
        let dr_duck = fixtures::dr(
            "warehouse/duckdb",
            "0193f8a2-7c11-7000-8000-4a91c0ffee01",
            Some(ConsumptionMode::Shared),
        );
        let _ = reconcile_analytics(&client, &dr_duck, &cfg())
            .await
            .expect("duckdb reconcile");

        let calls = seen_paths.lock().unwrap();
        assert_eq!(calls.len(), 7);
        assert!(calls
            .iter()
            .all(|u| u.contains(&format!("fieldManager={FIELD_MANAGER}"))));
    }
}
