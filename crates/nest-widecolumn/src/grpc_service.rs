//! Tonic gRPC implementation of `nest.dataplane.v1.WideColumnService`.
//!
//! Enforces `require_api_version_v1`, tenant-first isolation, and `nest-gating`
//! (`nest.widecolumn` PostHog rollout flag) on every RPC before dispatching into
//! [`OccTransactionCoordinator`].

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use futures::Stream;
use nest_dataplane_proto::nest::dataplane::v1 as proto;
use nest_dataplane_proto::nest::dataplane::v1::wide_column_service_server::{
    WideColumnService, WideColumnServiceServer,
};
use nest_dataplane_proto::{require_api_version_v1, API_VERSION_V1};
use nest_gating::Gate;
use tonic::{Request, Response, Status};
use tracing::{debug, warn};

use crate::error::{Result, WideColumnError};
use crate::expressions::{AttrValue, ExpressionContext};
use crate::transactions::{
    BatchWriteOp, DeleteItemParams, GetItemParams, OccTransactionCoordinator, PutItemParams,
    QueryParams, ScanParams, TransactOp, UpdateItemParams,
};

/// Category identifier passed to `nest_gating::Gate::evaluate` (checks flag `nest.widecolumn`).
pub const WIDECOLUMN_GATE_CATEGORY: &str = "widecolumn";

/// Tonic gRPC service implementation backing `nest.dataplane.v1.WideColumnService`.
pub struct WideColumnGrpcService {
    coordinator: Arc<OccTransactionCoordinator>,
    gate: Arc<Gate>,
    namespace: String,
}

impl WideColumnGrpcService {
    /// Creates a new [`WideColumnGrpcService`] backed by `coordinator` and `gate`.
    #[must_use]
    pub fn new(
        coordinator: Arc<OccTransactionCoordinator>,
        gate: Arc<Gate>,
        namespace: impl Into<String>,
    ) -> Self {
        Self {
            coordinator,
            gate,
            namespace: namespace.into(),
        }
    }

    /// Wraps this service into a Tonic [`WideColumnServiceServer`].
    #[must_use]
    pub fn into_server(self) -> WideColumnServiceServer<Self> {
        WideColumnServiceServer::new(self)
    }

    fn validate_request(
        &self,
        api_version: &str,
        tenant: Option<&proto::TenantContext>,
    ) -> std::result::Result<String, Status> {
        require_api_version_v1(api_version)?;
        let Some(t) = tenant else {
            return Err(Status::permission_denied("missing TenantContext"));
        };
        let tenant_uuid = t.tenant_uuid.trim();
        if tenant_uuid.is_empty() {
            return Err(Status::permission_denied(
                "TenantContext.tenant_uuid must not be empty",
            ));
        }
        let decision = self
            .gate
            .evaluate(WIDECOLUMN_GATE_CATEGORY, &self.namespace, tenant_uuid);
        if !decision.allowed {
            warn!(
                tenant_uuid,
                code = %decision.code,
                "widecolumn gRPC call denied by feature gate"
            );
            return Err(Status::permission_denied(format!(
                "{}: {}",
                decision.code, decision.message
            )));
        }
        Ok(tenant_uuid.to_string())
    }
}

fn build_expr_ctx(
    names: &std::collections::HashMap<String, String>,
    values: &std::collections::HashMap<String, proto::AttributeValue>,
) -> Result<ExpressionContext> {
    let mut n = BTreeMap::new();
    for (k, v) in names {
        n.insert(k.clone(), v.clone());
    }
    let mut v = BTreeMap::new();
    for (k, val) in values {
        v.insert(k.clone(), AttrValue::from_proto(val)?);
    }
    Ok(ExpressionContext::new(n, v))
}

fn non_empty(s: String) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}

type ItemPageStream =
    Pin<Box<dyn Stream<Item = std::result::Result<proto::WideColumnItemPage, Status>> + Send>>;

#[tonic::async_trait]
impl WideColumnService for WideColumnGrpcService {
    type QueryStream = ItemPageStream;
    type ScanStream = ItemPageStream;

