//! 账号运维模块的管理接口分派：重新授权、Team、配置、迁移导入与就绪状态

use std::sync::Arc;

use async_trait::async_trait;
use gateway_admin::ports::fleet::{FleetFailure, FleetGateway, FleetRequest};
use gateway_fleet_kit::{Fault, FleetHost};
use gateway_fleet_reauth::ReauthService;
use gateway_fleet_team::TeamService;
use serde_json::{Map, Value, json};

use crate::{Activation, read_activation};

const MAXIMUM_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAXIMUM_DOCUMENT_NAME_CHARS: usize = 200;
const REAUTH_CONFIG_COLLECTION: &str = "fleet.config";
const REAUTH_CONFIG_KEY: &str = "reauth";
const SECRET_FIELDS: [&str; 3] = ["poolToken", "mailshopRtApiKey", "mailcomKey"];
/// 只入队、由后台循环执行的重新授权请求
const REAUTH_QUEUED_PATHS: [&str; 5] = [
    "api/force-submit",
    "api/free-fallback",
    "api/import",
    "api/import-line",
    "api/submit",
];

#[derive(Clone)]
pub(crate) struct FleetService {
    host: Arc<dyn FleetHost>,
    reauth: Arc<ReauthService>,
    team: Arc<TeamService>,
}

impl FleetService {
    pub(crate) fn new(
        host: Arc<dyn FleetHost>,
        reauth: Arc<ReauthService>,
        team: Arc<TeamService>,
    ) -> Self {
        Self { host, reauth, team }
    }

    async fn load_config(&self) -> Result<(Option<u64>, Map<String, Value>), Fault> {
        let Some(doc) = self
            .host
            .doc_get(REAUTH_CONFIG_COLLECTION, REAUTH_CONFIG_KEY)
            .await?
        else {
            return Ok((None, Map::new()));
        };
        let version = doc.version;
        match doc.value {
            Value::Object(config) => Ok((Some(version), config)),
            _ => {
                tracing::warn!(
                    target: "gateway_fleet",
                    "重新授权配置文档不是对象，已按空配置处理"
                );
                Ok((Some(version), Map::new()))
            }
        }
    }

    async fn config_get(&self) -> Result<Value, Fault> {
        let (_, config) = self.load_config().await?;
        Ok(redact_config(&config))
    }

    async fn config_post(&self, body: &[u8]) -> Result<Value, FleetFailure> {
        let incoming = parse_json(body)?;
        let incoming = incoming
            .as_object()
            .ok_or_else(|| bad_request("重新授权配置必须是 JSON 对象"))?;
        let (version, mut merged) = self.load_config().await.map_err(fault_to_failure)?;
        for (key, value) in incoming {
            if SECRET_FIELDS.contains(&key.as_str()) {
                match value {
                    Value::Null => {}
                    Value::String(text) if text.is_empty() => {}
                    Value::String(_) => {
                        merged.insert(key.clone(), value.clone());
                    }
                    _ => return Err(bad_request("密钥字段必须是字符串")),
                }
            } else {
                let pool_url_valid = value.as_str().is_some_and(|text| {
                    let text = text.trim();
                    text.is_empty() || text.starts_with("http://127.0.0.1:")
                });
                let concurrency_valid = value
                    .as_u64()
                    .is_some_and(|count| (1..=16).contains(&count));
                if key == "poolUrl" && !pool_url_valid {
                    return Err(bad_request(
                        "代理池地址必须是 http://127.0.0.1:<端口> 形式的本机地址",
                    ));
                }
                if key == "concurrency" && !concurrency_valid {
                    return Err(bad_request("并发数必须是 1 到 16 的整数"));
                }
                merged.insert(key.clone(), value.clone());
            }
        }
        let response = redact_config(&merged);
        let stored = Value::Object(merged);
        self.host
            .doc_put(
                REAUTH_CONFIG_COLLECTION,
                REAUTH_CONFIG_KEY,
                stored.clone(),
                version,
            )
            .await
            .map_err(fault_to_failure)?;
        self.reauth.reconfigure(stored).await;
        Ok(response)
    }

