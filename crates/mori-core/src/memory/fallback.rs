//! `FallbackMemoryStore`：遠端優先，連不上就退回本機。
//!
//! 規則：
//!
//! - 線上：讀寫走遠端。遇到「連不到、金鑰不對、裝置沒有權限、伺服器正忙」就轉成離線，
//!   這一次操作改走本機。其他錯誤（例如伺服器回 400、500）是這一次請求本身的
//!   問題，照實回錯，不轉離線。
//! - 離線：全部走本機，不碰網路。[`run_probe_loop`] 每隔一段時間探測一次，
//!   探測成功才回到線上。
//! - 離線期間寫進本機的內容**不會**自動送回遠端（避免兩份互相覆蓋）。
//! - 校正詞庫（`VoiceDict`）固定走本機：每次聽寫都會讀，不能卡在網路上。
//! - 對話紀錄（[`FallbackMemoryStore::log_episode`]）只在線上時送，離線時不寫。
//!
//! 這個模組不寫 log、不發事件；狀態變化用 [`FallbackMemoryStore::subscribe`] 訂閱，
//! 由上層決定怎麼顯示與記錄。

use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde::Serialize;
use tokio::sync::watch;

use super::remote::{RemoteError, RemoteMemoryStore};
use super::{Memory, MemoryEvent, MemoryIndexEntry, MemoryStore, MemoryType};

/// 離線時多久探測一次。
pub const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// 對話紀錄裡，使用者與回覆各自最多留幾個字。
pub const EPISODE_SIDE_CHARS: usize = 2000;

pub const BACKEND_REMOTE: &str = "remote";
pub const BACKEND_LOCAL: &str = "local";

/// 長期記憶現在走哪裡。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryLinkStatus {
    /// `"remote"`（線上）或 `"local"`（走本機）。
    pub backend: String,
    /// 設了遠端但現在連不上。
    pub offline: bool,
    /// 離線原因代碼：`"unreachable"`、`"unauthorized"`、`"forbidden"`、`"busy"`。
    /// 線上時是 `None`。`unauthorized`、`forbidden` 是設定問題，要讓使用者看到。
    pub reason: Option<String>,
}

impl MemoryLinkStatus {
    fn online() -> Self {
        Self { backend: BACKEND_REMOTE.into(), offline: false, reason: None }
    }

    fn offline(reason: &str) -> Self {
        Self { backend: BACKEND_LOCAL.into(), offline: true, reason: Some(reason.into()) }
    }

    /// 沒設遠端、單純用本機 store 時的狀態。
    pub fn local_only() -> Self {
        Self { backend: BACKEND_LOCAL.into(), offline: false, reason: None }
    }
}

fn reason_code(e: &RemoteError) -> &'static str {
    match e {
        RemoteError::Unreachable(_) => "unreachable",
        RemoteError::Unauthorized => "unauthorized",
        RemoteError::Forbidden(_) => "forbidden",
        RemoteError::Busy => "busy",
        RemoteError::Rejected { .. } => "rejected",
    }
}

/// 組一筆對話紀錄：使用者與回覆各截到 [`EPISODE_SIDE_CHARS`] 個字。
pub fn format_episode(user: &str, reply: &str) -> String {
    let cut = |s: &str| s.chars().take(EPISODE_SIDE_CHARS).collect::<String>();
    format!("使用者：{}\nMori：{}", cut(user), cut(reply))
}

/// 遠端的 id 一律是 `fact-` 或 `entity-` 開頭；其他是本機的檔名。
fn is_remote_id(id: &str) -> bool {
    id.starts_with("fact-") || id.starts_with("entity-")
}

pub struct FallbackMemoryStore {
    remote: Arc<RemoteMemoryStore>,
    local: Arc<dyn MemoryStore>,
    status: watch::Sender<MemoryLinkStatus>,
}

impl FallbackMemoryStore {
    /// 一開始當成線上；第一次操作或第一次探測失敗就會轉離線。
    pub fn new(remote: Arc<RemoteMemoryStore>, local: Arc<dyn MemoryStore>) -> Self {
        let (status, _) = watch::channel(MemoryLinkStatus::online());
        Self { remote, local, status }
    }

    pub fn remote(&self) -> &Arc<RemoteMemoryStore> {
        &self.remote
    }

