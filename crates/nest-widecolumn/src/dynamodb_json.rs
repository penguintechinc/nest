//! Clean-room AWS DynamoDB HTTP/JSON (`DynamoDB_20120810`) protocol handler
//! with constant-time AWS SigV4 (`aws-lc-rs`) verification and full support for
//! all 15 low-level DynamoDB operations.
//!
//! Implemented strictly from the public Amazon DynamoDB Low-Level API Reference
//! (`20120810`) and AWS Signature Version 4 specification.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{self, SHA256};
use aws_lc_rs::hmac;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nest_gating::Gate;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tracing::debug;
use uuid::Uuid;

use crate::error::{Result, WideColumnError};
use crate::expressions::{AttrValue, ExpressionContext, Item};
use crate::grpc_service::WIDECOLUMN_GATE_CATEGORY;
use crate::indexes::{
    IndexKind, IndexProjection, ScalarType, SecondaryIndexDef, TableSchema, TtlConfig,
};
use crate::key_codec::KeyCodec;
use crate::transactions::{
    BatchWriteOp, DeleteItemParams, GetItemParams, OccTransactionCoordinator, PutItemParams,
    QueryParams, ScanParams, TransactGetOp, TransactOp, UpdateItemParams,
};

/// Wire `Content-Type` header used by `DynamoDB_20120810` requests and responses.
pub const DYNAMODB_CONTENT_TYPE: &str = "application/x-amz-json-1.0";
/// Required `X-Amz-Target` prefix for DynamoDB JSON 1.0 requests.
pub const DYNAMODB_TARGET_PREFIX: &str = "DynamoDB_20120810.";
/// SigV4 algorithm header prefix.
pub const AWS4_ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// Tenant SigV4 credential entry authorizing DynamoDB HTTP/JSON callers.
#[derive(Debug, Clone)]
pub struct DynamoDbCredential {
    /// AWS access key ID (`AKIA...` or STS `NSTS...`).
    pub access_key_id: String,
    /// Secret access key used for HMAC-SHA256 SigV4 verification.
    pub secret_access_key: String,
    /// Optional STS session token (`X-Amz-Security-Token`).
    pub session_token: Option<String>,
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: String,
}

/// Thread-safe in-memory credential store for DynamoDB SigV4 authentication.
#[derive(Debug, Default)]
pub struct DynamoDbCredentialStore {
    creds: RwLock<HashMap<String, DynamoDbCredential>>,
}

impl DynamoDbCredentialStore {
    /// Creates an empty credential store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tenant SigV4 credential.
    pub fn insert(&self, cred: DynamoDbCredential) {
        self.creds.write().insert(cred.access_key_id.clone(), cred);
    }

    /// Resolves a credential by access key ID.
    #[must_use]
    pub fn resolve(&self, access_key_id: &str) -> Option<DynamoDbCredential> {
        self.creds.read().get(access_key_id).cloned()
    }
}

/// Shared handler state for [`DynamoDbJsonHandler`] and [`start_dynamodb_server`].
#[derive(Clone)]
pub struct DynamoDbJsonHandler {
    coordinator: Arc<OccTransactionCoordinator>,
    creds: Arc<DynamoDbCredentialStore>,
    gate: Arc<Gate>,
    namespace: String,
}

impl DynamoDbJsonHandler {
    /// Creates a new [`DynamoDbJsonHandler`] enforcing SigV4 authentication and `nest.widecolumn` gating.
    #[must_use]
    pub fn new(
        coordinator: Arc<OccTransactionCoordinator>,
        creds: Arc<DynamoDbCredentialStore>,
        gate: Arc<Gate>,
        namespace: impl Into<String>,
    ) -> Self {
        Self {
            coordinator,
            creds,
            gate,
            namespace: namespace.into(),
        }
    }

    /// Handles a single incoming DynamoDB HTTP/JSON request, returning an exact
    /// `application/x-amz-json-1.0` response or DynamoDB error envelope.
    pub async fn handle_http(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let request_id = Uuid::new_v4().to_string();
        let method = req.method().clone();
        let uri = req.uri().clone();
        let headers = req.headers().clone();

        let body_bytes = match req.into_body().collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(e) => {
                return build_error_response(
                    &WideColumnError::Internal {
                        detail: format!("read HTTP body: {e}"),
                    },
                    &request_id,
                );
            }
        };

