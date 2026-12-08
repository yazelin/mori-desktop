//! `RemoteMemoryStore`：把 `MemoryStore` 接到遠端的記憶 HTTP 服務。
//!
//! 記憶只有伺服器那一份，筆電這邊不存。看得到哪些記憶、寫進哪個範圍，全部由
//! 伺服器依裝置金鑰決定，所以這裡**不送**任何範圍欄位（audience、space 之類）。
//!
//! 端點對應：
//!
//! - `read_index` → `POST /recall { limit: 30 }`
//! - `read` → `POST /entity`（`fact-<id>` 帶 `factId`，`entity-<id>` 帶 `entityId`）
//! - `write` → `POST /remember { predicate, objectText }`（改既有事實時多帶 `supersedes`）
//! - `search` → `POST /search { query, limit }`
//! - `delete` → `POST /invalidate { factId }`（伺服器不刪除，只標失效）
//! - `log_episode` → `POST /episode { body }`
//! - `fetch_persona` → `GET /persona`
//!
//! 逾時：讀取預設 3 秒、寫入預設 10 秒（兩個都可以在設定調）。
//! 寫入只在「確定沒送出」時重試一次：連線建立失敗，或伺服器回 503（正忙）。
//! 讀取逾時、送出後連線中斷都不重試，因為伺服器可能已經寫進去了，重送會寫兩筆。
//! 讀取一律不重試。
//!
//! 金鑰不進 `Debug`、不進 log；記憶內容也不進 log。錯誤只帶固定代碼與狀態碼，
//! 不帶伺服器回的 `error` 字串（那段文字會一路送到前端與 log）。

use std::fmt;
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::stream::{self, BoxStream};
use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use super::{Memory, MemoryEvent, MemoryIndexEntry, MemoryStore, MemoryType, SameKindFact, WriteNote, WriteOutcome};

/// `read_index` 一次取幾筆。
const INDEX_LIMIT: u32 = 30;
/// 伺服器 `/search` 的筆數上限。
const SEARCH_LIMIT_MAX: usize = 100;
/// 索引裡每筆說明最多幾個字。
const DESCRIPTION_CHARS: usize = 60;
/// 寫入的預設逾時。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// 讀取的預設逾時：每個 agent 回合都會讀一次索引，伺服器慢時不能卡太久。
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// 伺服器 `/remember` 在 `supersedes` 指到看不到或不存在的事實時回的 404 說明。
///
/// 契約（記憶服務的 `POST /remember`）：
/// - 在寫入操作鎖內執行；
/// - 先逐一檢查 `supersedes`，有找不到（或看不到）的就回 404，說明固定是「找不到這筆事實」；
/// - 通過檢查後才真正寫入新事實。所以這種 404 一定沒有寫入任何事實，重送不會造成重複；
/// - 路徑錯誤的 404 是另一句（沒有這個端點），不會被當成這一種。
///
/// 如果伺服器改了這句說明的字，編輯遇到 404 會直接回錯誤，不會另存成新事實（保守的方向）。
pub const FACT_NOT_FOUND: &str = "找不到這筆事實";

/// 遠端記憶回來的資料一律是這個類型。
pub const REMOTE_FACT_TYPE: &str = "fact";

/// 遠端記憶服務的連線設定。
#[derive(Clone)]
pub struct RemoteMemoryConfig {
    /// 例如 `http://memory.example:8791`。結尾的 `/` 會被去掉。
    pub endpoint: String,
    /// 這台裝置的金鑰（Bearer）。
    pub token: String,
    /// 寫入類請求（`/remember`、`/invalidate`、`/episode`）的逾時。
    pub timeout: Duration,
    /// 讀取類請求（`/recall`、`/entity`、`/search`、`/health`、`/persona`）的逾時。
    pub read_timeout: Duration,
}