    async fn get_item(
        &self,
        request: Request<proto::GetItemRequest>,
    ) -> std::result::Result<Response<proto::GetItemResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;
        let key = AttrValue::item_from_proto_map(&req.key).map_err(Status::from)?;
        let expr_ctx = build_expr_ctx(&req.expression_attribute_names, &Default::default())
            .map_err(Status::from)?;

        let item = self
            .coordinator
            .get_item(
                &tenant_uuid,
                GetItemParams {
                    table_ref: req.table_uuid,
                    key,
                    projection_expression: non_empty(req.projection_expression),
                    expr_ctx,
                },
            )
            .await
            .map_err(Status::from)?;

        let (found, map) = match item {
            Some(it) => (true, AttrValue::item_to_proto_map(&it)),
            None => (false, Default::default()),
        };
        Ok(Response::new(proto::GetItemResponse {
            api_version: API_VERSION_V1.to_string(),
            found,
            item: map,
        }))
    }

    async fn put_item(
        &self,
        request: Request<proto::PutItemRequest>,
    ) -> std::result::Result<Response<proto::PutItemResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;
        let item = AttrValue::item_from_proto_map(&req.item).map_err(Status::from)?;
        let expr_ctx = build_expr_ctx(
            &req.expression_attribute_names,
            &req.expression_attribute_values,
        )
        .map_err(Status::from)?;

        let old = self
            .coordinator
            .put_item(
                &tenant_uuid,
                PutItemParams {
                    table_ref: req.table_uuid,
                    item,
                    condition_expression: non_empty(req.condition_expression),
                    expr_ctx,
                },
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(proto::PutItemResponse {
            api_version: API_VERSION_V1.to_string(),
            old_attributes: old
                .as_ref()
                .map(AttrValue::item_to_proto_map)
                .unwrap_or_default(),
        }))
    }

    async fn update_item(
        &self,
        request: Request<proto::UpdateItemRequest>,
    ) -> std::result::Result<Response<proto::UpdateItemResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;
        let key = AttrValue::item_from_proto_map(&req.key).map_err(Status::from)?;
        let expr_ctx = build_expr_ctx(
            &req.expression_attribute_names,
            &req.expression_attribute_values,
        )
        .map_err(Status::from)?;

        let updated = self
            .coordinator
            .update_item(
                &tenant_uuid,
                UpdateItemParams {
                    table_ref: req.table_uuid,
                    key,
                    update_expression: req.update_expression,
                    condition_expression: non_empty(req.condition_expression),
                    expr_ctx,
                },
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(proto::UpdateItemResponse {
            api_version: API_VERSION_V1.to_string(),
            attributes: AttrValue::item_to_proto_map(&updated),
        }))
    }

    async fn delete_item(
        &self,
        request: Request<proto::DeleteItemRequest>,
    ) -> std::result::Result<Response<proto::DeleteItemResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;
        let key = AttrValue::item_from_proto_map(&req.key).map_err(Status::from)?;
        let expr_ctx = build_expr_ctx(
            &req.expression_attribute_names,
            &req.expression_attribute_values,
        )
        .map_err(Status::from)?;

        let old = self
            .coordinator
            .delete_item(
                &tenant_uuid,
                DeleteItemParams {
                    table_ref: req.table_uuid,
                    key,
                    condition_expression: non_empty(req.condition_expression),
                    expr_ctx,
                },
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(proto::DeleteItemResponse {
            api_version: API_VERSION_V1.to_string(),
            old_attributes: old
                .as_ref()
                .map(AttrValue::item_to_proto_map)
                .unwrap_or_default(),
        }))
    }

    async fn query(
        &self,
        request: Request<proto::QueryItemsRequest>,
    ) -> std::result::Result<Response<Self::QueryStream>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;
        let expr_ctx = build_expr_ctx(
            &req.expression_attribute_names,
            &req.expression_attribute_values,
        )
        .map_err(Status::from)?;

        let page = self
            .coordinator
            .query(
                &tenant_uuid,
                QueryParams {
                    table_ref: req.table_uuid,
                    index_name: non_empty(req.index_name),
                    key_condition_expression: req.key_condition_expression,
                    filter_expression: non_empty(req.filter_expression),
                    projection_expression: non_empty(req.projection_expression),
                    expr_ctx,
                    scan_index_forward: req.scan_index_forward,
                    limit: if req.limit > 0 {
                        Some(req.limit as usize)
                    } else {
                        None
                    },
                    exclusive_start_key: if req.exclusive_start_key.is_empty() {
                        None
                    } else {
                        Some(req.exclusive_start_key)
                    },
                },
            )
            .await
            .map_err(Status::from)?;

        let proto_page = proto::WideColumnItemPage {
            api_version: API_VERSION_V1.to_string(),
            items: page
                .items
                .iter()
                .map(|it| proto::AttributeMap {
                    entries: AttrValue::item_to_proto_map(it),
                })
                .collect(),
            last_evaluated_key: page.last_evaluated_key.unwrap_or_default(),
        };
        debug!(items = proto_page.items.len(), "gRPC Query complete");
        Ok(Response::new(Box::pin(futures::stream::once(async move {
            Ok(proto_page)
        }))))
    }

    async fn scan(
        &self,
        request: Request<proto::ScanItemsRequest>,
    ) -> std::result::Result<Response<Self::ScanStream>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;
        let expr_ctx = build_expr_ctx(
            &req.expression_attribute_names,
            &req.expression_attribute_values,
        )
        .map_err(Status::from)?;

        let page = self
            .coordinator
            .scan(
                &tenant_uuid,
                ScanParams {
                    table_ref: req.table_uuid,
                    index_name: non_empty(req.index_name),
                    filter_expression: non_empty(req.filter_expression),
                    projection_expression: non_empty(req.projection_expression),
                    expr_ctx,
                    limit: if req.limit > 0 {
                        Some(req.limit as usize)
                    } else {
                        None
                    },
                    exclusive_start_key: if req.exclusive_start_key.is_empty() {
                        None
                    } else {
                        Some(req.exclusive_start_key)
                    },
                },
            )
            .await
            .map_err(Status::from)?;

        let proto_page = proto::WideColumnItemPage {
            api_version: API_VERSION_V1.to_string(),
            items: page
                .items
                .iter()
                .map(|it| proto::AttributeMap {
                    entries: AttrValue::item_to_proto_map(it),
                })
                .collect(),
            last_evaluated_key: page.last_evaluated_key.unwrap_or_default(),
        };
        Ok(Response::new(Box::pin(futures::stream::once(async move {
            Ok(proto_page)
        }))))
    }

    async fn batch_get_item(
        &self,
        request: Request<proto::BatchGetItemRequest>,
    ) -> std::result::Result<Response<proto::BatchGetItemResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;

        let mut batch_reqs = Vec::with_capacity(req.request_items.len());
        for entry in req.request_items {
            let mut keys = Vec::with_capacity(entry.keys.len());
            for k in &entry.keys {
                keys.push(AttrValue::item_from_proto_map(&k.entries).map_err(Status::from)?);
            }
            let ctx = build_expr_ctx(&entry.expression_attribute_names, &Default::default())
                .map_err(Status::from)?;
            batch_reqs.push((
                entry.table_uuid,
                keys,
                non_empty(entry.projection_expression),
                ctx,
            ));
        }

        let results = self
            .coordinator
            .batch_get_item(&tenant_uuid, batch_reqs)
            .await
            .map_err(Status::from)?;

        let responses = results
            .into_iter()
            .map(|(table_uuid, items)| proto::BatchGetTableResult {
                table_uuid,
                items: items
                    .iter()
                    .map(|it| proto::AttributeMap {
                        entries: AttrValue::item_to_proto_map(it),
                    })
                    .collect(),
                unprocessed_keys: Vec::new(),
            })
            .collect();

        Ok(Response::new(proto::BatchGetItemResponse {
            api_version: API_VERSION_V1.to_string(),
            responses,
        }))
    }

    async fn batch_write_item(
        &self,
        request: Request<proto::BatchWriteItemRequest>,
    ) -> std::result::Result<Response<proto::BatchWriteItemResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;

        let mut batch_reqs = Vec::with_capacity(req.request_items.len());
        for tbl in req.request_items {
            let mut ops = Vec::with_capacity(tbl.writes.len());
            for wr in tbl.writes {
                match wr.op {
                    Some(proto::write_request::Op::PutItem(m)) => {
                        ops.push(BatchWriteOp::Put(
                            AttrValue::item_from_proto_map(&m.entries).map_err(Status::from)?,
                        ));
                    }
                    Some(proto::write_request::Op::DeleteKey(m)) => {
                        ops.push(BatchWriteOp::Delete(
                            AttrValue::item_from_proto_map(&m.entries).map_err(Status::from)?,
                        ));
                    }
                    None => {
                        return Err(Status::from(WideColumnError::Validation {
                            message: "WriteRequest missing op oneof".to_string(),
                        }));
                    }
                }
            }
            batch_reqs.push((tbl.table_uuid, ops));
        }

        self.coordinator
            .batch_write_item(&tenant_uuid, batch_reqs)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(proto::BatchWriteItemResponse {
            api_version: API_VERSION_V1.to_string(),
            unprocessed_items: Vec::new(),
        }))
    }

    async fn transact_write_items(
        &self,
        request: Request<proto::TransactWriteItemsRequest>,
    ) -> std::result::Result<Response<proto::TransactWriteItemsResponse>, Status> {
        let req = request.into_inner();
        let tenant_uuid = self.validate_request(&req.api_version, req.tenant.as_ref())?;

        let mut ops = Vec::with_capacity(req.items.len());
        for item in req.items {
            match item.op {
                Some(proto::transact_write_op::Op::ConditionCheck(cc)) => {
                    ops.push(TransactOp::ConditionCheck {
                        table_ref: cc.table_uuid,
                        key: AttrValue::item_from_proto_map(&cc.key).map_err(Status::from)?,
                        condition_expression: cc.condition_expression,
                        expr_ctx: build_expr_ctx(
                            &cc.expression_attribute_names,
                            &cc.expression_attribute_values,
                        )
                        .map_err(Status::from)?,
                    });
                }
                Some(proto::transact_write_op::Op::Put(p)) => {
                    ops.push(TransactOp::Put {
                        table_ref: p.table_uuid,
                        item: AttrValue::item_from_proto_map(&p.item).map_err(Status::from)?,
                        condition_expression: non_empty(p.condition_expression),
                        expr_ctx: build_expr_ctx(
                            &p.expression_attribute_names,
                            &p.expression_attribute_values,
                        )
                        .map_err(Status::from)?,
                    });
                }
                Some(proto::transact_write_op::Op::Update(u)) => {
                    ops.push(TransactOp::Update {
                        table_ref: u.table_uuid,
                        key: AttrValue::item_from_proto_map(&u.key).map_err(Status::from)?,
                        update_expression: u.update_expression,
                        condition_expression: non_empty(u.condition_expression),
                        expr_ctx: build_expr_ctx(
                            &u.expression_attribute_names,
                            &u.expression_attribute_values,
                        )
                        .map_err(Status::from)?,
                    });
                }
                Some(proto::transact_write_op::Op::Delete(d)) => {
                    ops.push(TransactOp::Delete {
                        table_ref: d.table_uuid,
                        key: AttrValue::item_from_proto_map(&d.key).map_err(Status::from)?,
                        condition_expression: non_empty(d.condition_expression),
                        expr_ctx: build_expr_ctx(
                            &d.expression_attribute_names,
                            &d.expression_attribute_values,
                        )
                        .map_err(Status::from)?,
                    });
                }
                None => {
                    return Err(Status::from(WideColumnError::Validation {
                        message: "TransactWriteOp missing op oneof".to_string(),
                    }));
                }
            }
        }

        self.coordinator
            .transact_write_items(
                &tenant_uuid,
                non_empty(req.client_request_token).as_deref(),
                ops,
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(proto::TransactWriteItemsResponse {
            api_version: API_VERSION_V1.to_string(),
            committed: true,
        }))
    }
}