        match self
            .dispatch_raw(&method, &uri, &headers, &body_bytes)
            .await
        {
            Ok(json_val) => {
                let body = json_val.to_string();
                Response::builder()
                    .status(StatusCode::OK)
                    .header(http::header::CONTENT_TYPE, DYNAMODB_CONTENT_TYPE)
                    .header("x-amzn-requestid", &request_id)
                    .body(Full::new(Bytes::from(body)))
                    .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
            }
            Err(err) => build_error_response(&err, &request_id),
        }
    }

    /// Verifies SigV4 + `nest.widecolumn` gate and dispatches `X-Amz-Target` directly
    /// from raw HTTP components (callable both by hyper server and unit tests).
    pub async fn dispatch_raw(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Value> {
        if *method != Method::POST {
            return Err(WideColumnError::Validation {
                message: format!("DynamoDB JSON endpoint requires POST, got {method}"),
            });
        }
        let cred = verify_sigv4_request(method, uri, headers, body, &self.creds)?;
        let decision =
            self.gate
                .evaluate(WIDECOLUMN_GATE_CATEGORY, &self.namespace, &cred.tenant_uuid);
        if !decision.allowed {
            return Err(WideColumnError::FeatureGated {
                code: decision.code,
                message: decision.message,
            });
        }

        let target = headers
            .get("x-amz-target")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| WideColumnError::Validation {
                message: "missing X-Amz-Target header".to_string(),
            })?;
        let op = target.strip_prefix(DYNAMODB_TARGET_PREFIX).ok_or_else(|| {
            WideColumnError::Validation {
                message: format!("unsupported X-Amz-Target {target:?}"),
            }
        })?;

        let payload: Value = if body.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(body).map_err(|e| WideColumnError::Validation {
                message: format!("invalid DynamoDB JSON body: {e}"),
            })?
        };

        debug!(tenant_uuid = %cred.tenant_uuid, op, "dispatching DynamoDB_20120810 op");
        self.dispatch_operation(&cred.tenant_uuid, op, payload)
            .await
    }

    async fn dispatch_operation(
        &self,
        tenant_uuid: &str,
        op: &str,
        payload: Value,
    ) -> Result<Value> {
        match op {
            "CreateTable" => self.op_create_table(tenant_uuid, payload),
            "DeleteTable" => self.op_delete_table(tenant_uuid, payload),
            "DescribeTable" => self.op_describe_table(tenant_uuid, payload),
            "ListTables" => self.op_list_tables(tenant_uuid, payload),
            "PutItem" => self.op_put_item(tenant_uuid, payload).await,
            "GetItem" => self.op_get_item(tenant_uuid, payload).await,
            "UpdateItem" => self.op_update_item(tenant_uuid, payload).await,
            "DeleteItem" => self.op_delete_item(tenant_uuid, payload).await,
            "Query" => self.op_query(tenant_uuid, payload).await,
            "Scan" => self.op_scan(tenant_uuid, payload).await,
            "BatchGetItem" => self.op_batch_get_item(tenant_uuid, payload).await,
            "BatchWriteItem" => self.op_batch_write_item(tenant_uuid, payload).await,
            "TransactWriteItems" => self.op_transact_write_items(tenant_uuid, payload).await,
            "TransactGetItems" => self.op_transact_get_items(tenant_uuid, payload).await,
            "UpdateTimeToLive" => self.op_update_time_to_live(tenant_uuid, payload),
            other => Err(WideColumnError::Validation {
                message: format!("unsupported DynamoDB operation {other:?}"),
            }),
        }
    }

    fn op_create_table(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let req: CreateTableWire =
            serde_json::from_value(payload).map_err(|e| WideColumnError::Validation {
                message: format!("invalid CreateTable payload: {e}"),
            })?;

        let (pk_attr, sk_attr) = parse_key_schema(&req.key_schema)?;
        let mut attribute_types = BTreeMap::new();
        for def in req.attribute_definitions {
            let st = match def.attribute_type.as_str() {
                "S" => ScalarType::S,
                "N" => ScalarType::N,
                "B" => ScalarType::B,
                other => {
                    return Err(WideColumnError::Validation {
                        message: format!("unsupported AttributeType {other:?}"),
                    });
                }
            };
            attribute_types.insert(def.attribute_name, st);
        }

        let mut lsis = Vec::new();
        for l in req.local_secondary_indexes.unwrap_or_default() {
            let (lpk, lsk) = parse_key_schema(&l.key_schema)?;
            lsis.push(SecondaryIndexDef {
                index_id: 0,
                name: l.index_name,
                kind: IndexKind::Local,
                pk_attr: lpk,
                sk_attr: lsk,
                projection: parse_projection(l.projection),
            });
        }

        let mut gsis = Vec::new();
        for g in req.global_secondary_indexes.unwrap_or_default() {
            let (gpk, gsk) = parse_key_schema(&g.key_schema)?;
            gsis.push(SecondaryIndexDef {
                index_id: 0,
                name: g.index_name,
                kind: IndexKind::Global,
                pk_attr: gpk,
                sk_attr: gsk,
                projection: parse_projection(g.projection),
            });
        }

        let schema = self.coordinator.create_table(TableSchema {
            table_pk: 0,
            table_uuid: String::new(),
            table_name: req.table_name,
            tenant_uuid: tenant_uuid.to_string(),
            pk_attr,
            sk_attr,
            attribute_types,
            lsis,
            gsis,
            ttl: None,
            created_at_unix_ms: 0,
        })?;

        Ok(json!({
            "TableDescription": render_table_description(&schema)
        }))
    }

    fn op_delete_table(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?;
        let deleted = self.coordinator.delete_table(tenant_uuid, table_name)?;
        let mut desc = render_table_description(&deleted);
        if let Some(obj) = desc.as_object_mut() {
            obj.insert("TableStatus".to_string(), json!("DELETING"));
        }
        Ok(json!({ "TableDescription": desc }))
    }

    fn op_describe_table(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?;
        let schema = self.coordinator.describe_table(tenant_uuid, table_name)?;
        Ok(json!({ "Table": render_table_description(&schema) }))
    }

    fn op_list_tables(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let exclusive_start = payload
            .get("ExclusiveStartTableName")
            .and_then(Value::as_str);
        let limit = payload
            .get("Limit")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        let mut names = self.coordinator.list_tables(tenant_uuid);
        if let Some(start) = exclusive_start {
            names.retain(|n| n.as_str() > start);
        }
        let mut last_evaluated = None;
        if let Some(lim) = limit {
            if names.len() > lim {
                names.truncate(lim);
                last_evaluated = names.last().cloned();
            }
        }
        let mut out = json!({ "TableNames": names });
        if let Some(last) = last_evaluated {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("LastEvaluatedTableName".to_string(), json!(last));
            }
        }
        Ok(out)
    }

    async fn op_put_item(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?.to_string();
        let item: Item = parse_required_field(&payload, "Item")?;
        let condition = optional_str(&payload, "ConditionExpression");
        let return_values = optional_str(&payload, "ReturnValues");
        let expr_ctx = parse_expr_ctx(&payload)?;

        let old = self
            .coordinator
            .put_item(
                tenant_uuid,
                PutItemParams {
                    table_ref: table_name,
                    item,
                    condition_expression: condition,
                    expr_ctx,
                },
            )
            .await?;

        let mut out = serde_json::Map::new();
        if return_values.as_deref() == Some("ALL_OLD") {
            if let Some(old_item) = old {
                out.insert(
                    "Attributes".to_string(),
                    serde_json::to_value(old_item).map_err(|e| WideColumnError::Internal {
                        detail: e.to_string(),
                    })?,
                );
            }
        }
        Ok(Value::Object(out))
    }

    async fn op_get_item(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?.to_string();
        let key: Item = parse_required_field(&payload, "Key")?;
        let projection = optional_str(&payload, "ProjectionExpression");
        let expr_ctx = parse_expr_ctx(&payload)?;

        let item = self
            .coordinator
            .get_item(
                tenant_uuid,
                GetItemParams {
                    table_ref: table_name,
                    key,
                    projection_expression: projection,
                    expr_ctx,
                },
            )
            .await?;

        let mut out = serde_json::Map::new();
        if let Some(it) = item {
            out.insert(
                "Item".to_string(),
                serde_json::to_value(it).map_err(|e| WideColumnError::Internal {
                    detail: e.to_string(),
                })?,
            );
        }
        Ok(Value::Object(out))
    }

    async fn op_update_item(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?.to_string();
        let key: Item = parse_required_field(&payload, "Key")?;
        let update_expression = required_str(&payload, "UpdateExpression")?.to_string();
        let condition = optional_str(&payload, "ConditionExpression");
        let return_values = optional_str(&payload, "ReturnValues");
        let expr_ctx = parse_expr_ctx(&payload)?;

        let updated = self
            .coordinator
            .update_item(
                tenant_uuid,
                UpdateItemParams {
                    table_ref: table_name,
                    key,
                    update_expression,
                    condition_expression: condition,
                    expr_ctx,
                },
            )
            .await?;

        let mut out = serde_json::Map::new();
        if matches!(
            return_values.as_deref(),
            Some("ALL_NEW") | Some("UPDATED_NEW")
        ) {
            out.insert(
                "Attributes".to_string(),
                serde_json::to_value(updated).map_err(|e| WideColumnError::Internal {
                    detail: e.to_string(),
                })?,
            );
        }
        Ok(Value::Object(out))
    }

    async fn op_delete_item(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?.to_string();
        let key: Item = parse_required_field(&payload, "Key")?;
        let condition = optional_str(&payload, "ConditionExpression");
        let return_values = optional_str(&payload, "ReturnValues");
        let expr_ctx = parse_expr_ctx(&payload)?;

        let old = self
            .coordinator
            .delete_item(
                tenant_uuid,
                DeleteItemParams {
                    table_ref: table_name,
                    key,
                    condition_expression: condition,
                    expr_ctx,
                },
            )
            .await?;

        let mut out = serde_json::Map::new();
        if return_values.as_deref() == Some("ALL_OLD") {
            if let Some(old_item) = old {
                out.insert(
                    "Attributes".to_string(),
                    serde_json::to_value(old_item).map_err(|e| WideColumnError::Internal {
                        detail: e.to_string(),
                    })?,
                );
            }
        }
        Ok(Value::Object(out))
    }

    async fn op_query(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?.to_string();
        let index_name = optional_str(&payload, "IndexName");
        let key_condition = required_str(&payload, "KeyConditionExpression")?.to_string();
        let filter = optional_str(&payload, "FilterExpression");
        let projection = optional_str(&payload, "ProjectionExpression");
        let scan_index_forward = payload
            .get("ScanIndexForward")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let limit = payload
            .get("Limit")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());
        let expr_ctx = parse_expr_ctx(&payload)?;
        let exclusive_start_key = self.decode_exclusive_start_key(
            tenant_uuid,
            &table_name,
            payload.get("ExclusiveStartKey"),
        )?;

        let page = self
            .coordinator
            .query(
                tenant_uuid,
                QueryParams {
                    table_ref: table_name,
                    index_name,
                    key_condition_expression: key_condition,
                    filter_expression: filter,
                    projection_expression: projection,
                    expr_ctx,
                    scan_index_forward,
                    limit,
                    exclusive_start_key,
                },
            )
            .await?;

        render_query_page(&page)
    }

    async fn op_scan(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?.to_string();
        let index_name = optional_str(&payload, "IndexName");
        let filter = optional_str(&payload, "FilterExpression");
        let projection = optional_str(&payload, "ProjectionExpression");
        let limit = payload
            .get("Limit")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());
        let expr_ctx = parse_expr_ctx(&payload)?;
        let exclusive_start_key = self.decode_exclusive_start_key(
            tenant_uuid,
            &table_name,
            payload.get("ExclusiveStartKey"),
        )?;

        let page = self
            .coordinator
            .scan(
                tenant_uuid,
                ScanParams {
                    table_ref: table_name,
                    index_name,
                    filter_expression: filter,
                    projection_expression: projection,
                    expr_ctx,
                    limit,
                    exclusive_start_key,
                },
            )
            .await?;

        render_query_page(&page)
    }

    async fn op_batch_get_item(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let req_items = payload
            .get("RequestItems")
            .and_then(Value::as_object)
            .ok_or_else(|| WideColumnError::Validation {
                message: "BatchGetItem missing RequestItems object".to_string(),
            })?;

        let mut reqs = Vec::with_capacity(req_items.len());
        for (table_name, spec) in req_items {
            let keys: Vec<Item> = parse_required_field(spec, "Keys")?;
            let projection = optional_str(spec, "ProjectionExpression");
            let ctx = parse_expr_ctx(spec)?;
            reqs.push((table_name.clone(), keys, projection, ctx));
        }

        let results = self.coordinator.batch_get_item(tenant_uuid, reqs).await?;
        let mut responses = serde_json::Map::new();
        for (tbl, items) in results {
            responses.insert(
                tbl,
                serde_json::to_value(items).map_err(|e| WideColumnError::Internal {
                    detail: e.to_string(),
                })?,
            );
        }
        Ok(json!({
            "Responses": Value::Object(responses),
            "UnprocessedKeys": {}
        }))
    }

    async fn op_batch_write_item(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let req_items = payload
            .get("RequestItems")
            .and_then(Value::as_object)
            .ok_or_else(|| WideColumnError::Validation {
                message: "BatchWriteItem missing RequestItems object".to_string(),
            })?;

        let mut reqs = Vec::with_capacity(req_items.len());
        for (table_name, arr_val) in req_items {
            let arr = arr_val
                .as_array()
                .ok_or_else(|| WideColumnError::Validation {
                    message: format!("BatchWriteItem table {table_name:?} value must be an array"),
                })?;
            let mut ops = Vec::with_capacity(arr.len());
            for entry in arr {
                if let Some(put) = entry.get("PutRequest") {
                    let item: Item = parse_required_field(put, "Item")?;
                    ops.push(BatchWriteOp::Put(item));
                } else if let Some(del) = entry.get("DeleteRequest") {
                    let key: Item = parse_required_field(del, "Key")?;
                    ops.push(BatchWriteOp::Delete(key));
                } else {
                    return Err(WideColumnError::Validation {
                        message: "BatchWriteItem entry requires PutRequest or DeleteRequest"
                            .to_string(),
                    });
                }
            }
            reqs.push((table_name.clone(), ops));
        }

        self.coordinator.batch_write_item(tenant_uuid, reqs).await?;
        Ok(json!({ "UnprocessedItems": {} }))
    }

    async fn op_transact_write_items(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let token = optional_str(&payload, "ClientRequestToken");
        let arr = payload
            .get("TransactItems")
            .and_then(Value::as_array)
            .ok_or_else(|| WideColumnError::Validation {
                message: "TransactWriteItems missing TransactItems array".to_string(),
            })?;

        let mut ops = Vec::with_capacity(arr.len());
        for entry in arr {
            if let Some(cc) = entry.get("ConditionCheck") {
                ops.push(TransactOp::ConditionCheck {
                    table_ref: required_str(cc, "TableName")?.to_string(),
                    key: parse_required_field(cc, "Key")?,
                    condition_expression: required_str(cc, "ConditionExpression")?.to_string(),
                    expr_ctx: parse_expr_ctx(cc)?,
                });
            } else if let Some(p) = entry.get("Put") {
                ops.push(TransactOp::Put {
                    table_ref: required_str(p, "TableName")?.to_string(),
                    item: parse_required_field(p, "Item")?,
                    condition_expression: optional_str(p, "ConditionExpression"),
                    expr_ctx: parse_expr_ctx(p)?,
                });
            } else if let Some(u) = entry.get("Update") {
                ops.push(TransactOp::Update {
                    table_ref: required_str(u, "TableName")?.to_string(),
                    key: parse_required_field(u, "Key")?,
                    update_expression: required_str(u, "UpdateExpression")?.to_string(),
                    condition_expression: optional_str(u, "ConditionExpression"),
                    expr_ctx: parse_expr_ctx(u)?,
                });
            } else if let Some(d) = entry.get("Delete") {
                ops.push(TransactOp::Delete {
                    table_ref: required_str(d, "TableName")?.to_string(),
                    key: parse_required_field(d, "Key")?,
                    condition_expression: optional_str(d, "ConditionExpression"),
                    expr_ctx: parse_expr_ctx(d)?,
                });
            } else {
                return Err(WideColumnError::Validation {
                    message:
                        "TransactItems element must contain ConditionCheck, Put, Update, or Delete"
                            .to_string(),
                });
            }
        }

        self.coordinator
            .transact_write_items(tenant_uuid, token.as_deref(), ops)
            .await?;
        Ok(json!({}))
    }

    async fn op_transact_get_items(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let arr = payload
            .get("TransactItems")
            .and_then(Value::as_array)
            .ok_or_else(|| WideColumnError::Validation {
                message: "TransactGetItems missing TransactItems array".to_string(),
            })?;

        let mut ops = Vec::with_capacity(arr.len());
        for entry in arr {
            let get = entry
                .get("Get")
                .ok_or_else(|| WideColumnError::Validation {
                    message: "TransactGetItems element missing Get object".to_string(),
                })?;
            ops.push(TransactGetOp {
                table_ref: required_str(get, "TableName")?.to_string(),
                key: parse_required_field(get, "Key")?,
                projection_expression: optional_str(get, "ProjectionExpression"),
                expr_ctx: parse_expr_ctx(get)?,
            });
        }

        let items = self
            .coordinator
            .transact_get_items(tenant_uuid, ops)
            .await?;
        let mut responses = Vec::with_capacity(items.len());
        for opt_item in items {
            match opt_item {
                Some(it) => responses.push(json!({
                    "Item": serde_json::to_value(it).map_err(|e| WideColumnError::Internal {
                        detail: e.to_string(),
                    })?
                })),
                None => responses.push(json!({})),
            }
        }
        Ok(json!({ "Responses": responses }))
    }

    fn op_update_time_to_live(&self, tenant_uuid: &str, payload: Value) -> Result<Value> {
        let table_name = required_str(&payload, "TableName")?;
        let spec =
            payload
                .get("TimeToLiveSpecification")
                .ok_or_else(|| WideColumnError::Validation {
                    message: "UpdateTimeToLive missing TimeToLiveSpecification".to_string(),
                })?;
        let enabled = spec
            .get("Enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| WideColumnError::Validation {
                message: "TimeToLiveSpecification missing boolean Enabled".to_string(),
            })?;
        let attribute_name = required_str(spec, "AttributeName")?.to_string();

        let ttl = self.coordinator.update_time_to_live(
            tenant_uuid,
            table_name,
            TtlConfig {
                enabled,
                attribute_name,
            },
        )?;
        Ok(json!({
            "TimeToLiveSpecification": {
                "Enabled": ttl.enabled,
                "AttributeName": ttl.attribute_name,
            }
        }))
    }

    fn decode_exclusive_start_key(
        &self,
        tenant_uuid: &str,
        table_name: &str,
        raw: Option<&Value>,
    ) -> Result<Option<Vec<u8>>> {
        let Some(v) = raw else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        let item: Item =
            serde_json::from_value(v.clone()).map_err(|e| WideColumnError::Validation {
                message: format!("invalid ExclusiveStartKey: {e}"),
            })?;
        let table = self.coordinator.describe_table(tenant_uuid, table_name)?;
        let (pk, sk) = table.extract_primary_keys(&item)?;
        let encoded = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
        Ok(Some(encoded))
    }
}