impl fmt::Debug for RemoteMemoryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteMemoryConfig")
            .field("endpoint", &self.endpoint)
            .field("token", &"<已隱藏>")
            .field("timeout", &self.timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

/// 遠端記憶服務的錯誤。訊息裡不會有金鑰，也不會有伺服器回的文字。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RemoteError {
    /// 連線建立失敗（請求還沒送出）。可以安全重試。
    #[error("連不到記憶服務（{0}）")]
    Unreachable(String),
    /// 請求可能已經送出，但逾時或連線中斷、沒拿到完整回應。伺服器可能已經處理了，
    /// 所以寫入**不能**重試；對呼叫端來說仍然是「現在用不了遠端」。
    #[error("記憶服務沒有回應（{0}）")]
    Interrupted(String),
    /// 金鑰不對或沒帶（401）。
    #[error("記憶服務不認得這台裝置的金鑰")]
    Unauthorized,
    /// 伺服器認得金鑰，但這台裝置沒有對應的說話者或沒有這個權限（403）。
    /// 這是設定問題，重試沒用；要顯示給使用者看。
    #[error("記憶服務不讓這台裝置用（403）")]
    Forbidden,
    /// 伺服器正忙（503），稍後再試。
    #[error("記憶服務正忙")]
    Busy,
    /// 其他非 2xx，或回應格式不對。這類錯誤重試也沒用。
    /// `message` 只會是這個檔案裡寫死的字串，不會是伺服器回的文字。
    #[error("記憶服務拒絕請求（{status}）：{message}")]
    Rejected { status: u16, message: &'static str },
}

impl RemoteError {
    /// 這個錯誤代表「現在用不了遠端、該改用本機」：連不到、中斷、金鑰不對、
    /// 裝置沒有權限、正忙。`Rejected` 是這一次請求本身的問題，服務還在，不算離線。
    pub fn means_offline(&self) -> bool {
        matches!(
            self,
            Self::Unreachable(_) | Self::Interrupted(_) | Self::Unauthorized | Self::Forbidden | Self::Busy
        )
    }

    /// 寫入可以重試一次的錯誤：只限「確定沒送出」的（連線建立失敗、503）。
    /// `Interrupted` 不在內：請求可能已經被伺服器處理，重送會寫兩筆。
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
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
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
    /// 有值代表這筆事實已經失效。
    #[serde(default)]
    valid_to: Option<String>,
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
    read_timeout: Duration,
    http: Client,
}

impl fmt::Debug for RemoteMemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteMemoryStore")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .field("read_timeout", &self.read_timeout)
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
        // 逾時依請求種類個別設定（見 `request`）。連線池關掉：伺服器在 408、413 之後
        // 會關連線，不重用舊連線就不會把下一個請求送進已經壞掉的連線。
        let http = Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|_| anyhow!("建立 HTTP client 失敗"))?;
        Ok(Self {
            endpoint,
            token,
            timeout: cfg.timeout,
            read_timeout: cfg.read_timeout,
            http,
        })
    }

    /// 給介面顯示用的位址（不含金鑰）。
    pub fn endpoint_for_display(&self) -> &str {
        &self.endpoint
    }

    /// 送一個請求並把回應轉成 JSON。錯誤一律整理成 [`RemoteError`]，
    /// 不帶 reqwest 的原始訊息（裡面可能有完整網址）。
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, RemoteError> {
        let url = format!("{}{}", self.endpoint, path);
        let mut req = self.http.request(method, &url).bearer_auth(&self.token).timeout(timeout);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(transport_error)?;
        let status = resp.status();
        let text = resp.text().await.map_err(transport_error)?;
        if status.is_success() {
            return serde_json::from_str::<Value>(&text).map_err(|_| RemoteError::Rejected {
                status: status.as_u16(),
                message: "回應不是 JSON",
            });
        }
        // 404 要分兩種：伺服器明確回「找不到這筆事實」（見 `FACT_NOT_FOUND`），或其他
        // （路徑錯、代理錯…）。只有前者會讓編輯改存成新事實，所以在這裡比對伺服器的 error 字串，
        // 但錯誤裡放的是我們自己寫死的字串，不是伺服器回的文字。
        if status == StatusCode::NOT_FOUND && error_text(&text).as_deref() == Some(FACT_NOT_FOUND) {
            return Err(RemoteError::Rejected { status: 404, message: FACT_NOT_FOUND });
        }
        Err(match status {
            StatusCode::UNAUTHORIZED => RemoteError::Unauthorized,
            StatusCode::FORBIDDEN => RemoteError::Forbidden,
            StatusCode::SERVICE_UNAVAILABLE => RemoteError::Busy,
            _ => RemoteError::Rejected {
                status: status.as_u16(),
                message: fixed_message(status.as_u16()),
            },
        })
    }

    /// 讀取用（較短的逾時、不重試）。
    async fn post<T: serde::de::DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, RemoteError> {
        let v = self.request(Method::POST, path, Some(body), self.read_timeout).await?;
        parse(v)
    }

    /// 寫入用：只在「確定沒送出」（連線建立失敗、503）時重試一次，其他錯誤直接回。
    async fn post_write(&self, path: &str, body: &Value) -> Result<Value, RemoteError> {
        match self.request(Method::POST, path, Some(body), self.timeout).await {
            Err(e) if e.is_retryable_write() => self.request(Method::POST, path, Some(body), self.timeout).await,
            other => other,
        }
    }

    /// `GET /health`：確認連得上、金鑰有效。
    pub async fn health(&self) -> Result<RemoteHealth, RemoteError> {
        parse(self.request(Method::GET, "/health", None, self.read_timeout).await?)
    }

    /// `POST /episode`：記一段對話紀錄。長度由呼叫端先截好。
    pub async fn log_episode(&self, body: &str) -> Result<(), RemoteError> {
        self.post_write("/episode", &json!({ "body": body })).await.map(|_| ())
    }

    /// `GET /persona`：抓人設。
    pub async fn fetch_persona(&self) -> Result<Persona, RemoteError> {
        parse(self.request(Method::GET, "/persona", None, self.read_timeout).await?)
    }

    async fn recall_recent(&self) -> Result<Vec<FactDto>, RemoteError> {
        let r: RecallDto = self.post("/recall", &json!({ "limit": INDEX_LIMIT })).await?;
        Ok(r.facts)
    }
}

fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RemoteError> {
    serde_json::from_value(v).map_err(|_| RemoteError::Rejected {
        status: 200,
        message: "回應格式不對",
    })
}

/// 連線建立失敗 → `Unreachable`（確定沒送出，可重試）；
/// 逾時、送出後中斷、回應讀到一半斷掉 → `Interrupted`（可能已被處理，不重試）。
/// 丟掉 reqwest 的原訊息（裡面可能有完整網址）。
fn transport_error(e: reqwest::Error) -> RemoteError {
    if e.is_connect() {
        RemoteError::Unreachable("連線失敗".into())
    } else if e.is_timeout() {
        RemoteError::Interrupted("逾時".into())
    } else {
        RemoteError::Interrupted("連線中斷".into())
    }
}

/// 取出伺服器回的 `{ "error": "..." }`（只用來比對，不會放進錯誤）。
fn error_text(text: &str) -> Option<String> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
}

/// 狀態碼對應的固定說明。不使用伺服器回的 `error` 字串。
fn fixed_message(status: u16) -> &'static str {
    match status {
        400 => "請求內容有誤",
        408 => "請求逾時",
        413 => "內容太大",
        500 => "記憶服務出錯",
        _ => "請求被拒絕",
    }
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

/// 已失效的事實的類型。edit 看到這個類型就不帶 supersedes、直接另存新的一筆
/// （伺服器對已失效事實的 supersedes 也會回 404「找不到這筆事實」，兩邊一致）。
pub const REMOTE_EXPIRED_FACT_TYPE: &str = "fact_expired";

/// 給 LLM 看的失效標記。
const EXPIRED_MARK: &str = "【已失效】";

/// 搜尋結果裡對話紀錄（episode）的標記：伺服器沒有「讀單筆對話紀錄」的端點，只能看搜尋回來的摘要。
pub const EPISODE_MARK: &str = "【對話紀錄，只供參考，不可開啟】";