    pub fn status(&self) -> MemoryLinkStatus {
        self.status.borrow().clone()
    }

    /// 訂閱狀態變化。只有狀態真的變了才會通知。
    pub fn subscribe(&self) -> watch::Receiver<MemoryLinkStatus> {
        self.status.subscribe()
    }

    fn is_online(&self) -> bool {
        !self.status.borrow().offline
    }

    fn set_status(&self, next: MemoryLinkStatus) {
        self.status.send_if_modified(|cur| {
            if *cur == next {
                false
            } else {
                *cur = next;
                true
            }
        });
    }

    /// 探測一次遠端。成功回到線上並回 `true`；失敗標成離線並回 `false`。
    /// 只確認連得上，不會把本機的內容送出去。
    pub async fn probe(&self) -> bool {
        if let Err(e) = self.remote.health().await {
            self.set_status(MemoryLinkStatus::offline(reason_code(&e)));
            return false;
        }
        // 上次是因為「裝置沒有權限」離線的：`/health` 通了不代表記憶端點能用，
        // 多讀一次索引確認，免得每 30 秒在線上、離線之間來回。
        let was_forbidden = self.status.borrow().reason.as_deref() == Some("forbidden");
        if was_forbidden {
            if let Err(err) = self.remote.read_index().await {
                match err.downcast_ref::<RemoteError>() {
                    Some(e) if e.means_offline() => {
                        self.set_status(MemoryLinkStatus::offline(reason_code(e)));
                        return false;
                    }
                    _ => {}
                }
            }
        }
        self.set_status(MemoryLinkStatus::online());
        true
    }

    /// 遠端操作失敗時呼叫。屬於「該退回本機」的錯誤就標成離線並回 `None`
    /// （呼叫端接著走本機）；其他錯誤原樣交還。
    fn absorb(&self, err: anyhow::Error) -> Option<anyhow::Error> {
        match err.downcast_ref::<RemoteError>() {
            Some(e) if e.means_offline() => {
                self.set_status(MemoryLinkStatus::offline(reason_code(e)));
                None
            }
            _ => Some(err),
        }
    }

    /// 記一段對話紀錄。只在線上時送，回傳有沒有送成功；離線時不寫、也不存本機。
    pub async fn log_episode(&self, body: &str) -> bool {
        if !self.is_online() {
            return false;
        }
        match self.remote.log_episode(body).await {
            Ok(()) => true,
            Err(e) => {
                if e.means_offline() {
                    self.set_status(MemoryLinkStatus::offline(reason_code(&e)));
                }
                false
            }
        }
    }
}

/// 啟動時先探測一次，之後每隔 `interval` 在離線時再探測。
/// `store` 被放掉後自己結束。
pub async fn run_probe_loop(store: Weak<FallbackMemoryStore>, interval: Duration) {
    let mut first = true;
    loop {
        {
            let Some(s) = store.upgrade() else { return };
            if first || !s.is_online() {
                s.probe().await;
            }
        }
        first = false;
        tokio::time::sleep(interval).await;
    }
}

#[async_trait]
impl MemoryStore for FallbackMemoryStore {
    async fn read_index(&self) -> Result<Vec<MemoryIndexEntry>> {
        if self.is_online() {
            match self.remote.read_index().await {
                Ok(mut entries) => {
                    // 校正詞庫只存在本機，線上時也要列得出來
                    let dict = self.local.list_by_types(&[MemoryType::VoiceDict]).await.unwrap_or_default();
                    entries.extend(dict.into_iter().map(|m| MemoryIndexEntry {
                        id: m.id,
                        name: m.name,
                        description: m.description,
                        memory_type: m.memory_type,
                    }));
                    return Ok(entries);
                }
                Err(e) => {
                    if let Some(e) = self.absorb(e) {
                        return Err(e);
                    }
                }
            }
        }
        self.local.read_index().await
    }

    async fn read(&self, id: &str) -> Result<Option<Memory>> {
        if is_remote_id(id) && self.is_online() {
            match self.remote.read(id).await {
                Ok(m) => return Ok(m),
                Err(e) => {
                    if let Some(e) = self.absorb(e) {
                        return Err(e);
                    }
                }
            }
        }
        self.local.read(id).await
    }