// ---------------------------------------------------------------------------
// Wire JSON helpers
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateTableWire {
    #[serde(rename = "TableName")]
    table_name: String,
    #[serde(rename = "KeySchema")]
    key_schema: Vec<KeySchemaWire>,
    #[serde(rename = "AttributeDefinitions", default)]
    attribute_definitions: Vec<AttrDefWire>,
    #[serde(rename = "LocalSecondaryIndexes")]
    local_secondary_indexes: Option<Vec<SecondaryIndexWire>>,
    #[serde(rename = "GlobalSecondaryIndexes")]
    global_secondary_indexes: Option<Vec<SecondaryIndexWire>>,
}

#[derive(Deserialize, Serialize)]
struct KeySchemaWire {
    #[serde(rename = "AttributeName")]
    attribute_name: String,
    #[serde(rename = "KeyType")]
    key_type: String,
}

#[derive(Deserialize, Serialize)]
struct AttrDefWire {
    #[serde(rename = "AttributeName")]
    attribute_name: String,
    #[serde(rename = "AttributeType")]
    attribute_type: String,
}

#[derive(Deserialize)]
struct SecondaryIndexWire {
    #[serde(rename = "IndexName")]
    index_name: String,
    #[serde(rename = "KeySchema")]
    key_schema: Vec<KeySchemaWire>,
    #[serde(rename = "Projection")]
    projection: Option<ProjectionWire>,
}