    async fn docs_import(&self, body: &[u8]) -> Result<Value, FleetFailure> {
        let payload = parse_json(body)?;
        let documents = payload
            .get("documents")
            .and_then(Value::as_array)
            .ok_or_else(|| bad_request("请求体必须包含 documents 数组"))?;
        let mut entries = Vec::with_capacity(documents.len());
        for item in documents {
            let object = item
                .as_object()
                .ok_or_else(|| bad_request("documents 的每一项必须是对象"))?;
            let collection = object
                .get("collection")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_request("文档缺少 collection"))?;
            let key = object
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_request("文档缺少 key"))?;
            let value = object
                .get("value")
                .cloned()
                .ok_or_else(|| bad_request("文档缺少 value"))?;
            if !allowed_collection(collection) {
                return Err(bad_request("不允许写入该文档集合"));
            }
            if !valid_document_name(collection) {
                return Err(bad_request("文档集合名无效"));
            }
            if key.is_empty() {
                return Err(bad_request("文档 key 不能为空"));
            }
            if !valid_document_name(key) {
                return Err(bad_request("文档 key 无效"));
            }
            if collection == REAUTH_CONFIG_COLLECTION
                && key == REAUTH_CONFIG_KEY
                && !value.is_object()
            {
                return Err(bad_request("重新授权配置必须是 JSON 对象"));
            }
            entries.push((collection.to_owned(), key.to_owned(), value));
        }
        let mut imported = 0_usize;
        let mut reconfigure = false;
        let mut reload_team = false;
        let mut write_failure = None;
        for (collection, key, value) in entries {
            if let Err(error) = self.host.doc_set(&collection, &key, value).await {
                write_failure = Some(fault_to_failure(error));
                break;
            }
            imported = imported.saturating_add(1);
            reconfigure |= collection == REAUTH_CONFIG_COLLECTION && key == REAUTH_CONFIG_KEY;
            reload_team |= collection.starts_with("team.");
        }
        if reload_team {
            self.team.reload().await;
        }
        let reconfigure_result: Result<(), FleetFailure> = if reconfigure {
            match self.load_config().await {
                Ok((_, config)) => {
                    self.reauth.reconfigure(Value::Object(config)).await;
                    Ok(())
                }
                Err(error) => Err(fault_to_failure(error)),
            }
        } else {
            Ok(())
        };
        if let Some(error) = write_failure {
            if reconfigure_result.is_err() {
                tracing::warn!(
                    target: "gateway_fleet",
                    "文档导入失败后重新授权配置重新加载也失败"
                );
            }
            return Err(error);
        }
        reconfigure_result?;
        Ok(json!({"imported": imported}))
    }

    async fn activation_post(&self, body: &[u8]) -> Result<Value, FleetFailure> {
        let payload = parse_json(body)?;
        let object = payload
            .as_object()
            .ok_or_else(|| bad_request("激活开关必须是 JSON 对象"))?;
        let reauth = object
            .get("reauth")
            .and_then(Value::as_bool)
            .ok_or_else(|| bad_request("激活开关的 reauth 必须是布尔值"))?;
        let team = object
            .get("team")
            .and_then(Value::as_bool)
            .ok_or_else(|| bad_request("激活开关的 team 必须是布尔值"))?;
        let activation = Activation { reauth, team }.to_value();
        self.host
            .doc_set("fleet.config", "activation", activation.clone())
            .await
            .map_err(fault_to_failure)?;
        // 后台循环按间隔读取开关，这里叫醒它，打开后提交的任务不用再等一个间隔
        self.reauth.nudge();
        Ok(activation)
    }

    async fn handle_inner(&self, request: FleetRequest) -> Result<Value, FleetFailure> {
        if request.body.len() > MAXIMUM_REQUEST_BYTES {
            return Err(bad_request("请求体过大"));
        }
        let FleetRequest {
            method,
            path,
            query,
            body,
        } = request;
        let path = normalized_path(&path);
        if let Some(rest) = path.strip_prefix("reauth/") {
            // 后台开关关着时队列没有人推进，任务只会一直排队，所以提交时就说明原因
            if method.eq_ignore_ascii_case("POST")
                && REAUTH_QUEUED_PATHS.contains(&rest)
                && !read_activation(self.host.as_ref()).await.reauth
            {
                return Err(FleetFailure {
                    status: 409,
                    message: "重新授权后台处理已关闭，请先在运维设置中开启".to_owned(),
                });
            }
            return self
                .reauth
                .management(&method, rest, &query, body)
                .await
                .map_err(fault_to_failure);
        }
        if let Some(rest) = path.strip_prefix("team/") {
            return self
                .team
                .handle(&method, rest, &query, body)
                .await
                .map_err(fault_to_failure);
        }
        match path.as_str() {
            "config/reauth" => {
                if method.eq_ignore_ascii_case("GET") {
                    self.config_get().await.map_err(fault_to_failure)
                } else if method.eq_ignore_ascii_case("POST") {
                    self.config_post(&body).await
                } else {
                    Err(method_not_allowed())
                }
            }
            "docs/import" => {
                if method.eq_ignore_ascii_case("POST") {
                    self.docs_import(&body).await
                } else {
                    Err(method_not_allowed())
                }
            }
            "activation" => {
                if method.eq_ignore_ascii_case("GET") {
                    let activation = read_activation(self.host.as_ref()).await;
                    Ok(activation.to_value())
                } else if method.eq_ignore_ascii_case("POST") {
                    self.activation_post(&body).await
                } else {
                    Err(method_not_allowed())
                }
            }
            "status" => {
                if method.eq_ignore_ascii_case("GET") {
                    let runtime_ready = self
                        .host
                        .data_dir()
                        .join("runtime")
                        .join("protocol")
                        .join("runner.py")
                        .is_file();
                    let activation = read_activation(self.host.as_ref()).await;
                    Ok(json!({
                        "ready": true,
                        "runtimeReady": runtime_ready,
                        "reauthActive": activation.reauth,
                        "teamActive": activation.team,
                        "breakerTrippedAt": crate::breaker_tripped_at(self.host.as_ref()).await,
                    }))
                } else {
                    Err(method_not_allowed())
                }
            }
            _ => Err(FleetFailure {
                status: 404,
                message: "接口不存在".to_owned(),
            }),
        }
    }
}

