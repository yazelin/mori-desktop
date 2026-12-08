//! `RemoteMemoryStore`：把 `MemoryStore` 接到遠端的記憶 HTTP 服務。
//!
//! 記憶只有伺服器那一份，筆電這邊不存。看得到哪些記憶、寫進哪個範圍，全部由
//! 伺服器依裝置金鑰決定，所以這裡**不送**任何範圍欄位（audience、space 之類）。
//!
//! 端點對應：
//!
//! - `read_index` → `POST /recall { limit: 30 }`
//! - `read` → `POST /entity`（`fact-<id>` 帶 `factId`，`entity-<id>` 帶 `entityId`）
//! - `write` → `POST /remember { predicate, objectText }`
//! - `search` → `POST /search { query, limit }`
//! - `delete` → `POST /invalidate { factId }`（伺服器不刪除，只標失效）
//! - `log_episode` → `POST /episode { body }`
//! - `fetch_persona` → `GET /persona`
//!
//! 逾時預設 10 秒。寫入只在連不到或伺服器回「正忙」時重試一次；讀取不重試。
//! 金鑰不進 `Debug`、不進 log；記憶內容也不進 log。

use std::fmt;
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::stream::{self, BoxStream};
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;

use super::{Memory, MemoryEvent, MemoryIndexEntry, MemoryStore, MemoryType};

/// `read_index` 一次取幾筆。
const INDEX_LIMIT: u32 = 30;
/// 伺服器 `/search` 的筆數上限。
const SEARCH_LIMIT_MAX: usize = 100;
/// 索引裡每筆說明最多幾個字。
const DESCRIPTION_CHARS: usize = 60;
/// 錯誤訊息最多留幾個字（伺服器的錯誤說明可能很長）。
const ERROR_MESSAGE_CHARS: usize = 200;
/// 預設逾時。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// 遠端記憶回來的資料一律是這個類型。
pub const REMOTE_FACT_TYPE: &str = "fact";

/// 遠端記憶服務的連線設定。
#[derive(Clone)]
pub struct RemoteMemoryConfig {
    /// 例如 `http://memory.example:8791`。結尾的 `/` 會被去掉。
    pub endpoint: String,
    /// 這台裝置的金鑰（Bearer）。
    pub token: String,
    /// 每個請求的逾時。
    pub timeout: Duration,
}

impl fmt::Debug for RemoteMemoryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteMemoryConfig")
            .field("endpoint", &self.endpoint)
            .field("token", &"<已隱藏>")
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// 遠端記憶服務的錯誤。訊息裡不會有金鑰。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RemoteError {
    /// 連不上、逾時、回應讀到一半斷掉。
    #[error("連不到記憶服務（{0}）")]
    Unreachable(String),
    /// 金鑰不對或沒帶（401）。
    #[error("記憶服務不認得這台裝置的金鑰")]
    Unauthorized,
    /// 伺服器認得金鑰，但這台裝置沒有對應的說話者或沒有這個權限（403）。
    /// 這是設定問題，重試沒用；要顯示給使用者看。
    #[error("記憶服務不讓這台裝置用（{0}）")]
    Forbidden(String),
    /// 伺服器正忙（503），稍後再試。
    #[error("記憶服務正忙")]
    Busy,
    /// 其他非 2xx，或回應格式不對。這類錯誤重試也沒用。
    #[error("記憶服務拒絕請求（{status}）：{message}")]
    Rejected { status: u16, message: String },
}

impl RemoteError {
    /// 這個錯誤代表「現在用不了遠端、該改用本機」：連不到、金鑰不對、
    /// 裝置沒有權限、正忙。`Rejected` 是這一次請求本身的問題，服務還在，不算離線。
    pub fn means_offline(&self) -> bool {
        matches!(
            self,
            Self::Unreachable(_) | Self::Unauthorized | Self::Forbidden(_) | Self::Busy
        )
    }