#[derive(Deserialize)]
struct ProjectionWire {
    #[serde(rename = "ProjectionType")]
    projection_type: String,
    #[serde(rename = "NonKeyAttributes")]
    non_key_attributes: Option<Vec<String>>,
}

fn parse_key_schema(schema: &[KeySchemaWire]) -> Result<(String, Option<String>)> {
    let mut hash = None;
    let mut range = None;
    for elem in schema {
        match elem.key_type.as_str() {
            "HASH" => hash = Some(elem.attribute_name.clone()),
            "RANGE" => range = Some(elem.attribute_name.clone()),
            other => {
                return Err(WideColumnError::Validation {
                    message: format!("invalid KeyType {other:?}; expected HASH or RANGE"),
                });
            }
        }
    }
    let pk = hash.ok_or_else(|| WideColumnError::Validation {
        message: "KeySchema must include a HASH partition key".to_string(),
    })?;
    Ok((pk, range))
}

fn parse_projection(proj: Option<ProjectionWire>) -> IndexProjection {
    match proj {
        None => IndexProjection::All,
        Some(p) => match p.projection_type.as_str() {
            "KEYS_ONLY" => IndexProjection::KeysOnly,
            "INCLUDE" => IndexProjection::Include(p.non_key_attributes.unwrap_or_default()),
            _ => IndexProjection::All,
        },
    }
}