#[async_trait]
impl FleetGateway for FleetService {
    async fn handle(&self, request: FleetRequest) -> Result<Value, FleetFailure> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Err(FleetFailure {
                status: 500,
                message: "账号运维后台运行时不可用".to_owned(),
            });
        };
        let service = Arc::new(self.clone());
        match runtime
            .spawn(async move { service.handle_inner(request).await })
            .await
        {
            Ok(result) => result,
            Err(_) => Err(FleetFailure {
                status: 500,
                message: "账号运维请求执行被取消，请稍后重试".to_owned(),
            }),
        }
    }
}

fn normalized_path(path: &str) -> String {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

fn allowed_collection(collection: &str) -> bool {
    collection == "reauth" || collection == "fleet.config" || collection.starts_with("team.")
}

fn valid_document_name(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAXIMUM_DOCUMENT_NAME_CHARS
        && !value.chars().any(char::is_control)
}

fn redact_config(config: &Map<String, Value>) -> Value {
    let mut result = config.clone();
    for field in SECRET_FIELDS {
        let present = result
            .remove(field)
            .is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()));
        result.insert(format!("{field}Set"), Value::Bool(present));
    }
    Value::Object(result)
}

fn parse_json(body: &[u8]) -> Result<Value, FleetFailure> {
    serde_json::from_slice(body).map_err(|_| bad_request("请求体不是有效的 JSON"))
}

fn fault_to_failure(error: Fault) -> FleetFailure {
    FleetFailure {
        status: error
            .http_status
            .filter(|status| (400..=599).contains(status))
            .unwrap_or(400),
        message: error.message,
    }
}

fn bad_request(message: &str) -> FleetFailure {
    FleetFailure {
        status: 400,
        message: message.to_owned(),
    }
}

fn method_not_allowed() -> FleetFailure {
    FleetFailure {
        status: 405,
        message: "请求方法不支持".to_owned(),
    }
}