    async fn write(&self, memory: Memory) -> Result<()> {
        if memory.memory_type != MemoryType::VoiceDict && self.is_online() {
            match self.remote.write(memory.clone()).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if let Some(e) = self.absorb(e) {
                        return Err(e);
                    }
                }
            }
        }
        self.local.write(memory).await
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Memory>> {
        if self.is_online() {
            match self.remote.search(query, limit).await {
                Ok(hits) => return Ok(hits),
                Err(e) => {
                    if let Some(e) = self.absorb(e) {
                        return Err(e);
                    }
                }
            }
        }
        self.local.search(query, limit).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        if is_remote_id(id) && self.is_online() {
            match self.remote.delete(id).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if let Some(e) = self.absorb(e) {
                        return Err(e);
                    }
                }
            }
        }
        self.local.delete(id).await
    }

    fn observe(&self) -> BoxStream<'static, MemoryEvent> {
        self.local.observe()
    }

    /// 固定走本機：目前只有聽寫的校正詞庫會用，每次聽寫都呼叫，不能等網路。
    async fn list_by_types(&self, types: &[MemoryType]) -> Result<Vec<Memory>> {
        self.local.list_by_types(types).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::markdown::LocalMarkdownMemoryStore;
    use crate::memory::remote::RemoteMemoryConfig;
    use chrono::Utc;
    use serde_json::json;
    use std::time::Duration;
    use tempfile::{tempdir, TempDir};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 測試資料全部捏造。
    fn setup(server: &MockServer) -> (Arc<FallbackMemoryStore>, Arc<LocalMarkdownMemoryStore>, TempDir) {
        let dir = tempdir().unwrap();
        let local = Arc::new(LocalMarkdownMemoryStore::new(dir.path().to_path_buf()).unwrap());
        let remote = Arc::new(
            RemoteMemoryStore::new(RemoteMemoryConfig {
                endpoint: server.uri(),
                token: "test-token-not-real".into(),
                timeout: Duration::from_secs(5),
            })
            .unwrap(),
        );
        let store = Arc::new(FallbackMemoryStore::new(remote, local.clone()));
        (store, local, dir)
    }

    fn memory(id: &str, name: &str, body: &str, memory_type: MemoryType) -> Memory {
        let now = Utc::now();
        Memory {
            id: id.into(),
            name: name.into(),
            description: String::new(),
            memory_type,
            created: now,
            last_used: now,
            body: body.into(),
        }
    }

    async fn mount(server: &MockServer, verb: &str, p: &str, status: u16, body: serde_json::Value) {
        Mock::given(method(verb))
            .and(path(p))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn count(server: &MockServer, p: &str) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == p)
            .count()
    }

    #[tokio::test]
    async fn fallback_uses_remote_when_online() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 200, json!({ "factId": "f1", "sameKindActive": [] })).await;
        mount(&server, "POST", "/recall", 200, json!({
            "facts": [{ "id": "f1", "subjectId": "e1", "subjectName": "測試者", "predicate": "口味",
                        "object": "不吃香菜", "validFrom": "2026-01-02", "validTo": null }],
            "episodes": [], "text": ""
        })).await;
        let (store, local, _dir) = setup(&server);

        store.write(memory("m1", "口味", "不吃香菜", MemoryType::Preference)).await.unwrap();
        let index = store.read_index().await.unwrap();

        assert_eq!(count(&server, "/remember").await, 1);
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].id, "fact-f1");
        // 線上時不寫本機
        assert!(local.read_index().await.unwrap().is_empty());
        let st = store.status();
        assert_eq!(st.backend, "remote");
        assert!(!st.offline);
        assert!(st.reason.is_none());
    }

    #[tokio::test]
    async fn fallback_writes_local_when_unreachable_and_marks_offline() {
        // 綁了又放掉的埠：確定連不上
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let dir = tempdir().unwrap();
        let local = Arc::new(LocalMarkdownMemoryStore::new(dir.path().to_path_buf()).unwrap());
        let remote = Arc::new(
            RemoteMemoryStore::new(RemoteMemoryConfig {
                endpoint: uri,
                token: "test-token-not-real".into(),
                timeout: Duration::from_secs(2),
            })
            .unwrap(),
        );
        let store = FallbackMemoryStore::new(remote, local.clone());
        let mut rx = store.subscribe();

        store.write(memory("m1", "口味", "不吃香菜", MemoryType::Preference)).await.unwrap();

        let st = store.status();
        assert_eq!(st.backend, "local");
        assert!(st.offline);
        assert_eq!(st.reason.as_deref(), Some("unreachable"));
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), st);
        // 這一次寫入改存本機
        assert_eq!(local.read("m1").await.unwrap().unwrap().body, "不吃香菜");
        // 離線時讀寫都走本機
        assert_eq!(store.read_index().await.unwrap().len(), 1);
        assert!(!store.probe().await);
        assert!(store.status().offline);
    }

    #[tokio::test]
    async fn recovers_after_probe_and_does_not_replay_local_writes() {
        let server = MockServer::start().await;
        mount(&server, "GET", "/health", 503, json!({ "error": "記憶正忙，稍後再試" })).await;
        mount(&server, "POST", "/remember", 503, json!({ "error": "記憶正忙，稍後再試" })).await;
        let (store, local, _dir) = setup(&server);

        // 離線期間寫兩筆：第一筆把狀態打成離線，第二筆直接走本機
        store.write(memory("m1", "第一筆", "離線時寫的甲", MemoryType::Preference)).await.unwrap();
        assert!(store.status().offline);
        let attempts_before = count(&server, "/remember").await;
        store.write(memory("m2", "第二筆", "離線時寫的乙", MemoryType::Preference)).await.unwrap();
        assert_eq!(count(&server, "/remember").await, attempts_before, "離線時不該再打遠端");
        assert!(!store.probe().await);
        assert_eq!(local.read_index().await.unwrap().len(), 2);

        // 伺服器恢復（reset 會連同收到的請求紀錄一起清掉）
        server.reset().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/remember", 200, json!({ "factId": "f3", "sameKindActive": [] })).await;

        assert!(store.probe().await);
        let st = store.status();
        assert_eq!(st.backend, "remote");
        assert!(!st.offline);
        // 恢復後，離線期間的兩筆沒有被送出
        assert_eq!(count(&server, "/remember").await, 0);

        // 下一筆寫入才走遠端，而且只有這一筆
        store.write(memory("m3", "第三筆", "恢復後寫的", MemoryType::Preference)).await.unwrap();
        assert_eq!(count(&server, "/remember").await, 1);
        let reqs = server.received_requests().await.unwrap();
        let sent: Vec<serde_json::Value> = reqs
            .iter()
            .filter(|r| r.url.path() == "/remember")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(sent[0]["objectText"], "恢復後寫的");
        // 本機那兩筆原封不動，第三筆沒有進本機
        assert_eq!(local.read_index().await.unwrap().len(), 2);
        assert!(local.read("m3").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn voice_dict_always_local() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 200, json!({ "factId": "f1", "sameKindActive": [] })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        let (store, local, _dir) = setup(&server);

        store
            .write(memory("dict_names", "校正詞庫", "- 某個虛構專有名詞", MemoryType::VoiceDict))
            .await
            .unwrap();
        let listed = store.list_by_types(&[MemoryType::VoiceDict]).await.unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "dict_names");
        assert!(local.read("dict_names").await.unwrap().is_some());
        // 線上也不打網路
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(!store.status().offline);

        // 本機的 id 讀得到、刪得掉，同樣不打網路
        assert!(store.read("dict_names").await.unwrap().is_some());
        store.delete("dict_names").await.unwrap();
        assert!(local.read("dict_names").await.unwrap().is_none());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn online_index_includes_local_voice_dict() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/recall", 200, json!({
            "facts": [{ "id": "f1", "subjectId": "e1", "subjectName": "測試者", "predicate": "口味",
                        "object": "不吃香菜", "validFrom": null, "validTo": null }],
            "episodes": [], "text": ""
        })).await;
        let (store, local, _dir) = setup(&server);
        local.write(memory("dict_names", "校正詞庫", "- 某個虛構專有名詞", MemoryType::VoiceDict)).await.unwrap();
        local.write(memory("old_note", "舊筆記", "離線時留下的", MemoryType::Preference)).await.unwrap();

        let ids: Vec<String> = store.read_index().await.unwrap().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["fact-f1", "dict_names"]);
    }

    #[tokio::test]
    async fn unauthorized_marks_offline_with_reason() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/recall", 401, json!({ "error": "金鑰不對" })).await;
        mount(&server, "GET", "/health", 401, json!({ "error": "金鑰不對" })).await;
        let (store, _local, _dir) = setup(&server);

        let index = store.read_index().await.unwrap();
        assert!(index.is_empty());
        let st = store.status();
        assert!(st.offline);
        assert_eq!(st.backend, "local");
        assert_eq!(st.reason.as_deref(), Some("unauthorized"));
        assert!(!store.probe().await);
        assert_eq!(store.status().reason.as_deref(), Some("unauthorized"));
    }

    /// 403（裝置沒有對應的說話者）：退回本機、原因標成 forbidden、不重試；
    /// `/health` 通了但記憶端點還是 403 時，探測不會把狀態翻回線上。
    #[tokio::test]
    async fn forbidden_falls_back_to_local_with_reason() {
        let server = MockServer::start().await;
        let body = json!({ "error": "這台裝置沒有對應的說話者" });
        mount(&server, "POST", "/remember", 403, body.clone()).await;
        mount(&server, "POST", "/recall", 403, body.clone()).await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": false })).await;
        let (store, local, _dir) = setup(&server);

        store.write(memory("m1", "口味", "不吃香菜", MemoryType::Preference)).await.unwrap();
        assert_eq!(count(&server, "/remember").await, 1, "403 不重試");
        assert!(local.read("m1").await.unwrap().is_some());
        let st = store.status();
        assert!(st.offline);
        assert_eq!(st.reason.as_deref(), Some("forbidden"));

        assert!(!store.probe().await);
        assert_eq!(store.status().reason.as_deref(), Some("forbidden"));

        // 伺服器那邊把設定修好之後，探測才回到線上
        server.reset().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        assert!(store.probe().await);
        assert!(!store.status().offline);
    }

    #[tokio::test]
    async fn rejected_error_does_not_go_offline() {
        // 500 是這一次請求的問題，不轉離線、也不偷偷改寫本機
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 500, json!({ "error": "記憶服務出錯" })).await;
        let (store, local, _dir) = setup(&server);

        let err = store.write(memory("m1", "口味", "不吃香菜", MemoryType::Preference)).await;
        assert!(err.is_err());
        assert!(!store.status().offline);
        assert!(local.read_index().await.unwrap().is_empty());
        assert_eq!(count(&server, "/remember").await, 1);
    }

    #[tokio::test]
    async fn episode_only_when_online() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/episode", 200, json!({ "episodeId": "p1" })).await;
        mount(&server, "POST", "/recall", 401, json!({ "error": "金鑰不對" })).await;
        let (store, local, _dir) = setup(&server);

        assert!(store.log_episode("一段虛構的對話").await);
        assert_eq!(count(&server, "/episode").await, 1);

        store.read_index().await.unwrap(); // 401 → 離線
        assert!(store.status().offline);
        assert!(!store.log_episode("離線時的對話").await);
        assert_eq!(count(&server, "/episode").await, 1);
        // 對話紀錄從不寫本機
        assert!(local.read_index().await.unwrap().is_empty());
    }

    #[test]
    fn format_episode_truncates_each_side() {
        let user = "問".repeat(EPISODE_SIDE_CHARS + 50);
        let reply = "答".repeat(EPISODE_SIDE_CHARS + 50);
        let out = format_episode(&user, &reply);
        assert_eq!(out.matches('問').count(), EPISODE_SIDE_CHARS);
        assert_eq!(out.matches('答').count(), EPISODE_SIDE_CHARS);
        assert_eq!(format_episode("你好", "嗨"), "使用者：你好\nMori：嗨");
    }

    #[tokio::test]
    async fn probe_loop_recovers_without_any_operation() {
        let server = MockServer::start().await;
        mount(&server, "GET", "/health", 503, json!({ "error": "記憶正忙，稍後再試" })).await;
        let (store, _local, _dir) = setup(&server);
        let handle = tokio::spawn(run_probe_loop(Arc::downgrade(&store), Duration::from_millis(50)));

        // 一開始就探測一次：連不上 → 離線
        let mut rx = store.subscribe();
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| s.offline)).await.unwrap().unwrap();

        server.reset().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| !s.offline)).await.unwrap().unwrap();

        // store 放掉後迴圈自己結束
        drop(rx);
        drop(store);
        tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
    }
}