fn render_table_description(schema: &TableSchema) -> Value {
    let mut key_schema = vec![json!({
        "AttributeName": schema.pk_attr,
        "KeyType": "HASH"
    })];
    if let Some(ref sk) = schema.sk_attr {
        key_schema.push(json!({
            "AttributeName": sk,
            "KeyType": "RANGE"
        }));
    }
    let attr_defs: Vec<Value> = schema
        .attribute_types
        .iter()
        .map(|(name, ty)| {
            let t = match ty {
                ScalarType::S => "S",
                ScalarType::N => "N",
                ScalarType::B => "B",
            };
            json!({ "AttributeName": name, "AttributeType": t })
        })
        .collect();

    let render_idx = |idx: &SecondaryIndexDef| {
        let mut ks = vec![json!({ "AttributeName": idx.pk_attr, "KeyType": "HASH" })];
        if let Some(ref sk) = idx.sk_attr {
            ks.push(json!({ "AttributeName": sk, "KeyType": "RANGE" }));
        }
        let proj = match &idx.projection {
            IndexProjection::All => json!({ "ProjectionType": "ALL" }),
            IndexProjection::KeysOnly => json!({ "ProjectionType": "KEYS_ONLY" }),
            IndexProjection::Include(attrs) => json!({
                "ProjectionType": "INCLUDE",
                "NonKeyAttributes": attrs
            }),
        };
        json!({
            "IndexName": idx.name,
            "KeySchema": ks,
            "Projection": proj,
            "IndexStatus": "ACTIVE"
        })
    };

    let mut desc = json!({
        "TableName": schema.table_name,
        "TableId": schema.table_uuid,
        "TableArn": format!("arn:nest:dynamodb:us-east-1:{}:table/{}", schema.tenant_uuid, schema.table_name),
        "TableStatus": "ACTIVE",
        "KeySchema": key_schema,
        "AttributeDefinitions": attr_defs,
        "CreationDateTime": (schema.created_at_unix_ms as f64) / 1000.0,
    });
    if let Some(obj) = desc.as_object_mut() {
        if !schema.lsis.is_empty() {
            obj.insert(
                "LocalSecondaryIndexes".to_string(),
                Value::Array(schema.lsis.iter().map(render_idx).collect()),
            );
        }
        if !schema.gsis.is_empty() {
            obj.insert(
                "GlobalSecondaryIndexes".to_string(),
                Value::Array(schema.gsis.iter().map(render_idx).collect()),
            );
        }
    }
    desc
}

fn render_query_page(page: &crate::transactions::QueryPage) -> Result<Value> {
    let items_json = serde_json::to_value(&page.items).map_err(|e| WideColumnError::Internal {
        detail: e.to_string(),
    })?;
    let mut out = json!({
        "Items": items_json,
        "Count": page.items.len(),
        "ScannedCount": page.scanned_count,
    });
    if let Some(ref last_key) = page.last_evaluated_item_key {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "LastEvaluatedKey".to_string(),
                serde_json::to_value(last_key).map_err(|e| WideColumnError::Internal {
                    detail: e.to_string(),
                })?,
            );
        }
    }
    Ok(out)
}

fn required_str<'a>(val: &'a Value, field: &str) -> Result<&'a str> {
    val.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| WideColumnError::Validation {
            message: format!("missing required string field {field:?}"),
        })
}

fn optional_str(val: &Value, field: &str) -> Option<String> {
    val.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn parse_required_field<T: for<'de> Deserialize<'de>>(val: &Value, field: &str) -> Result<T> {
    let sub = val.get(field).ok_or_else(|| WideColumnError::Validation {
        message: format!("missing required field {field:?}"),
    })?;
    serde_json::from_value(sub.clone()).map_err(|e| WideColumnError::Validation {
        message: format!("invalid field {field:?}: {e}"),
    })
}

fn parse_expr_ctx(val: &Value) -> Result<ExpressionContext> {
    let names: BTreeMap<String, String> = match val.get("ExpressionAttributeNames") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).map_err(|e| WideColumnError::Validation {
                message: format!("invalid ExpressionAttributeNames: {e}"),
            })?
        }
        _ => BTreeMap::new(),
    };
    let values: BTreeMap<String, AttrValue> = match val.get("ExpressionAttributeValues") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).map_err(|e| WideColumnError::Validation {
                message: format!("invalid ExpressionAttributeValues: {e}"),
            })?
        }
        _ => BTreeMap::new(),
    };
    Ok(ExpressionContext::new(names, values))
}

fn build_error_response(err: &WideColumnError, request_id: &str) -> Response<Full<Bytes>> {
    let (status, body) = err.to_dynamodb_json();
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, DYNAMODB_CONTENT_TYPE)
        .header("x-amzn-requestid", request_id)
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