    /// 寫入可以重試一次的錯誤。
    fn is_retryable_write(&self) -> bool {
        matches!(self, Self::Unreachable(_) | Self::Busy)
    }
}

/// `GET /health` 的回應。
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteHealth {
    pub ok: bool,
    /// 伺服器認得的裝置名。
    #[serde(default)]
    pub device: String,
    /// 這台裝置能不能寫入。
    #[serde(default, rename = "canWrite")]
    pub can_write: bool,
}

/// `GET /persona` 的回應：人設兩份文字。
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct Persona {
    /// `SOUL.md` 的內容。
    #[serde(default)]
    pub soul: String,
    /// `USER.md` 的內容；伺服器不給這台裝置時是空字串。
    #[serde(default)]
    pub user: String,
}

// 人設內容不進 log：Debug 只印長度。
impl fmt::Debug for Persona {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Persona")
            .field("soul_chars", &self.soul.chars().count())
            .field("user_chars", &self.user.chars().count())
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactDto {
    id: String,
    #[serde(default)]
    predicate: Option<String>,
    #[serde(default)]
    object: Option<String>,
    #[serde(default)]
    valid_from: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecallDto {
    #[serde(default)]
    facts: Vec<FactDto>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityDto {
    #[serde(default)]
    fact: Option<FactDto>,
    #[serde(default)]
    entity: Option<EntityInfoDto>,
    #[serde(default)]
    active_facts: Vec<FactDto>,
}

#[derive(Debug, Deserialize)]
struct EntityInfoDto {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchDto {
    #[serde(default)]
    hits: Vec<HitDto>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HitDto {
    kind: String,
    id: String,
    #[serde(default)]
    entity_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

/// 遠端記憶服務的 client，同時實作 [`MemoryStore`]。
pub struct RemoteMemoryStore {
    endpoint: String,
    token: String,
    timeout: Duration,
    http: Client,
}

impl fmt::Debug for RemoteMemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteMemoryStore")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl RemoteMemoryStore {
    pub fn new(cfg: RemoteMemoryConfig) -> Result<Self> {
        let endpoint = cfg.endpoint.trim().trim_end_matches('/').to_string();
        if endpoint.is_empty() {
            return Err(anyhow!("遠端記憶的 endpoint 不能是空的"));
        }
        let token = cfg.token.trim().to_string();
        if token.is_empty() {
            return Err(anyhow!("遠端記憶的金鑰不能是空的"));
        }
        let http = Client::builder()
            .timeout(cfg.timeout)
            .build()
            .map_err(|_| anyhow!("建立 HTTP client 失敗"))?;
        Ok(Self { endpoint, token, timeout: cfg.timeout, http })
    }

    /// 給介面顯示用的位址（不含金鑰）。
    pub fn endpoint_for_display(&self) -> &str {
        &self.endpoint
    }

    /// 送一個請求並把回應轉成 JSON。錯誤一律整理成 [`RemoteError`]，
    /// 不帶 reqwest 的原始訊息（裡面可能有完整網址）。
    async fn request(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value, RemoteError> {
        let url = format!("{}{}", self.endpoint, path);
        let mut req = self.http.request(method, &url).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(transport_error)?;
        let status = resp.status();
        let text = resp.text().await.map_err(transport_error)?;
        if status.is_success() {
            return serde_json::from_str::<Value>(&text).map_err(|_| RemoteError::Rejected {
                status: status.as_u16(),
                message: "回應不是 JSON".into(),
            });
        }
        Err(match status {
            StatusCode::UNAUTHORIZED => RemoteError::Unauthorized,
            StatusCode::FORBIDDEN => RemoteError::Forbidden(error_message(&text)),
            StatusCode::SERVICE_UNAVAILABLE => RemoteError::Busy,
            _ => RemoteError::Rejected {
                status: status.as_u16(),
                message: error_message(&text),
            },
        })
    }

    async fn post<T: serde::de::DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, RemoteError> {
        let v = self.request(Method::POST, path, Some(body)).await?;
        parse(v)
    }

    /// 寫入用：連不到或正忙時重試一次，其他錯誤直接回。
    async fn post_write(&self, path: &str, body: &Value) -> Result<Value, RemoteError> {
        match self.request(Method::POST, path, Some(body)).await {
            Err(e) if e.is_retryable_write() => self.request(Method::POST, path, Some(body)).await,
            other => other,
        }
    }

    /// `GET /health`：確認連得上、金鑰有效。
    pub async fn health(&self) -> Result<RemoteHealth, RemoteError> {
        parse(self.request(Method::GET, "/health", None).await?)
    }

    /// `POST /episode`：記一段對話紀錄。長度由呼叫端先截好。
    pub async fn log_episode(&self, body: &str) -> Result<(), RemoteError> {
        self.post_write("/episode", &json!({ "body": body })).await.map(|_| ())
    }

    /// `GET /persona`：抓人設。
    pub async fn fetch_persona(&self) -> Result<Persona, RemoteError> {
        parse(self.request(Method::GET, "/persona", None).await?)
    }

    async fn recall_recent(&self) -> Result<Vec<FactDto>, RemoteError> {
        let r: RecallDto = self.post("/recall", &json!({ "limit": INDEX_LIMIT })).await?;
        Ok(r.facts)
    }
}

fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RemoteError> {
    serde_json::from_value(v).map_err(|_| RemoteError::Rejected {
        status: 200,
        message: "回應格式不對".into(),
    })
}

fn transport_error(e: reqwest::Error) -> RemoteError {
    let why = if e.is_timeout() {
        "逾時"
    } else if e.is_connect() {
        "連線失敗"
    } else {
        "請求失敗"
    };
    RemoteError::Unreachable(why.into())
}

/// 取出伺服器回的 `{ "error": "..." }`，截短。
fn error_message(text: &str) -> String {
    let msg = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_default();
    truncate_chars(&msg, ERROR_MESSAGE_CHARS)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// `validFrom` 可能是 `YYYY-MM-DD` 或完整 ISO 時間；看不懂就用現在。
fn parse_time(s: Option<&str>) -> DateTime<Utc> {
    let Some(s) = s else { return Utc::now() };
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.with_timezone(&Utc);
    }
    s.get(..10)
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc())
        .unwrap_or_else(Utc::now)
}

fn fact_type() -> MemoryType {
    MemoryType::Other(REMOTE_FACT_TYPE.into())
}

fn fact_to_memory(f: FactDto) -> Memory {
    let at = parse_time(f.valid_from.as_deref());
    let object = f.object.unwrap_or_default();
    Memory {
        id: format!("fact-{}", f.id),
        name: f.predicate.unwrap_or_default(),
        description: truncate_chars(&object, DESCRIPTION_CHARS),
        memory_type: fact_type(),
        created: at,
        last_used: at,
        body: object,
    }
}

#[async_trait]
impl MemoryStore for RemoteMemoryStore {
    async fn read_index(&self) -> Result<Vec<MemoryIndexEntry>> {
        let facts = self.recall_recent().await?;
        Ok(facts
            .into_iter()
            .map(fact_to_memory)
            .map(|m| MemoryIndexEntry {
                id: m.id,
                name: m.name,
                description: m.description,
                memory_type: m.memory_type,
            })
            .collect())
    }

    async fn read(&self, id: &str) -> Result<Option<Memory>> {
        let body = if let Some(fact_id) = id.strip_prefix("fact-").filter(|s| !s.is_empty()) {
            json!({ "factId": fact_id })
        } else if let Some(entity_id) = id.strip_prefix("entity-").filter(|s| !s.is_empty()) {
            json!({ "entityId": entity_id })
        } else {
            return Ok(None);
        };
        let dto: EntityDto = match self.post("/entity", &body).await {
            Ok(d) => d,
            Err(RemoteError::Rejected { status: 404, .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if let Some(f) = dto.fact {
            return Ok(Some(fact_to_memory(f)));
        }
        let Some(entity) = dto.entity else { return Ok(None) };
        let mut lines = Vec::new();
        if let Some(summary) = entity.summary.filter(|s| !s.trim().is_empty()) {
            lines.push(summary);
        }
        for f in dto.active_facts {
            lines.push(format!(
                "- {}：{}",
                f.predicate.unwrap_or_default(),
                f.object.unwrap_or_default()
            ));
        }
        let now = Utc::now();
        let text = lines.join("\n");
        Ok(Some(Memory {
            id: id.to_string(),
            name: entity.name.unwrap_or_default(),
            description: truncate_chars(&text, DESCRIPTION_CHARS),
            memory_type: fact_type(),
            created: now,
            last_used: now,
            body: text,
        }))
    }

    async fn write(&self, memory: Memory) -> Result<()> {
        // 只送述語與內容；主詞與範圍由伺服器依裝置決定。
        let body = json!({ "predicate": memory.name, "objectText": memory.body });
        self.post_write("/remember", &body).await?;
        tracing::info!("memory written via remote memory service");
        Ok(())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Memory>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, SEARCH_LIMIT_MAX);
        let r: SearchDto = self.post("/search", &json!({ "query": query, "limit": limit })).await?;
        let now = Utc::now();
        Ok(r.hits
            .into_iter()
            .map(|h| {
                let id = if h.kind == "fact" {
                    format!("fact-{}", h.id)
                } else if h.kind == "entity" {
                    format!("entity-{}", h.entity_id.as_deref().unwrap_or(&h.id))
                } else {
                    format!("{}-{}", h.kind, h.id)
                };
                let text = h.text.unwrap_or_default();
                Memory {
                    id,
                    name: h.name.unwrap_or_else(|| h.kind.clone()),
                    description: truncate_chars(&text, DESCRIPTION_CHARS),
                    memory_type: MemoryType::Other(h.kind),
                    created: now,
                    last_used: now,
                    body: text,
                }
            })
            .collect())
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let Some(fact_id) = id.strip_prefix("fact-").filter(|s| !s.is_empty()) else {
            return Err(anyhow!("遠端記憶只能讓事實失效（id 要是 fact- 開頭）"));
        };
        self.post_write("/invalidate", &json!({ "factId": fact_id })).await?;
        Ok(())
    }

    fn observe(&self) -> BoxStream<'static, MemoryEvent> {
        Box::pin(stream::empty())
    }

    /// 遠端的資料都是 `Other("fact")`；其他類型（例如校正詞庫）只存在本機，
    /// 這裡直接回空，不打網路。
    async fn list_by_types(&self, types: &[MemoryType]) -> Result<Vec<Memory>> {
        if !types.contains(&fact_type()) {
            return Ok(Vec::new());
        }
        let facts = self.recall_recent().await?;
        Ok(facts.into_iter().map(fact_to_memory).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 測試資料全部捏造。金鑰是假字串。
    const FAKE_TOKEN: &str = "test-token-not-real";

    fn store_for(server: &MockServer) -> RemoteMemoryStore {
        store_with_timeout(server, Duration::from_secs(5))
    }

    fn store_with_timeout(server: &MockServer, timeout: Duration) -> RemoteMemoryStore {
        RemoteMemoryStore::new(RemoteMemoryConfig {
            endpoint: server.uri(),
            token: FAKE_TOKEN.to_string(),
            timeout,
        })
        .expect("建立遠端記憶 store")
    }

    fn memory(name: &str, body: &str) -> Memory {
        let now = Utc::now();
        Memory {
            id: "ignored".into(),
            name: name.into(),
            description: String::new(),
            memory_type: MemoryType::Preference,
            created: now,
            last_used: now,
            body: body.into(),
        }
    }

    fn remote_err(e: &anyhow::Error) -> &RemoteError {
        e.downcast_ref::<RemoteError>().expect("錯誤要是 RemoteError")
    }

    #[tokio::test]
    async fn read_index_maps_facts() {
        let server = MockServer::start().await;
        let long_object = "很".repeat(80);
        Mock::given(method("POST"))
            .and(path("/recall"))
            .and(header("authorization", format!("Bearer {FAKE_TOKEN}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "facts": [
                    { "id": "f1", "subjectId": "e1", "subjectName": "測試者", "predicate": "喜歡的飲料",
                      "object": "無糖烏龍茶", "validFrom": "2026-01-02", "validTo": null },
                    { "id": "f2", "subjectId": "e1", "subjectName": "測試者", "predicate": "長句",
                      "object": long_object, "validFrom": null, "validTo": null }
                ],
                "episodes": [],
                "text": ""
            })))
            .expect(1)
            .mount(&server)
            .await;

        let index = store_for(&server).read_index().await.unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index[0].id, "fact-f1");
        assert_eq!(index[0].name, "喜歡的飲料");
        assert_eq!(index[0].description, "無糖烏龍茶");
        assert_eq!(index[0].memory_type, MemoryType::Other("fact".into()));
        assert_eq!(index[1].description.chars().count(), 60);

        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body, json!({ "limit": 30 }));
    }

    #[tokio::test]
    async fn write_posts_remember_with_bearer() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .and(header("authorization", format!("Bearer {FAKE_TOKEN}").as_str()))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "factId": "f9", "sameKindActive": [] })),
            )
            .expect(1)
            .mount(&server)
            .await;