fn fact_to_memory(f: FactDto) -> Memory {
    let at = parse_time(f.valid_from.as_deref());
    let object = f.object.unwrap_or_default();
    let expired = f.valid_to.as_deref().is_some_and(|v| !v.trim().is_empty());
    let (description, body, memory_type) = if expired {
        (
            format!("{EXPIRED_MARK}{}", truncate_chars(&object, DESCRIPTION_CHARS)),
            format!("{EXPIRED_MARK}這筆事實已失效（{} 起）。編輯它會另存成新的一筆。\n{object}", f.valid_to.as_deref().unwrap_or("")),
            MemoryType::Other(REMOTE_EXPIRED_FACT_TYPE.into()),
        )
    } else {
        (truncate_chars(&object, DESCRIPTION_CHARS), object, fact_type())
    };
    Memory {
        id: format!("fact-{}", f.id),
        name: f.predicate.unwrap_or_default(),
        description,
        memory_type,
        created: at,
        last_used: at,
        body,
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
        self.write_with_outcome(memory).await.map(|_| ())
    }

    async fn write_with_outcome(&self, memory: Memory) -> Result<WriteOutcome> {
        // 只送述語與內容；主詞與範圍由伺服器依裝置決定。
        // id 是 `fact-<id>`（例如 edit_memory 讀出來再寫回）代表改一筆既有的事實：
        // 帶 supersedes 讓伺服器把舊的標成失效，不然會變成「多一筆、舊的還在」。
        // `entity-<id>` 沒有對應的說法（伺服器只能取代單一事實），編輯會新增一筆、舊的仍在。
        let mut body = json!({ "predicate": memory.name, "objectText": memory.body });
        let old = memory.id.strip_prefix("fact-").filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(old) = &old {
            body["supersedes"] = json!([old]);
        }
        let new_id = |v: &Value| v.get("factId").and_then(|f| f.as_str()).map(|f| format!("fact-{f}"));
        // 伺服器回的 sameKindActive：同類仍然有效的事實（不含剛寫的這筆與被取代的那筆）
        let same_kind = |v: &Value, written: Option<&String>| -> Vec<SameKindFact> {
            v.get("sameKindActive")
                .and_then(|a| a.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|f| {
                            let id = f.get("factId").and_then(|x| x.as_str())?;
                            let full = format!("fact-{id}");
                            if Some(&full) == written || old.as_deref() == Some(id) {
                                return None;
                            }
                            let text = f.get("object").and_then(|x| x.as_str()).unwrap_or("");
                            Some(SameKindFact { id: full, text: truncate_chars(text, DESCRIPTION_CHARS) })
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        match self.post_write("/remember", &body).await {
            Ok(v) => {
                tracing::info!("memory written via remote memory service");
                let id = new_id(&v);
                let same_kind_active = same_kind(&v, id.as_ref());
                Ok(WriteOutcome { new_id: id, note: None, same_kind_active })
            }
            // 要取代的那筆已被作廢或不存在（伺服器對兩種情況回同一句 404，而且 404 時一定還沒寫入，
            // 見 `FACT_NOT_FOUND` 的契約說明）：這是語意上的退路，不是連線重試。
            // 只在「帶了 supersedes、狀態 404、而且說明正是『找不到這筆事實』」時才改存成
            // 不帶 supersedes 的新事實，使用者的修改才不會消失；其他任何錯誤都不重送。
            Err(RemoteError::Rejected { status: 404, message: FACT_NOT_FOUND }) if old.is_some() => {
                body.as_object_mut().map(|o| o.remove("supersedes"));
                let v = self.post_write("/remember", &body).await.map_err(|e| {
                    anyhow::Error::from(e).context("要取代的那筆記憶找不到，改存成新的一筆也失敗")
                })?;
                tracing::info!("memory written as new fact (superseded fact not found)");
                let id = new_id(&v);
                let same_kind_active = same_kind(&v, id.as_ref());
                Ok(WriteOutcome { new_id: id, note: Some(WriteNote::SupersededMissing), same_kind_active })
            }
            Err(e) => Err(e.into()),
        }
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
                // 對話紀錄沒有單筆讀取的端點：標明只供參考、不可開啟（內容已經在這個結果裡）
                let text = if h.kind == "episode" { format!("{EPISODE_MARK}{text}") } else { text };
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
            read_timeout: timeout,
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
        assert!(matches!(e, RemoteError::Forbidden));
        assert!(e.means_offline());
        let err = store.read_index().await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Forbidden));
        assert!(matches!(store.fetch_persona().await, Err(RemoteError::Forbidden)));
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
    async fn timeout_is_interrupted() {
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
        assert!(matches!(remote_err(&err), RemoteError::Interrupted(_)));
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable() {
        // 先綁再放掉，拿一個確定沒人聽的埠
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        // 逾時給寬一點：Windows 對沒人聽的本機埠會重試約 2 秒才回報連線被拒，
        // 逾時設太短會先逾時，就不是在測「連線被拒」了
        let store = RemoteMemoryStore::new(RemoteMemoryConfig {
            endpoint: uri,
            token: FAKE_TOKEN.into(),
            timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(15),
        })
        .unwrap();
        assert!(matches!(store.health().await, Err(RemoteError::Unreachable(_))));
    }

    // ── 修正輪 1：重試只限「確定沒送出」 ────────────────────────────

    /// 只回應一次、之後什麼都不做的假伺服器，用來數「伺服器收到幾次」。
    /// `handler(連線序號, 請求原文)` 回要寫回去的原始位元組；`None` 代表收到請求後
    /// 不回應直接關連線。
    struct RawServer {
        uri: String,
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<String> {
        use std::io::Read;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                    .unwrap_or(0);
                while buf.len() < pos + 4 + len {
                    let n = stream.read(&mut chunk).ok()?;
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                return Some(String::from_utf8_lossy(&buf).to_string());
            }
        }
    }

    fn json_response(status_line: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn raw_server<F>(handler: F) -> RawServer
    where
        F: Fn(usize, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
    {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        let handler = std::sync::Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let idx = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let handler = handler.clone();
                std::thread::spawn(move || {
                    // 同一條連線上可能連續收到好幾個請求（連線被重用）
                    while let Some(req) = read_http_request(&mut stream) {
                        match handler(idx, &req) {
                            Some(bytes) => {
                                let _ = stream.write_all(&bytes);
                                let _ = stream.flush();
                                // 伺服器在 408、413 之後會關連線
                                if bytes.starts_with(b"HTTP/1.1 408") || bytes.starts_with(b"HTTP/1.1 413") {
                                    let _ = stream.shutdown(std::net::Shutdown::Both);
                                    return;
                                }
                            }
                            None => return,
                        }
                    }
                });
            }
        });
        RawServer { uri, accepted }
    }

    fn store_at(uri: &str, timeout: Duration) -> RemoteMemoryStore {
        RemoteMemoryStore::new(RemoteMemoryConfig {
            endpoint: uri.into(),
            token: FAKE_TOKEN.into(),
            timeout,
            read_timeout: timeout,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn write_timeout_is_not_retried() {
        // 伺服器收到請求但回得太慢：可能已經寫進去了，重試會寫兩筆
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "factId": "f1", "sameKindActive": [] }))
                    .set_delay(Duration::from_secs(3)),
            )
            .mount(&server)
            .await;

        let store = store_with_timeout(&server, Duration::from_millis(300));
        let err = store.write(memory("a", "b")).await.unwrap_err();
        let e = remote_err(&err);
        assert!(matches!(e, RemoteError::Interrupted(_)), "{e:?}");
        assert!(e.means_offline());
        let n = server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/remember").count();
        assert_eq!(n, 1, "逾時後不能再送一次");
    }

    #[tokio::test]
    async fn write_connection_dropped_after_send_is_not_retried() {
        let srv = raw_server(|_, _| None);
        let store = store_at(&srv.uri, Duration::from_secs(5));
        let err = store.write(memory("a", "b")).await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Interrupted(_)), "{err:?}");
        assert_eq!(srv.accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn only_not_sent_errors_are_retryable_for_writes() {
        assert!(RemoteError::Unreachable("x".into()).is_retryable_write());
        assert!(RemoteError::Busy.is_retryable_write());
        assert!(!RemoteError::Interrupted("x".into()).is_retryable_write());
        assert!(!RemoteError::Unauthorized.is_retryable_write());
        assert!(!RemoteError::Forbidden.is_retryable_write());
        assert!(!RemoteError::Rejected { status: 500, message: "x" }.is_retryable_write());
        assert!(RemoteError::Interrupted("x".into()).means_offline());
    }

    #[tokio::test]
    async fn write_401_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "error": "金鑰不對" })))
            .expect(1)
            .mount(&server)
            .await;
        let err = store_for(&server).write(memory("a", "b")).await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Unauthorized));
    }

    /// 408、413 之後伺服器會關連線：下一個請求要能正常成功（不能用到壞掉的舊連線）。
    ///
    /// 注意：這個測試**不能**防護「關閉連線池」這行設定。hyper 自己會發現閒置連線已被對方關掉，
    /// 就算連線池開著，這個測試多半也會過（拿掉 `pool_max_idle_per_host(0)` 實測仍通過）。
    /// 它只擋「408／413 之後下一個請求被誤判成離線或失敗」這類行為退步；關連線池是保險，
    /// 沒有穩定可重現的測試。
    #[tokio::test]
    async fn next_request_succeeds_after_408_or_413_closes_connection() {
        for status_line in ["408 Request Timeout", "413 Payload Too Large"] {
            let srv = raw_server(move |idx, req| {
                if idx == 0 && req.starts_with("POST /remember") {
                    Some(json_response(status_line, r#"{"error":"x"}"#))
                } else {
                    Some(json_response("200 OK", r#"{"facts":[],"episodes":[],"text":""}"#))
                }
            });
            let store = store_at(&srv.uri, Duration::from_secs(5));
            let err = store.write(memory("a", "b")).await.unwrap_err();
            assert!(matches!(remote_err(&err), RemoteError::Rejected { .. }), "{status_line}: {err:?}");
            assert!(!remote_err(&err).means_offline());
            // 給對方一點時間把連線真的關掉，再送下一個請求
            tokio::time::sleep(Duration::from_millis(100)).await;
            let index = store.read_index().await.unwrap_or_else(|e| panic!("{status_line}: 下一個請求失敗 {e:?}"));
            assert!(index.is_empty());
        }
    }

    #[tokio::test]
    async fn read_uses_shorter_timeout_than_write() {
        let server = MockServer::start().await;
        let slow = |p: &'static str, body: serde_json::Value| {
            Mock::given(method("POST"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(body).set_delay(Duration::from_millis(900)))
        };
        slow("/recall", json!({ "facts": [], "episodes": [], "text": "" })).mount(&server).await;
        slow("/remember", json!({ "factId": "f1", "sameKindActive": [] })).mount(&server).await;
        let store = RemoteMemoryStore::new(RemoteMemoryConfig {
            endpoint: server.uri(),
            token: FAKE_TOKEN.into(),
            timeout: Duration::from_secs(5),
            read_timeout: Duration::from_millis(300),
        })
        .unwrap();
        // 讀：300ms 就放棄；寫：同樣慢但在 5 秒內，成功
        assert!(matches!(
            remote_err(&store.read_index().await.unwrap_err()),
            RemoteError::Interrupted(_)
        ));
        store.write(memory("a", "b")).await.unwrap();
    }

    #[tokio::test]
    async fn errors_never_carry_server_error_text() {
        // 伺服器回的 error 字串不進錯誤（會一路送到前端與 log）
        for status in [400u16, 403, 404, 408, 413, 500] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "error": "SECRET-SERVER-TEXT" })))
                .mount(&server)
                .await;
            let err = store_for(&server).write(memory("a", "b")).await.unwrap_err();
            let shown = format!("{err} | {err:?} | {:?}", remote_err(&err));
            assert!(!shown.contains("SECRET-SERVER-TEXT"), "{status}: {shown}");
        }
    }

    // ── 404 重送（supersedes 指到不存在的事實）：只在確定的情況重送 ────────

    const NOT_FOUND_BODY: &str = r#"{"error":"找不到這筆事實"}"#;

    async fn mount_remember(server: &MockServer, status: u16, body: &str, expect: u64) {
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(
                ResponseTemplate::new(status).set_body_raw(body.as_bytes().to_vec(), "application/json"),
            )
            .expect(expect)
            .mount(server)
            .await;
    }

    fn fact_memory(id: &str) -> Memory {
        let mut m = memory("口味", "新內容");
        m.id = id.into();
        m
    }

    #[tokio::test]
    async fn fact_not_found_404_is_resent_exactly_once_without_supersedes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .and(wiremock::matchers::body_partial_json(json!({ "supersedes": ["f1"] })))
            .respond_with(ResponseTemplate::new(404).set_body_raw(NOT_FOUND_BODY.as_bytes().to_vec(), "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "factId": "f2", "sameKindActive": [] })))
            .expect(1)
            .mount(&server)
            .await;
        let out = store_for(&server).write_with_outcome(fact_memory("fact-f1")).await.unwrap();
        assert_eq!(out.note, Some(WriteNote::SupersededMissing));
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2, "/remember 恰好兩次");
        let second: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
        assert!(second.get("supersedes").is_none());
    }

    #[tokio::test]
    async fn other_rejections_are_not_resent() {
        for status in [400u16, 408, 413, 500] {
            let server = MockServer::start().await;
            mount_remember(&server, status, NOT_FOUND_BODY, 1).await;
            let err = store_for(&server).write(fact_memory("fact-f1")).await.unwrap_err();
            assert!(matches!(remote_err(&err), RemoteError::Rejected { status: s, .. } if *s == status), "{status}");
        }
    }

    #[tokio::test]
    async fn non_fact_id_404_is_not_resent() {
        let server = MockServer::start().await;
        mount_remember(&server, 404, NOT_FOUND_BODY, 1).await;
        let err = store_for(&server).write(fact_memory("ignored")).await.unwrap_err();
        assert!(matches!(remote_err(&err), RemoteError::Rejected { status: 404, .. }));
        // entity- 也沒有 supersedes，不重送
        let server = MockServer::start().await;
        mount_remember(&server, 404, NOT_FOUND_BODY, 1).await;
        assert!(store_for(&server).write(fact_memory("entity-e1")).await.is_err());
    }

    #[tokio::test]
    async fn path_style_404_is_not_resent_and_message_is_neutral() {
        for body in [r#"{"error":"沒有這個端點"}"#, r#"{"error":"找不到這個人物"}"#, "<html>not found</html>", ""] {
            let server = MockServer::start().await;
            mount_remember(&server, 404, body, 1).await;
            let err = store_for(&server).write(fact_memory("fact-f1")).await.unwrap_err();
            let shown = format!("{err:#}");
            assert!(matches!(remote_err(&err), RemoteError::Rejected { status: 404, .. }), "{shown}");
            assert!(shown.contains("記憶服務拒絕請求（404）"), "{shown}");
            assert!(!shown.contains("要取代的那筆"), "{shown}");
        }
    }

    #[tokio::test]
    async fn write_with_fact_id_sends_supersedes() {
        // edit_memory 讀到 fact-<id> 再寫回來：要取代舊的，不是另外多一筆
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "factId": "f2", "sameKindActive": [] })))
            .mount(&server)
            .await;
        let store = store_for(&server);
        let mut m = memory("口味", "改過的內容");
        m.id = "fact-f1".into();
        store.write(m).await.unwrap();
        store.write(memory("口味", "全新的一筆")).await.unwrap();
        let reqs = server.received_requests().await.unwrap();
        let first: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        let second: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
        assert_eq!(first["supersedes"], json!(["f1"]));
        assert!(second.get("supersedes").is_none());
    }

    #[test]
    fn debug_output_hides_token() {
        let cfg = RemoteMemoryConfig {
            endpoint: "http://memory.example.invalid:8791".into(),
            token: FAKE_TOKEN.into(),
            timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(3),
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
                read_timeout: Duration::from_secs(3),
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