// ---------------------------------------------------------------------------
// Clean-Room AWS SigV4 (DynamoDB) Signer & Constant-Time Verifier (aws-lc-rs)
// ---------------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(digest::digest(&SHA256, data).as_ref())
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&k, msg);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn derive_signing_key(secret: &str, date_stamp: &str, region: &str, service: &str) -> [u8; 32] {
    let mut k_secret = Vec::with_capacity(4 + secret.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret.as_bytes());
    let k_date = hmac_sha256(&k_secret, date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

fn build_canonical_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    signed_headers: &[String],
    body_sha256: &str,
) -> Result<String> {
    let path = if uri.path().is_empty() {
        "/"
    } else {
        uri.path()
    };

    let mut hdr_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in headers {
        let lower = k.as_str().to_ascii_lowercase();
        let val = v
            .to_str()
            .map_err(|_| WideColumnError::Unauthenticated {
                message: "non-UTF8 header in SigV4 request".to_string(),
            })?
            .trim()
            .to_string();
        hdr_map.entry(lower).or_default().push(val);
    }

    let mut canonical_headers = String::new();
    for name in signed_headers {
        let vals = hdr_map
            .get(name)
            .ok_or_else(|| WideColumnError::Unauthenticated {
                message: format!("signed header {name:?} missing from request"),
            })?;
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(&vals.join(","));
        canonical_headers.push('\n');
    }

    let signed_str = signed_headers.join(";");
    Ok(format!(
        "{}\n{}\n\n{}\n{}\n{}",
        method.as_str(),
        path,
        canonical_headers,
        signed_str,
        body_sha256
    ))
}

/// Computes an AWS SigV4 `Authorization` header value for a DynamoDB HTTP/JSON request.
#[allow(clippy::too_many_arguments)]
pub fn sign_dynamodb_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    signed_headers: &[String],
    body: &[u8],
    access_key_id: &str,
    secret_access_key: &str,
    amz_date: &str,
    region: &str,
) -> Result<String> {
    if amz_date.len() < 8 {
        return Err(WideColumnError::Validation {
            message: "x-amz-date must start with YYYYMMDD".to_string(),
        });
    }
    let date_stamp = &amz_date[..8];
    let body_hash = sha256_hex(body);
    let canonical = build_canonical_request(method, uri, headers, signed_headers, &body_hash)?;
    let scope = format!("{date_stamp}/{region}/dynamodb/aws4_request");
    let string_to_sign = format!(
        "{AWS4_ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let signing_key = derive_signing_key(secret_access_key, date_stamp, region, "dynamodb");
    let sig_hex = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    Ok(format!(
        "{AWS4_ALGORITHM} Credential={access_key_id}/{scope}, SignedHeaders={}, Signature={sig_hex}",
        signed_headers.join(";")
    ))
}

/// Verifies an incoming DynamoDB HTTP/JSON request's SigV4 signature using constant-time
/// `aws_lc_rs::constant_time::verify_slices_are_equal`.
pub fn verify_sigv4_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
    creds: &DynamoDbCredentialStore,
) -> Result<DynamoDbCredential> {
    let auth_raw = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| WideColumnError::Unauthenticated {
            message: "missing Authorization header".to_string(),
        })?;
    let rest = auth_raw
        .strip_prefix(AWS4_ALGORITHM)
        .ok_or_else(|| WideColumnError::Unauthenticated {
            message: "unsupported Authorization algorithm; expected AWS4-HMAC-SHA256".to_string(),
        })?
        .trim();

    let mut credential = None;
    let mut signed_headers = None;
    let mut signature_hex = None;
    for part in rest.split(',') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("Credential=") {
            credential = Some(v.trim());
        } else if let Some(v) = p.strip_prefix("SignedHeaders=") {
            signed_headers = Some(v.trim());
        } else if let Some(v) = p.strip_prefix("Signature=") {
            signature_hex = Some(v.trim().to_ascii_lowercase());
        }
    }

    let cred_str = credential.ok_or_else(|| WideColumnError::Unauthenticated {
        message: "missing Credential in Authorization header".to_string(),
    })?;
    let sh_str = signed_headers.ok_or_else(|| WideColumnError::Unauthenticated {
        message: "missing SignedHeaders in Authorization header".to_string(),
    })?;
    let provided_sig_hex = signature_hex.ok_or_else(|| WideColumnError::Unauthenticated {
        message: "missing Signature in Authorization header".to_string(),
    })?;

    let parts: Vec<&str> = cred_str.split('/').collect();
    if parts.len() != 5 || parts[3] != "dynamodb" || parts[4] != "aws4_request" {
        return Err(WideColumnError::Unauthenticated {
            message: "invalid DynamoDB SigV4 credential scope".to_string(),
        });
    }
    let access_key_id = parts[0];
    let date_stamp = parts[1];
    let region = parts[2];

    let cred = creds
        .resolve(access_key_id)
        .ok_or_else(|| WideColumnError::Unauthenticated {
            message: "unknown access key ID".to_string(),
        })?;

    if let Some(ref expected_tok) = cred.session_token {
        let actual_tok = headers
            .get("x-amz-security-token")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| WideColumnError::Unauthenticated {
                message: "missing X-Amz-Security-Token header".to_string(),
            })?;
        verify_slices_are_equal(expected_tok.as_bytes(), actual_tok.as_bytes()).map_err(|_| {
            WideColumnError::Unauthenticated {
                message: "session token mismatch".to_string(),
            }
        })?;
    }

    let amz_date = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| WideColumnError::Unauthenticated {
            message: "missing X-Amz-Date header".to_string(),
        })?;

    let signed_list: Vec<String> = sh_str
        .split(';')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if signed_list.is_empty() {
        return Err(WideColumnError::Unauthenticated {
            message: "empty SignedHeaders".to_string(),
        });
    }

    let body_hash = sha256_hex(body);
    let canonical = build_canonical_request(method, uri, headers, &signed_list, &body_hash)?;
    let scope = format!("{date_stamp}/{region}/dynamodb/aws4_request");
    let string_to_sign = format!(
        "{AWS4_ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let signing_key = derive_signing_key(&cred.secret_access_key, date_stamp, region, "dynamodb");
    let expected_sig = hmac_sha256(&signing_key, string_to_sign.as_bytes());
    let provided_sig =
        hex::decode(&provided_sig_hex).map_err(|_| WideColumnError::Unauthenticated {
            message: "malformed hex signature".to_string(),
        })?;

    verify_slices_are_equal(&expected_sig, &provided_sig).map_err(|_| {
        WideColumnError::Unauthenticated {
            message: "SigV4 signature verification failed".to_string(),
        }
    })?;

    Ok(cred)
}

/// Running loopback DynamoDB HTTP/JSON (`DynamoDB_20120810`) server handle for tests.
pub struct DynamoDbTestServer {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl DynamoDbTestServer {
    /// Returns the bound loopback socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns the HTTP endpoint URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Gracefully shuts down the background HTTP server task.
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for DynamoDbTestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Starts a real loopback HTTP/1.1 server dispatching `DynamoDB_20120810` requests via `handler`.
pub async fn start_dynamodb_server(
    bind_addr: SocketAddr,
    handler: DynamoDbJsonHandler,
) -> Result<DynamoDbTestServer> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| WideColumnError::Storage {
            detail: format!("bind DynamoDB server on {bind_addr}: {e}"),
        })?;
    let addr = listener
        .local_addr()
        .map_err(|e| WideColumnError::Storage {
            detail: format!("read bound addr: {e}"),
        })?;
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _peer)) = accepted else {
                        break;
                    };
                    let io = TokioIo::new(stream);
                    let h = handler.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let h = h.clone();
                            async move {
                                Ok::<_, std::convert::Infallible>(h.handle_http(req).await)
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    Ok(DynamoDbTestServer {
        addr,
        shutdown_tx: Some(shutdown_tx),
    })
}