        store_for(&server)
            .write(memory("常去的店", "巷口那間虛構麵店"))
            .await
            .unwrap();

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body["predicate"], "常去的店");
        assert_eq!(body["objectText"], "巷口那間虛構麵店");
        let obj = body.as_object().unwrap();
        // 範圍由伺服器決定，筆電不送任何範圍欄位
        for forbidden in ["audience", "audiences", "space", "author", "source"] {
            assert!(!obj.contains_key(forbidden), "不該送 {forbidden}");
        }
    }

    #[tokio::test]
    async fn write_retries_once_on_503() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({ "error": "記憶正忙，稍後再試" })))
            .expect(2)
            .mount(&server)
            .await;

        let err = store_for(&server).write(memory("a", "b")).await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Busy));
        // expect(2)：MockServer drop 時核對恰好 2 次
    }

    #[tokio::test]
    async fn write_does_not_retry_on_500() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({ "error": "記憶服務出錯" })))
            .expect(1)
            .mount(&server)
            .await;

        let err = store_for(&server).write(memory("a", "b")).await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Rejected { status: 500, .. }));
    }

    /// 404（事實不存在或看不到）、408（讀取逾時）、413（本文太大）都是這一次請求的問題：
    /// 不重試，也不算離線。
    #[tokio::test]
    async fn write_4xx_is_rejected_without_retry_and_not_offline() {
        for status in [404u16, 408, 413] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/invalidate"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "error": "找不到這筆事實" })))
                .expect(1)
                .mount(&server)
                .await;
            let err = store_for(&server).delete("fact-missing").await.unwrap_err();
            let e = remote_err(&err);
            assert!(matches!(e, RemoteError::Rejected { status: s, .. } if *s == status));
            assert!(!e.means_offline());
        }
    }

    #[tokio::test]
    async fn read_does_not_retry() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/recall"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({ "error": "記憶正忙，稍後再試" })))
            .expect(1)
            .mount(&server)
            .await;

        let err = store_for(&server).read_index().await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Busy));
    }

    #[tokio::test]
    async fn unauthorized_maps_to_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/recall"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "error": "金鑰不對" })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "error": "金鑰不對" })))
            .mount(&server)
            .await;

        let store = store_for(&server);
        let err = store.read_index().await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Unauthorized));
        assert!(matches!(store.health().await, Err(RemoteError::Unauthorized)));
    }

    /// 403：裝置沒有對應的說話者。設定問題，不重試，退回本機。
    #[tokio::test]
    async fn forbidden_is_not_retried_and_means_offline() {
        let server = MockServer::start().await;
        for p in ["/remember", "/recall"] {
            Mock::given(method("POST"))
                .and(path(p))
                .respond_with(
                    ResponseTemplate::new(403).set_body_json(json!({ "error": "這台裝置沒有對應的說話者" })),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/persona"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({ "error": "這台裝置沒有對應的說話者" })))
            .mount(&server)
            .await;
        let store = store_for(&server);

        let err = store.write(memory("a", "b")).await.unwrap_err();
        let e = remote_err(&err);
        assert!(matches!(e, RemoteError::Forbidden(m) if m == "這台裝置沒有對應的說話者"));
        assert!(e.means_offline());
        let err = store.read_index().await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Forbidden(_)));
        assert!(matches!(store.fetch_persona().await, Err(RemoteError::Forbidden(_))));
    }

    #[tokio::test]
    async fn delete_rejects_non_fact_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/invalidate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
            .expect(1)
            .mount(&server)
            .await;

        let store = store_for(&server);
        assert!(store.delete("entity-e1").await.is_err());
        assert!(store.delete("whatever").await.is_err());
        assert!(store.delete("fact-").await.is_err());
        store.delete("fact-f1").await.unwrap();

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body, json!({ "factId": "f1" }));
    }

    #[tokio::test]
    async fn timeout_is_unreachable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/recall"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "facts": [], "episodes": [], "text": "" }))
                    .set_delay(Duration::from_secs(3)),
            )
            .mount(&server)
            .await;

        let store = store_with_timeout(&server, Duration::from_millis(200));
        let err = store.read_index().await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Unreachable(_)));
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable() {
        // 先綁再放掉，拿一個確定沒人聽的埠
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let store = RemoteMemoryStore::new(RemoteMemoryConfig {
            endpoint: uri,
            token: FAKE_TOKEN.into(),
            timeout: Duration::from_secs(2),
        })
        .unwrap();
        assert!(matches!(store.health().await, Err(RemoteError::Unreachable(_))));
    }

    #[test]
    fn debug_output_hides_token() {
        let cfg = RemoteMemoryConfig {
            endpoint: "http://memory.example.invalid:8791".into(),
            token: FAKE_TOKEN.into(),
            timeout: Duration::from_secs(10),
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains(FAKE_TOKEN), "{cfg_dbg}");
        let store = RemoteMemoryStore::new(cfg).unwrap();
        let store_dbg = format!("{store:?}");
        assert!(!store_dbg.contains(FAKE_TOKEN), "{store_dbg}");
        assert!(store_dbg.contains("memory.example.invalid"));
    }

    #[test]
    fn new_rejects_empty_endpoint_or_token() {
        let mk = |endpoint: &str, token: &str| {
            RemoteMemoryStore::new(RemoteMemoryConfig {
                endpoint: endpoint.into(),
                token: token.into(),
                timeout: Duration::from_secs(10),
            })
        };
        assert!(mk("", "t").is_err());
        assert!(mk("http://memory.example.invalid", " ").is_err());
        // 建立失敗的訊息也不帶金鑰
        let err = mk("", FAKE_TOKEN).unwrap_err();
        assert!(!format!("{err:#}").contains(FAKE_TOKEN));
        assert!(mk("http://memory.example.invalid/", "t").is_ok());
    }

    #[tokio::test]
    async fn fetch_persona_parses_soul_and_user() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/persona"))
            .and(header("authorization", format!("Bearer {FAKE_TOKEN}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "soul": "# 虛構的靈\n說話簡短。",
                "user": "# 虛構的使用者\n喜歡喝茶。",
                "sha256": "00"
            })))
            .mount(&server)
            .await;

        let p = store_for(&server).fetch_persona().await.unwrap();
        assert_eq!(p.soul, "# 虛構的靈\n說話簡短。");
        assert_eq!(p.user, "# 虛構的使用者\n喜歡喝茶。");
    }

    #[tokio::test]
    async fn health_parses_device_and_can_write() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "device": "test-laptop", "canWrite": true
            })))
            .mount(&server)
            .await;
        let h = store_for(&server).health().await.unwrap();
        assert!(h.ok && h.can_write);
        assert_eq!(h.device, "test-laptop");
    }

    #[tokio::test]
    async fn read_fact_and_entity_by_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/entity"))
            .and(wiremock::matchers::body_json(json!({ "factId": "f1" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "fact": { "id": "f1", "subjectId": "e1", "subjectName": "測試者", "predicate": "養的植物",
                          "object": "一盆虛構的薄荷", "validFrom": "2026-03-04", "validTo": null }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/entity"))
            .and(wiremock::matchers::body_json(json!({ "entityId": "e1" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "entity": { "id": "e1", "type": "person", "name": "測試者", "summary": "一位虛構人物" },
                "aliases": [],
                "activeFacts": [
                    { "id": "f1", "subjectId": "e1", "subjectName": "測試者", "predicate": "養的植物",
                      "object": "一盆虛構的薄荷", "validFrom": "2026-03-04", "validTo": null }
                ],
                "pastFacts": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/entity"))
            .and(wiremock::matchers::body_json(json!({ "factId": "gone" })))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "error": "找不到這筆事實" })))
            .mount(&server)
            .await;

        let store = store_for(&server);
        let fact = store.read("fact-f1").await.unwrap().unwrap();
        assert_eq!(fact.id, "fact-f1");
        assert_eq!(fact.name, "養的植物");
        assert_eq!(fact.body, "一盆虛構的薄荷");
        assert_eq!(fact.created.format("%Y-%m-%d").to_string(), "2026-03-04");

        let entity = store.read("entity-e1").await.unwrap().unwrap();
        assert_eq!(entity.id, "entity-e1");
        assert_eq!(entity.name, "測試者");
        assert!(entity.body.contains("一位虛構人物"));
        assert!(entity.body.contains("養的植物：一盆虛構的薄荷"));

        assert!(store.read("fact-gone").await.unwrap().is_none());
        // 不認得的 id 格式不打網路，直接回沒有
        assert!(store.read("some-local-id").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn search_maps_hits() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "hits": [
                    { "kind": "fact", "id": "f1", "entityId": "e1", "name": "測試者", "text": "測試者 養的植物 一盆虛構的薄荷" },
                    { "kind": "entity", "id": "e1", "entityId": "e1", "name": "測試者", "text": "測試者" },
                    { "kind": "episode", "id": "p1", "text": "某天聊到天氣" }
                ]
            })))
            .mount(&server)
            .await;

        let hits = store_for(&server).search("薄荷", 500).await.unwrap();
        assert_eq!(hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["fact-f1", "entity-e1", "episode-p1"]);
        assert_eq!(hits[0].body, "測試者 養的植物 一盆虛構的薄荷");

        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        // 伺服器上限 100
        assert_eq!(body, json!({ "query": "薄荷", "limit": 100 }));
    }

    #[tokio::test]
    async fn log_episode_posts_body_only() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/episode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "episodeId": "p1" })))
            .expect(1)
            .mount(&server)
            .await;
        store_for(&server).log_episode("一段虛構的對話").await.unwrap();
        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body, json!({ "body": "一段虛構的對話" }));
    }

    #[tokio::test]
    async fn list_by_types_skips_network_for_local_only_types() {
        let server = MockServer::start().await;
        let store = store_for(&server);
        let out = store.list_by_types(&[MemoryType::VoiceDict]).await.unwrap();
        assert!(out.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn observe_is_empty() {
        let server = MockServer::start().await;
        let mut s = store_for(&server).observe();
        assert!(s.next().await.is_none());
    }
}