/// Helper building a signed `HeaderMap` for a DynamoDB JSON wire request.
#[allow(clippy::too_many_arguments)]
pub fn build_signed_dynamodb_headers(
    host: &str,
    target_op: &str,
    body: &[u8],
    access_key_id: &str,
    secret_access_key: &str,
    session_token: Option<&str>,
    amz_date: &str,
    region: &str,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let target = format!("{DYNAMODB_TARGET_PREFIX}{target_op}");
    headers.insert(
        http::header::HOST,
        HeaderValue::from_str(host).map_err(|e| WideColumnError::Validation {
            message: format!("invalid host header: {e}"),
        })?,
    );
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static(DYNAMODB_CONTENT_TYPE),
    );
    headers.insert(
        "x-amz-date",
        HeaderValue::from_str(amz_date).map_err(|e| WideColumnError::Validation {
            message: format!("invalid x-amz-date: {e}"),
        })?,
    );
    headers.insert(
        "x-amz-target",
        HeaderValue::from_str(&target).map_err(|e| WideColumnError::Validation {
            message: format!("invalid x-amz-target: {e}"),
        })?,
    );
    let mut signed = vec![
        "content-type".to_string(),
        "host".to_string(),
        "x-amz-date".to_string(),
        "x-amz-target".to_string(),
    ];
    if let Some(tok) = session_token {
        headers.insert(
            "x-amz-security-token",
            HeaderValue::from_str(tok).map_err(|e| WideColumnError::Validation {
                message: format!("invalid session token header: {e}"),
            })?,
        );
        signed.push("x-amz-security-token".to_string());
    }
    signed.sort();

    let uri: Uri = "/".parse().map_err(|e| WideColumnError::Internal {
        detail: format!("parse root uri: {e}"),
    })?;
    let auth = sign_dynamodb_request(
        &Method::POST,
        &uri,
        &headers,
        &signed,
        body,
        access_key_id,
        secret_access_key,
        amz_date,
        region,
    )?;
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_str(&auth).map_err(|e| WideColumnError::Internal {
            detail: format!("invalid Authorization header: {e}"),
        })?,
    );
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ShardEngineConfig, WideColumnShardEngine};
    use nest_gating::{FlagProvider, TierProvider};
    use object_store::memory::InMemory;
    use object_store::ObjectStore;
    use std::time::Duration;

    struct AlwaysOnFlag;
    impl FlagProvider for AlwaysOnFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
    }
    struct FreeTier;
    impl TierProvider for FreeTier {
        fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
            Ok("free".into())
        }
    }

    async fn test_handler() -> (DynamoDbJsonHandler, String, String) {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut cfg = ShardEngineConfig::for_shard(0, "m", "ddb-u");
        cfg.nvme_cache_dir = None;
        cfg.flush_interval = Duration::from_millis(2);
        let eng = Arc::new(
            WideColumnShardEngine::open_with_store(cfg, store)
                .await
                .expect("eng"),
        );
        let coord = Arc::new(OccTransactionCoordinator::new(vec![eng]).expect("coord"));
        let creds = Arc::new(DynamoDbCredentialStore::new());
        let ak = "AKIAUNIT1";
        let sk = "secret-unit-1";
        creds.insert(DynamoDbCredential {
            access_key_id: ak.into(),
            secret_access_key: sk.into(),
            session_token: None,
            tenant_uuid: "ten-ddb-unit".into(),
        });
        let gate = Arc::new(Gate::new(AlwaysOnFlag, FreeTier));
        (
            DynamoDbJsonHandler::new(coord, creds, gate, "nest"),
            ak.into(),
            sk.into(),
        )
    }

    #[tokio::test]
    async fn dynamodb_handler_validates_method_sigv4_targets_and_pagination() {
        let (h, ak, sk) = test_handler().await;
        let uri: Uri = "/".parse().expect("uri");

        // Non-POST rejected.
        assert!(h
            .dispatch_raw(&Method::GET, &uri, &HeaderMap::new(), b"{}")
            .await
            .is_err());

        // Missing Authorization rejected.
        assert!(h
            .dispatch_raw(&Method::POST, &uri, &HeaderMap::new(), b"{}")
            .await
            .is_err());

        // Malformed Authorization header variants rejected.
        for bad_auth in [
            "Basic abc",
            "AWS4-HMAC-SHA256 SignedHeaders=host, Signature=00",
            "AWS4-HMAC-SHA256 Credential=bad/scope, SignedHeaders=host, Signature=00",
            "AWS4-HMAC-SHA256 Credential=UNKNOWN/20261224/us-east-1/dynamodb/aws4_request, SignedHeaders=host, Signature=00",
            "AWS4-HMAC-SHA256 Credential=AKIAUNIT1/20261224/us-east-1/dynamodb/aws4_request, SignedHeaders=host, Signature=zzzz",
        ] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(http::header::HOST, HeaderValue::from_static("127.0.0.1"));
            hdrs.insert("x-amz-date", HeaderValue::from_static("20261224T120000Z"));
            hdrs.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(bad_auth).expect("hdr"),
            );
            assert!(h.dispatch_raw(&Method::POST, &uri, &hdrs, b"{}").await.is_err());
        }

        // Unsupported X-Amz-Target rejected.
        let hdrs = build_signed_dynamodb_headers(
            "127.0.0.1",
            "UnknownOperation",
            b"{}",
            &ak,
            &sk,
            None,
            "20261224T120000Z",
            "us-east-1",
        )
        .expect("hdrs");
        assert!(h
            .dispatch_raw(&Method::POST, &uri, &hdrs, b"{}")
            .await
            .is_err());

        // Create 3 tables with KEYS_ONLY & INCLUDE projections and paginate ListTables.
        for (name, proj) in [
            ("alpha", json!({"ProjectionType": "KEYS_ONLY"})),
            (
                "beta",
                json!({"ProjectionType": "INCLUDE", "NonKeyAttributes": ["extra"]}),
            ),
            ("gamma", json!({"ProjectionType": "ALL"})),
        ] {
            let body = json!({
                "TableName": name,
                "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
                "AttributeDefinitions": [
                    {"AttributeName": "pk", "AttributeType": "S"},
                    {"AttributeName": "gpk", "AttributeType": "B"}
                ],
                "GlobalSecondaryIndexes": [{
                    "IndexName": "g_idx",
                    "KeySchema": [{"AttributeName": "gpk", "KeyType": "HASH"}],
                    "Projection": proj
                }]
            })
            .to_string();
            let hdrs = build_signed_dynamodb_headers(
                "127.0.0.1",
                "CreateTable",
                body.as_bytes(),
                &ak,
                &sk,
                None,
                "20261224T120000Z",
                "us-east-1",
            )
            .expect("hdrs");
            let res = h
                .dispatch_raw(&Method::POST, &uri, &hdrs, body.as_bytes())
                .await
                .expect("create");
            assert_eq!(res["TableDescription"]["TableName"], name);
        }

        let list_body = json!({"Limit": 2}).to_string();
        let lhdrs = build_signed_dynamodb_headers(
            "127.0.0.1",
            "ListTables",
            list_body.as_bytes(),
            &ak,
            &sk,
            None,
            "20261224T120000Z",
            "us-east-1",
        )
        .expect("hdrs");
        let p1 = h
            .dispatch_raw(&Method::POST, &uri, &lhdrs, list_body.as_bytes())
            .await
            .expect("list p1");
        assert_eq!(p1["TableNames"], json!(["alpha", "beta"]));
        assert_eq!(p1["LastEvaluatedTableName"], "beta");

        let list_body2 = json!({"ExclusiveStartTableName": "beta"}).to_string();
        let lhdrs2 = build_signed_dynamodb_headers(
            "127.0.0.1",
            "ListTables",
            list_body2.as_bytes(),
            &ak,
            &sk,
            None,
            "20261224T120000Z",
            "us-east-1",
        )
        .expect("hdrs");
        let p2 = h
            .dispatch_raw(&Method::POST, &uri, &lhdrs2, list_body2.as_bytes())
            .await
            .expect("list p2");
        assert_eq!(p2["TableNames"], json!(["gamma"]));

        // PutItem ReturnValues: ALL_OLD + BatchWriteItem DeleteRequest + TransactWriteItems Put/Delete.
        for body_val in [
            json!({"TableName": "alpha", "Item": {"pk": {"S": "1"}, "v": {"N": "1"}}}),
            json!({"TableName": "alpha", "Item": {"pk": {"S": "1"}, "v": {"N": "2"}}, "ReturnValues": "ALL_OLD"}),
        ] {
            let b = body_val.to_string();
            let hdrs = build_signed_dynamodb_headers(
                "127.0.0.1",
                "PutItem",
                b.as_bytes(),
                &ak,
                &sk,
                None,
                "20261224T120000Z",
                "us-east-1",
            )
            .expect("hdrs");
            let _ = h
                .dispatch_raw(&Method::POST, &uri, &hdrs, b.as_bytes())
                .await
                .expect("put");
        }

        let tx_body = json!({
            "TransactItems": [
                {"Put": {"TableName": "alpha", "Item": {"pk": {"S": "2"}}}},
                {"Delete": {"TableName": "alpha", "Key": {"pk": {"S": "1"}}}}
            ]
        })
        .to_string();
        let thdrs = build_signed_dynamodb_headers(
            "127.0.0.1",
            "TransactWriteItems",
            tx_body.as_bytes(),
            &ak,
            &sk,
            None,
            "20261224T120000Z",
            "us-east-1",
        )
        .expect("hdrs");
        let _ = h
            .dispatch_raw(&Method::POST, &uri, &thdrs, tx_body.as_bytes())
            .await
            .expect("tx put+del");

        let bw_body = json!({
            "RequestItems": {
                "alpha": [{"DeleteRequest": {"Key": {"pk": {"S": "2"}}}}]
            }
        })
        .to_string();
        let bwhdrs = build_signed_dynamodb_headers(
            "127.0.0.1",
            "BatchWriteItem",
            bw_body.as_bytes(),
            &ak,
            &sk,
            None,
            "20261224T120000Z",
            "us-east-1",
        )
        .expect("hdrs");
        let _ = h
            .dispatch_raw(&Method::POST, &uri, &bwhdrs, bw_body.as_bytes())
            .await
            .expect("batch delete");

        // Wire validation error branches across all DynamoDB handlers.
        for (op, body) in [
            (
                "CreateTable",
                json!({"TableName": "bad1", "KeySchema": [{"AttributeName": "pk", "KeyType": "BOGUS"}]}),
            ),
            (
                "CreateTable",
                json!({"TableName": "bad2", "KeySchema": [{"AttributeName": "sk", "KeyType": "RANGE"}]}),
            ),
            (
                "CreateTable",
                json!({"TableName": "bad3", "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}], "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "Z"}]}),
            ),
            ("BatchWriteItem", json!({"RequestItems": {"alpha": [{}]}})),
            ("BatchWriteItem", json!({})),
            ("BatchGetItem", json!({})),
            ("TransactWriteItems", json!({"TransactItems": [{}]})),
            ("TransactWriteItems", json!({})),
            ("TransactGetItems", json!({"TransactItems": [{}]})),
            ("TransactGetItems", json!({})),
            ("UpdateTimeToLive", json!({"TableName": "alpha"})),
            (
                "UpdateTimeToLive",
                json!({"TableName": "alpha", "TimeToLiveSpecification": {}}),
            ),
            ("GetItem", json!({"TableName": "alpha"})),
        ] {
            let b = body.to_string();
            let hdrs = build_signed_dynamodb_headers(
                "127.0.0.1",
                op,
                b.as_bytes(),
                &ak,
                &sk,
                None,
                "20261224T120000Z",
                "us-east-1",
            )
            .expect("hdrs");
            assert!(
                h.dispatch_raw(&Method::POST, &uri, &hdrs, b.as_bytes())
                    .await
                    .is_err(),
                "expected validation err for {op} {body}"
            );
        }

        // Invalid JSON body + short SigV4 date + missing signed header.
        let bad_json_hdrs = build_signed_dynamodb_headers(
            "127.0.0.1",
            "ListTables",
            b"{bad-json",
            &ak,
            &sk,
            None,
            "20261224T120000Z",
            "us-east-1",
        )
        .expect("hdrs");
        assert!(h
            .dispatch_raw(&Method::POST, &uri, &bad_json_hdrs, b"{bad-json")
            .await
            .is_err());
        assert!(sign_dynamodb_request(
            &Method::POST,
            &uri,
            &HeaderMap::new(),
            &["host".into()],
            b"{}",
            &ak,
            &sk,
            "2026",
            "us-east-1",
        )
        .is_err());
    }
}
